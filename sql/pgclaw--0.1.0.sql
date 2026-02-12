-- pgclaw: OpenClaw agents as a PostgreSQL data type
-- Schema and higher-level abstractions built on the core primitives

-- ============================================================
-- CORE PRIMITIVES (what the extension fundamentally enables)
-- ============================================================

-- Work queue: trigger-driven items for the background worker
CREATE TABLE IF NOT EXISTS claw.queue (
    id          bigserial PRIMARY KEY,
    table_oid   oid NOT NULL,
    pk_value    text NOT NULL,
    claw_col    text NOT NULL,
    row_data    jsonb NOT NULL,
    event       text NOT NULL,
    claw_value  text NOT NULL,
    agent_type  text DEFAULT 'model',
    claimed_at  timestamptz,
    done_at     timestamptz,
    error       text,
    created_at  timestamptz DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_queue_unclaimed ON claw.queue (id) WHERE claimed_at IS NULL;

-- Per-row conversation history
CREATE TABLE IF NOT EXISTS claw.history (
    id          bigserial PRIMARY KEY,
    table_oid   oid NOT NULL,
    pk_value    text NOT NULL,
    claw_col    text NOT NULL,
    role        text NOT NULL,
    content     text NOT NULL,
    created_at  timestamptz DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_history_lookup ON claw.history (table_oid, pk_value, claw_col);

-- Registry of watched tables
CREATE TABLE IF NOT EXISTS claw.watched (
    table_oid    oid PRIMARY KEY,
    pk_columns   text[] NOT NULL,
    claw_columns text[] NOT NULL,
    created_at   timestamptz DEFAULT now()
);

-- ============================================================
-- HIGHER-LEVEL ABSTRACTIONS (OpenClaw concepts in PostgreSQL)
-- ============================================================

-- Agent definitions: the "classes" that claw(agent => ...) references
CREATE TABLE IF NOT EXISTS claw.agents (
    id              text PRIMARY KEY,
    model           text DEFAULT 'claude-sonnet-4-5-20250929',
    soul            text,
    instructions    text,
    user_context    text,
    memory          jsonb DEFAULT '{}',
    config          jsonb DEFAULT '{}',
    workspace       text,
    created_at      timestamptz DEFAULT now()
);

-- Sessions: conversation contexts for channel-facing agents
CREATE TABLE IF NOT EXISTS claw.sessions (
    id          uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    agent_id    text NOT NULL REFERENCES claw.agents(id),
    key         text NOT NULL,
    channel     text,
    metadata    jsonb DEFAULT '{}',
    updated_at  timestamptz DEFAULT now(),
    created_at  timestamptz DEFAULT now(),
    UNIQUE (agent_id, key)
);

-- Messages: per-session conversation turns
CREATE TABLE IF NOT EXISTS claw.messages (
    id          uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    session_id  uuid NOT NULL REFERENCES claw.sessions(id),
    role        text NOT NULL CHECK (role IN ('user', 'assistant', 'system', 'tool')),
    content     text NOT NULL,
    metadata    jsonb DEFAULT '{}',
    created_at  timestamptz DEFAULT now()
);

-- Inbox: inbound channel messages waiting for LLM processing
CREATE TABLE IF NOT EXISTS claw.inbox (
    id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    session_id  uuid NOT NULL REFERENCES claw.sessions(id),
    content     text NOT NULL,
    channel     text,
    sender      text,
    metadata    jsonb DEFAULT '{}',
    claimed_at  timestamptz,
    created_at  timestamptz DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_inbox_unclaimed ON claw.inbox (id) WHERE claimed_at IS NULL;

-- Outbox: outbound responses waiting for channel delivery
CREATE TABLE IF NOT EXISTS claw.outbox (
    id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    session_id  uuid NOT NULL REFERENCES claw.sessions(id),
    content     text NOT NULL,
    channel     text,
    recipient   text,
    metadata    jsonb DEFAULT '{}',
    sent_at     timestamptz,
    created_at  timestamptz DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_outbox_unsent ON claw.outbox (id) WHERE sent_at IS NULL;

-- Channel → agent routing
CREATE TABLE IF NOT EXISTS claw.bindings (
    channel     text NOT NULL,
    account_id  text NOT NULL DEFAULT '*',
    agent_id    text NOT NULL REFERENCES claw.agents(id),
    config      jsonb DEFAULT '{}',
    PRIMARY KEY (channel, account_id)
);

-- Heartbeat schedule
CREATE TABLE IF NOT EXISTS claw.heartbeats (
    agent_id     text PRIMARY KEY REFERENCES claw.agents(id),
    every        interval NOT NULL DEFAULT '30 minutes',
    prompt       text DEFAULT 'Check if anything needs attention. Reply HEARTBEAT_OK if nothing.',
    active_start time,
    active_end   time,
    last_run     timestamptz,
    enabled      boolean DEFAULT true
);

-- Cron jobs
CREATE TABLE IF NOT EXISTS claw.cron (
    id          uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    agent_id    text NOT NULL REFERENCES claw.agents(id),
    schedule    text NOT NULL,
    prompt      text NOT NULL,
    session_key text,
    enabled     boolean DEFAULT true,
    last_run    timestamptz,
    next_run    timestamptz
);

-- ============================================================
-- TRIGGER FUNCTION (PL/pgSQL, called by triggers installed by claw_watch)
-- ============================================================

CREATE OR REPLACE FUNCTION claw._trigger_fn()
RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    v_watched    record;
    v_pk_value   text;
    v_claw_col   text;
    v_claw_val   text;
    v_row_data   jsonb;
    v_event      text;
    v_agent_type text;
BEGIN
    -- Skip if the background worker is updating (prevents infinite loops)
    IF current_setting('pgclaw.skip_trigger', true) = 'true' THEN
        RETURN NEW;
    END IF;

    -- Look up watched table config
    SELECT * INTO v_watched
    FROM claw.watched
    WHERE table_oid = TG_RELID;

    IF NOT FOUND THEN
        RETURN NEW;
    END IF;

    -- Build PK value (concatenate with | for composite keys)
    EXECUTE format(
        'SELECT concat_ws(''|'', %s) FROM (SELECT ($1).*) r',
        array_to_string(
            ARRAY(SELECT format('r.%I::text', col) FROM unnest(v_watched.pk_columns) col),
            ', '
        )
    ) INTO v_pk_value USING NEW;

    -- Serialize row as JSON (excluding claw columns)
    EXECUTE format(
        'SELECT to_jsonb(r) - %L::text[] FROM (SELECT ($1).*) r',
        v_watched.claw_columns
    ) INTO v_row_data USING NEW;

    v_event := TG_OP;

    -- Enqueue for each claw column
    FOREACH v_claw_col IN ARRAY v_watched.claw_columns LOOP
        EXECUTE format('SELECT ($1).%I::text', v_claw_col)
        INTO v_claw_val USING NEW;

        IF v_claw_val IS NULL THEN
            CONTINUE;
        END IF;

        -- Resolve agent type
        v_agent_type := 'model';
        IF v_claw_val LIKE 'agent:%' THEN
            SELECT CASE WHEN a.workspace IS NOT NULL THEN 'claudecode' ELSE 'model' END
            INTO v_agent_type
            FROM claw.agents a
            WHERE a.id = split_part(v_claw_val, ':', 2);
        END IF;

        INSERT INTO claw.queue (table_oid, pk_value, claw_col, row_data, event, claw_value, agent_type)
        VALUES (TG_RELID, v_pk_value, v_claw_col, v_row_data, v_event, v_claw_val, v_agent_type);
    END LOOP;

    PERFORM pg_notify('claw_queue', '');
    RETURN NEW;
END;
$$;

-- ============================================================
-- CHANNEL FUNCTIONS (PL/pgSQL)
-- ============================================================

-- Route an inbound message: resolve agent + session, record, queue
CREATE OR REPLACE FUNCTION claw.route(
    p_channel   text,
    p_account   text DEFAULT '*',
    p_sender    text DEFAULT NULL,
    p_group_id  text DEFAULT NULL,
    p_content   text DEFAULT '',
    p_metadata  jsonb DEFAULT '{}'
) RETURNS uuid
LANGUAGE plpgsql AS $$
DECLARE
    v_agent_id  text;
    v_sess_key  text;
    v_sess_id   uuid;
BEGIN
    SELECT agent_id INTO v_agent_id
    FROM claw.bindings
    WHERE channel = p_channel
      AND (account_id = p_account OR account_id = '*')
    ORDER BY account_id DESC
    LIMIT 1;

    IF v_agent_id IS NULL THEN
        RAISE EXCEPTION 'No binding for channel=% account=%', p_channel, p_account;
    END IF;

    IF p_group_id IS NOT NULL THEN
        v_sess_key := p_channel || ':group:' || p_group_id;
    ELSE
        v_sess_key := 'main';
    END IF;

    INSERT INTO claw.sessions (agent_id, key, channel)
    VALUES (v_agent_id, v_sess_key, p_channel)
    ON CONFLICT (agent_id, key) DO UPDATE SET updated_at = now()
    RETURNING id INTO v_sess_id;

    INSERT INTO claw.messages (session_id, role, content, metadata)
    VALUES (v_sess_id, 'user', p_content, p_metadata);

    INSERT INTO claw.inbox (session_id, content, channel, sender, metadata)
    VALUES (v_sess_id, p_content, p_channel, p_sender, p_metadata);

    PERFORM pg_notify('claw_inbox', v_sess_id::text);
    RETURN v_sess_id;
END;
$$;

-- Claim the next inbox item for processing
CREATE OR REPLACE FUNCTION claw.claim()
RETURNS TABLE (
    inbox_id    bigint,
    session_id  uuid,
    agent_id    text,
    model       text,
    soul        text,
    instructions text,
    user_context text,
    memory      jsonb,
    config      jsonb,
    content     text,
    history     jsonb
)
LANGUAGE plpgsql AS $$
DECLARE
    v_item record;
BEGIN
    UPDATE claw.inbox i
    SET claimed_at = now()
    WHERE i.id = (
        SELECT i2.id FROM claw.inbox i2
        WHERE i2.claimed_at IS NULL
        ORDER BY i2.id
        FOR UPDATE SKIP LOCKED
        LIMIT 1
    )
    RETURNING i.id, i.session_id, i.content
    INTO v_item;

    IF v_item IS NULL THEN
        RETURN;
    END IF;

    RETURN QUERY
    SELECT
        v_item.id,
        v_item.session_id,
        a.id,
        a.model,
        a.soul,
        a.instructions,
        a.user_context,
        a.memory,
        a.config,
        v_item.content,
        (
            SELECT jsonb_agg(jsonb_build_object(
                'role', m.role,
                'content', m.content
            ) ORDER BY m.created_at)
            FROM claw.messages m
            WHERE m.session_id = v_item.session_id
        )
    FROM claw.sessions s
    JOIN claw.agents a ON a.id = s.agent_id
    WHERE s.id = v_item.session_id;
END;
$$;

-- Record an assistant response and queue for outbound delivery
CREATE OR REPLACE FUNCTION claw.respond(
    p_session_id uuid,
    p_content    text,
    p_metadata   jsonb DEFAULT '{}'
) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE
    v_channel text;
BEGIN
    INSERT INTO claw.messages (session_id, role, content, metadata)
    VALUES (p_session_id, 'assistant', p_content, p_metadata);

    UPDATE claw.sessions SET updated_at = now() WHERE id = p_session_id;

    SELECT channel INTO v_channel FROM claw.sessions WHERE id = p_session_id;

    INSERT INTO claw.outbox (session_id, content, channel, metadata)
    VALUES (p_session_id, p_content, v_channel, p_metadata);

    PERFORM pg_notify('claw_outbox', p_session_id::text);
END;
$$;

-- Fire due heartbeats
CREATE OR REPLACE FUNCTION claw.tick() RETURNS SETOF text
LANGUAGE plpgsql AS $$
DECLARE
    v_hb record;
    v_sess_id uuid;
BEGIN
    FOR v_hb IN
        SELECT h.agent_id, h.prompt
        FROM claw.heartbeats h
        WHERE h.enabled
          AND (h.last_run IS NULL OR now() - h.last_run >= h.every)
          AND (h.active_start IS NULL OR LOCALTIME BETWEEN h.active_start AND h.active_end)
    LOOP
        INSERT INTO claw.sessions (agent_id, key, channel)
        VALUES (v_hb.agent_id, 'heartbeat', 'heartbeat')
        ON CONFLICT (agent_id, key) DO UPDATE SET updated_at = now()
        RETURNING id INTO v_sess_id;

        INSERT INTO claw.messages (session_id, role, content)
        VALUES (v_sess_id, 'user', v_hb.prompt);

        INSERT INTO claw.inbox (session_id, content, channel, sender)
        VALUES (v_sess_id, v_hb.prompt, 'heartbeat', 'system');

        UPDATE claw.heartbeats SET last_run = now() WHERE agent_id = v_hb.agent_id;

        RETURN NEXT v_hb.agent_id;
    END LOOP;
END;
$$;

-- Get conversation context for a session
CREATE OR REPLACE FUNCTION claw.context(p_session_id uuid, p_limit int DEFAULT 50)
RETURNS jsonb
LANGUAGE sql STABLE AS $$
    SELECT COALESCE(jsonb_agg(t.msg ORDER BY t.created_at), '[]'::jsonb)
    FROM (
        SELECT jsonb_build_object('role', m.role, 'content', m.content) AS msg,
               m.created_at
        FROM claw.messages m
        WHERE m.session_id = p_session_id
        ORDER BY m.created_at DESC
        LIMIT p_limit
    ) t;
$$;
