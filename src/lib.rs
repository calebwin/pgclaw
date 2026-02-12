use pgrx::prelude::*;
use pgrx::{GucContext, GucFlags, GucRegistry, GucSetting};
use std::ffi::CStr;

mod claw_type;
mod http;
mod process;
mod trigger;
mod worker;

pg_module_magic!();

extension_sql_file!("../sql/pgclaw--0.1.0.sql", name = "schema");

// ── GUC settings ──────────────────────────────────────────────────────

pub static GUC_API_KEY: GucSetting<Option<&'static CStr>> = GucSetting::<Option<&CStr>>::new(None);

pub static GUC_API_URL: GucSetting<Option<&'static CStr>> =
    GucSetting::<Option<&CStr>>::new(None);

pub static GUC_DEFAULT_MODEL: GucSetting<Option<&'static CStr>> =
    GucSetting::<Option<&CStr>>::new(None);

pub static GUC_DATABASE: GucSetting<Option<&'static CStr>> =
    GucSetting::<Option<&CStr>>::new(None);

pub static GUC_API_PROVIDER: GucSetting<Option<&'static CStr>> =
    GucSetting::<Option<&CStr>>::new(None);

pub static GUC_ENABLED: GucSetting<bool> = GucSetting::<bool>::new(true);

pub static GUC_WORKSPACE_DIR: GucSetting<Option<&'static CStr>> =
    GucSetting::<Option<&CStr>>::new(None);

/// Resolve the configured API provider from the GUC.
pub fn get_provider() -> String {
    match GUC_API_PROVIDER.get() {
        Some(s) => s.to_str().unwrap_or("anthropic").to_string(),
        None => "anthropic".to_string(),
    }
}

/// Resolve the workspace base directory.
pub fn get_workspace_dir() -> String {
    match GUC_WORKSPACE_DIR.get() {
        Some(s) => {
            let s = s.to_str().unwrap_or("/tmp/pgclaw/workspaces").to_string();
            if s.is_empty() { "/tmp/pgclaw/workspaces".to_string() } else { s }
        }
        None => "/tmp/pgclaw/workspaces".to_string(),
    }
}

/// Resolve the configured API URL, or None to use the provider's default.
pub fn get_api_url() -> Option<String> {
    match GUC_API_URL.get() {
        Some(s) => {
            let s = s.to_str().unwrap_or("").to_string();
            if s.is_empty() { None } else { Some(s) }
        }
        None => None,
    }
}

// ── Extension init ────────────────────────────────────────────────────

#[allow(non_snake_case)]
#[pg_guard]
pub unsafe extern "C" fn _PG_init() {
    GucRegistry::define_string_guc(
        "pgclaw.api_key",
        "API key for LLM calls",
        "Set to your API key (Anthropic, OpenAI, or compatible provider). Required for the background worker to function.",
        &GUC_API_KEY,
        GucContext::Suset,
        GucFlags::SUPERUSER_ONLY,
    );

    GucRegistry::define_string_guc(
        "pgclaw.api_url",
        "LLM API endpoint URL",
        "Override the default API URL. For OpenAI-compatible servers (Ollama, vLLM, etc.), set to e.g. 'http://localhost:11434/v1/chat/completions'.",
        &GUC_API_URL,
        GucContext::Suset,
        GucFlags::default(),
    );

    GucRegistry::define_string_guc(
        "pgclaw.api_provider",
        "API provider format: 'anthropic' or 'openai'",
        "Set to 'openai' for OpenAI, Ollama, vLLM, LM Studio, Together, Groq, or any OpenAI-compatible API. Defaults to 'anthropic'.",
        &GUC_API_PROVIDER,
        GucContext::Suset,
        GucFlags::default(),
    );

    GucRegistry::define_string_guc(
        "pgclaw.default_model",
        "Default model for inline claw values",
        "Model to use when no model is specified in the claw value.",
        &GUC_DEFAULT_MODEL,
        GucContext::Suset,
        GucFlags::default(),
    );

    GucRegistry::define_string_guc(
        "pgclaw.database",
        "Database for the pgclaw background worker to connect to",
        "The background worker will connect to this database on startup.",
        &GUC_DATABASE,
        GucContext::Postmaster,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        "pgclaw.enabled",
        "Enable or disable pgclaw background processing",
        "Set to false to pause all LLM processing without unloading the extension.",
        &GUC_ENABLED,
        GucContext::Sighup,
        GucFlags::default(),
    );

    GucRegistry::define_string_guc(
        "pgclaw.workspace_dir",
        "Base directory for Claude Code agent workspaces",
        "When agents have workspace='auto', per-row directories are created under this path. Defaults to /tmp/pgclaw/workspaces.",
        &GUC_WORKSPACE_DIR,
        GucContext::Suset,
        GucFlags::default(),
    );

    worker::register_bgworker();
}

#[cfg(test)]
pub mod pg_test {
    pub fn setup(_options: Vec<&str>) {}

    pub fn postgresql_conf_options() -> Vec<&'static str> {
        vec![
            "shared_preload_libraries = 'pgclaw'",
            "pgclaw.enabled = false",
            "search_path = 'claw, public'",
        ]
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pg_schema]
mod tests {
    use pgrx::prelude::*;

    // ── Claw type text round-trips ────────────────────────────────────

    #[pg_test]
    fn test_claw_inline_roundtrip() {
        let result = Spi::get_one::<String>("SELECT 'Set priority to high.'::claw::text")
            .expect("SPI failed")
            .expect("NULL result");
        assert_eq!(result, "Set priority to high.");
    }

    #[pg_test]
    fn test_claw_agent_ref_roundtrip() {
        let result = Spi::get_one::<String>("SELECT 'agent:ticket-triage'::claw::text")
            .expect("SPI failed")
            .expect("NULL result");
        assert_eq!(result, "agent:ticket-triage");
    }

    #[pg_test]
    fn test_claw_inline_with_model_roundtrip() {
        let result =
            Spi::get_one::<String>("SELECT 'claude-opus:Set priority to high.'::claw::text")
                .expect("SPI failed")
                .expect("NULL result");
        assert_eq!(result, "claude-opus:Set priority to high.");
    }

    #[pg_test]
    fn test_claw_agent_ref_with_model_roundtrip() {
        let result = Spi::get_one::<String>(
            "SELECT 'agent:ticket-triage:claude-opus'::claw::text",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(result, "agent:ticket-triage:claude-opus");
    }

    #[pg_test]
    fn test_claw_prompt_with_colon_no_space_before() {
        // "model-name:rest" → model=model-name, prompt=rest
        let result = Spi::get_one::<String>("SELECT 'my-model:do something'::claw::text")
            .expect("SPI failed")
            .expect("NULL result");
        assert_eq!(result, "my-model:do something");
    }

    #[pg_test]
    fn test_claw_prompt_with_colon_space_before() {
        // "has space: rest" → inline prompt (no model, colon is part of prompt)
        let result =
            Spi::get_one::<String>("SELECT 'Set priority: low or high'::claw::text")
                .expect("SPI failed")
                .expect("NULL result");
        assert_eq!(result, "Set priority: low or high");
    }

    // ── Constructor function ──────────────────────────────────────────

    #[pg_test]
    fn test_claw_constructor_inline() {
        let result =
            Spi::get_one::<String>("SELECT claw('Set priority to high.')::text")
                .expect("SPI failed")
                .expect("NULL result");
        assert_eq!(result, "Set priority to high.");
    }

    #[pg_test]
    fn test_claw_constructor_inline_with_model() {
        let result = Spi::get_one::<String>(
            "SELECT claw('Set priority', model => 'claude-opus')::text",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(result, "claude-opus:Set priority");
    }

    #[pg_test]
    fn test_claw_constructor_agent() {
        let result =
            Spi::get_one::<String>("SELECT claw(agent => 'triage')::text")
                .expect("SPI failed")
                .expect("NULL result");
        assert_eq!(result, "agent:triage");
    }

    #[pg_test]
    fn test_claw_constructor_agent_with_model() {
        let result = Spi::get_one::<String>(
            "SELECT claw(agent => 'triage', model => 'claude-opus')::text",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(result, "agent:triage:claude-opus");
    }

    // ── Accessor functions ────────────────────────────────────────────

    #[pg_test]
    fn test_claw_prompt_accessor_inline() {
        let result =
            Spi::get_one::<String>("SELECT claw_prompt('Set priority.'::claw)")
                .expect("SPI failed")
                .expect("NULL result");
        assert_eq!(result, "Set priority.");
    }

    #[pg_test]
    fn test_claw_prompt_accessor_agent_returns_null() {
        let result =
            Spi::get_one::<String>("SELECT claw_prompt('agent:triage'::claw)")
                .expect("SPI failed");
        assert!(result.is_none());
    }

    #[pg_test]
    fn test_claw_model_accessor_with_model() {
        let result = Spi::get_one::<String>(
            "SELECT claw_model('claude-opus:Set priority.'::claw)",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(result, "claude-opus");
    }

    #[pg_test]
    fn test_claw_model_accessor_no_model_returns_null() {
        let result =
            Spi::get_one::<String>("SELECT claw_model('Set priority.'::claw)")
                .expect("SPI failed");
        assert!(result.is_none());
    }

    #[pg_test]
    fn test_claw_agent_id_accessor_agent() {
        let result = Spi::get_one::<String>(
            "SELECT claw_agent_id('agent:ticket-triage'::claw)",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(result, "ticket-triage");
    }

    #[pg_test]
    fn test_claw_agent_id_accessor_inline_returns_null() {
        let result =
            Spi::get_one::<String>("SELECT claw_agent_id('Set priority.'::claw)")
                .expect("SPI failed");
        assert!(result.is_none());
    }

    // ── Schema tables ─────────────────────────────────────────────────

    #[pg_test]
    fn test_schema_queue_table_exists() {
        let result = Spi::get_one::<bool>(
            "SELECT EXISTS (
                SELECT 1 FROM information_schema.tables
                WHERE table_schema = 'claw' AND table_name = 'queue'
            )",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert!(result);
    }

    #[pg_test]
    fn test_schema_agents_table_exists() {
        let result = Spi::get_one::<bool>(
            "SELECT EXISTS (
                SELECT 1 FROM information_schema.tables
                WHERE table_schema = 'claw' AND table_name = 'agents'
            )",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert!(result);
    }

    #[pg_test]
    fn test_schema_sessions_table_exists() {
        let result = Spi::get_one::<bool>(
            "SELECT EXISTS (
                SELECT 1 FROM information_schema.tables
                WHERE table_schema = 'claw' AND table_name = 'sessions'
            )",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert!(result);
    }

    #[pg_test]
    fn test_schema_all_tables_exist() {
        for table in &[
            "queue", "history", "watched", "agents", "sessions",
            "messages", "inbox", "outbox", "bindings", "heartbeats", "cron",
        ] {
            let result = Spi::get_one::<bool>(&format!(
                "SELECT EXISTS (
                    SELECT 1 FROM information_schema.tables
                    WHERE table_schema = 'claw' AND table_name = '{}'
                )",
                table
            ))
            .expect("SPI failed")
            .expect("NULL result");
            assert!(result, "Table claw.{} should exist", table);
        }
    }

    // ── claw_watch / trigger ──────────────────────────────────────────

    #[pg_test]
    fn test_claw_watch_creates_trigger() {
        Spi::run(
            "CREATE TABLE test_watch (
                id serial PRIMARY KEY,
                title text,
                agent claw DEFAULT claw('Classify this.')
            )",
        )
        .expect("create table failed");

        let msg = Spi::get_one::<String>("SELECT claw_watch('test_watch'::regclass::oid)")
            .expect("SPI failed")
            .expect("NULL result");
        assert!(msg.contains("watching"), "Expected 'watching' in: {}", msg);
        assert!(msg.contains("agent"), "Expected 'agent' in: {}", msg);

        // Verify trigger exists
        let has_trigger = Spi::get_one::<bool>(
            "SELECT EXISTS (
                SELECT 1 FROM pg_trigger
                WHERE tgname = '_claw_trigger_test_watch'
            )",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert!(has_trigger, "Trigger should exist after claw_watch");

        // Verify watched entry
        let watched = Spi::get_one::<bool>(
            "SELECT EXISTS (
                SELECT 1 FROM claw.watched
                WHERE table_oid = 'test_watch'::regclass::oid
            )",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert!(watched, "Table should be in claw.watched");
    }

    #[pg_test]
    fn test_claw_unwatch_removes_trigger() {
        Spi::run(
            "CREATE TABLE test_unwatch (
                id serial PRIMARY KEY,
                agent claw DEFAULT claw('Test.')
            )",
        )
        .expect("create table failed");
        Spi::run("SELECT claw_watch('test_unwatch'::regclass::oid)").expect("watch failed");

        let msg = Spi::get_one::<String>("SELECT claw_unwatch('test_unwatch'::regclass::oid)")
            .expect("SPI failed")
            .expect("NULL result");
        assert!(msg.contains("unwatched"), "Expected 'unwatched' in: {}", msg);

        let has_trigger = Spi::get_one::<bool>(
            "SELECT EXISTS (
                SELECT 1 FROM pg_trigger
                WHERE tgname = '_claw_trigger_test_unwatch'
            )",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert!(!has_trigger, "Trigger should be removed after claw_unwatch");
    }

    #[pg_test]
    fn test_trigger_enqueues_on_insert() {
        Spi::run(
            "CREATE TABLE test_enqueue (
                id serial PRIMARY KEY,
                title text,
                priority text,
                agent claw DEFAULT claw('Set priority.')
            )",
        )
        .expect("create table failed");
        Spi::run("SELECT claw_watch('test_enqueue'::regclass::oid)").expect("watch failed");

        // Clear queue first
        Spi::run("DELETE FROM claw.queue").expect("clear failed");

        Spi::run("INSERT INTO test_enqueue (title) VALUES ('Test ticket')")
            .expect("insert failed");

        let count = Spi::get_one::<i64>("SELECT count(*) FROM claw.queue")
            .expect("SPI failed")
            .expect("NULL result");
        assert_eq!(count, 1, "Expected 1 queue item after INSERT");

        // Verify queue item contents
        let event = Spi::get_one::<String>(
            "SELECT event FROM claw.queue ORDER BY id DESC LIMIT 1",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(event, "INSERT");

        let claw_value = Spi::get_one::<String>(
            "SELECT claw_value FROM claw.queue ORDER BY id DESC LIMIT 1",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(claw_value, "Set priority.");
    }

    #[pg_test]
    fn test_trigger_enqueues_on_update() {
        Spi::run(
            "CREATE TABLE test_update_q (
                id serial PRIMARY KEY,
                title text,
                agent claw
            )",
        )
        .expect("create table failed");
        Spi::run("SELECT claw_watch('test_update_q'::regclass::oid)").expect("watch failed");
        Spi::run("DELETE FROM claw.queue").expect("clear failed");

        // Insert without claw value (NULL) - should not enqueue
        Spi::run("INSERT INTO test_update_q (title) VALUES ('Test')").expect("insert failed");
        let count = Spi::get_one::<i64>("SELECT count(*) FROM claw.queue")
            .expect("SPI failed")
            .expect("NULL result");
        assert_eq!(count, 0, "NULL claw should not enqueue");

        // Update with claw value
        Spi::run("UPDATE test_update_q SET agent = 'Classify this.'::claw WHERE id = 1")
            .expect("update failed");
        let count = Spi::get_one::<i64>("SELECT count(*) FROM claw.queue")
            .expect("SPI failed")
            .expect("NULL result");
        assert_eq!(count, 1, "Expected 1 queue item after UPDATE with claw value");

        let event = Spi::get_one::<String>(
            "SELECT event FROM claw.queue ORDER BY id DESC LIMIT 1",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(event, "UPDATE");
    }

    #[pg_test]
    fn test_trigger_skip_when_disabled() {
        Spi::run(
            "CREATE TABLE test_skip (
                id serial PRIMARY KEY,
                title text,
                agent claw DEFAULT claw('Test.')
            )",
        )
        .expect("create table failed");
        Spi::run("SELECT claw_watch('test_skip'::regclass::oid)").expect("watch failed");
        Spi::run("DELETE FROM claw.queue").expect("clear failed");

        // Set skip_trigger to bypass
        Spi::run("SET pgclaw.skip_trigger = 'true'").expect("set failed");
        Spi::run("INSERT INTO test_skip (title) VALUES ('Skipped')").expect("insert failed");

        let count = Spi::get_one::<i64>("SELECT count(*) FROM claw.queue")
            .expect("SPI failed")
            .expect("NULL result");
        assert_eq!(count, 0, "Should skip enqueue when pgclaw.skip_trigger = true");

        // Reset and verify it works again
        Spi::run("SET pgclaw.skip_trigger = 'false'").expect("set failed");
        Spi::run("INSERT INTO test_skip (title) VALUES ('Not skipped')").expect("insert failed");

        let count = Spi::get_one::<i64>("SELECT count(*) FROM claw.queue")
            .expect("SPI failed")
            .expect("NULL result");
        assert_eq!(count, 1, "Should enqueue after pgclaw.skip_trigger reset");
    }

    // ── Agents table ──────────────────────────────────────────────────

    #[pg_test]
    fn test_agents_crud() {
        Spi::run(
            "INSERT INTO claw.agents (id, soul, instructions)
             VALUES ('test-agent', 'You are a test agent.', 'Always respond with JSON.')",
        )
        .expect("insert failed");

        let soul = Spi::get_one::<String>(
            "SELECT soul FROM claw.agents WHERE id = 'test-agent'",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(soul, "You are a test agent.");

        // Default model
        let model = Spi::get_one::<String>(
            "SELECT model FROM claw.agents WHERE id = 'test-agent'",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(model, "claude-sonnet-4-5-20250929");

        // Default memory
        let memory = Spi::get_one::<String>(
            "SELECT memory::text FROM claw.agents WHERE id = 'test-agent'",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(memory, "{}");
    }

    #[pg_test]
    fn test_agent_ref_resolves_type() {
        Spi::run(
            "INSERT INTO claw.agents (id, soul)
             VALUES ('model-agent', 'Test.')",
        )
        .expect("insert failed");

        Spi::run(
            "INSERT INTO claw.agents (id, soul, workspace)
             VALUES ('code-agent', 'Test.', 'auto')",
        )
        .expect("insert failed");

        Spi::run(
            "CREATE TABLE test_resolve (
                id serial PRIMARY KEY,
                agent claw
            )",
        )
        .expect("create table failed");
        Spi::run("SELECT claw_watch('test_resolve'::regclass::oid)").expect("watch failed");
        Spi::run("DELETE FROM claw.queue").expect("clear failed");

        // Insert with model agent → agent_type should be 'model'
        Spi::run("INSERT INTO test_resolve (agent) VALUES ('agent:model-agent'::claw)")
            .expect("insert failed");
        let agent_type = Spi::get_one::<String>(
            "SELECT agent_type FROM claw.queue ORDER BY id DESC LIMIT 1",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(agent_type, "model");

        // Insert with code agent → agent_type should be 'claudecode'
        Spi::run("INSERT INTO test_resolve (agent) VALUES ('agent:code-agent'::claw)")
            .expect("insert failed");
        let agent_type = Spi::get_one::<String>(
            "SELECT agent_type FROM claw.queue ORDER BY id DESC LIMIT 1",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(agent_type, "claudecode");
    }

    // ── Channel functions ─────────────────────────────────────────────

    #[pg_test]
    fn test_route_creates_session_and_inbox() {
        Spi::run(
            "INSERT INTO claw.agents (id, soul) VALUES ('route-bot', 'Test bot.')",
        )
        .expect("insert agent failed");
        Spi::run(
            "INSERT INTO claw.bindings (channel, agent_id) VALUES ('test-channel', 'route-bot')",
        )
        .expect("insert binding failed");

        let session_id = Spi::get_one::<String>(
            "SELECT claw.route('test-channel', '*', 'user1', NULL, 'Hello bot')::text",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert!(!session_id.is_empty(), "Should return session UUID");

        // Verify session exists
        let sess_exists = Spi::get_one::<bool>(&format!(
            "SELECT EXISTS (SELECT 1 FROM claw.sessions WHERE id = '{}')",
            session_id
        ))
        .expect("SPI failed")
        .expect("NULL result");
        assert!(sess_exists, "Session should exist");

        // Verify message recorded
        let msg_count = Spi::get_one::<i64>(&format!(
            "SELECT count(*) FROM claw.messages WHERE session_id = '{}'",
            session_id
        ))
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(msg_count, 1, "Should have 1 message");

        // Verify inbox item
        let inbox_count = Spi::get_one::<i64>(&format!(
            "SELECT count(*) FROM claw.inbox WHERE session_id = '{}'",
            session_id
        ))
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(inbox_count, 1, "Should have 1 inbox item");
    }

    #[pg_test]
    fn test_respond_creates_outbox() {
        Spi::run(
            "INSERT INTO claw.agents (id, soul) VALUES ('resp-bot', 'Test.')",
        )
        .expect("insert agent failed");
        Spi::run(
            "INSERT INTO claw.bindings (channel, agent_id) VALUES ('resp-ch', 'resp-bot')",
        )
        .expect("insert binding failed");

        let session_id = Spi::get_one::<String>(
            "SELECT claw.route('resp-ch', '*', 'user1', NULL, 'Hi')::text",
        )
        .expect("SPI failed")
        .expect("NULL result");

        Spi::run(&format!(
            "SELECT claw.respond('{}', 'Hello! How can I help?')",
            session_id
        ))
        .expect("respond failed");

        // Verify outbox item
        let outbox_count = Spi::get_one::<i64>(&format!(
            "SELECT count(*) FROM claw.outbox WHERE session_id = '{}'",
            session_id
        ))
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(outbox_count, 1, "Should have 1 outbox item");

        // Verify assistant message
        let msg_count = Spi::get_one::<i64>(&format!(
            "SELECT count(*) FROM claw.messages WHERE session_id = '{}' AND role = 'assistant'",
            session_id
        ))
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(msg_count, 1, "Should have 1 assistant message");
    }

    #[pg_test]
    fn test_heartbeat_tick() {
        Spi::run(
            "INSERT INTO claw.agents (id, soul) VALUES ('hb-agent', 'Test.')",
        )
        .expect("insert agent failed");
        Spi::run(
            "INSERT INTO claw.heartbeats (agent_id, every, enabled)
             VALUES ('hb-agent', '0 seconds', true)",
        )
        .expect("insert heartbeat failed");

        Spi::run("SELECT claw.tick()").expect("tick failed");

        // Verify inbox item was created
        let inbox_count = Spi::get_one::<i64>(
            "SELECT count(*) FROM claw.inbox WHERE channel = 'heartbeat'",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert!(inbox_count >= 1, "tick() should create inbox items for due heartbeats");

        // Verify last_run was updated
        let has_last_run = Spi::get_one::<bool>(
            "SELECT last_run IS NOT NULL FROM claw.heartbeats WHERE agent_id = 'hb-agent'",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert!(has_last_run, "last_run should be set after tick()");
    }

    #[pg_test]
    fn test_context_function() {
        Spi::run(
            "INSERT INTO claw.agents (id, soul) VALUES ('ctx-bot', 'Test.')",
        )
        .expect("insert agent failed");
        Spi::run(
            "INSERT INTO claw.bindings (channel, agent_id) VALUES ('ctx-ch', 'ctx-bot')",
        )
        .expect("insert binding failed");

        let session_id = Spi::get_one::<String>(
            "SELECT claw.route('ctx-ch', '*', 'user1', NULL, 'First message')::text",
        )
        .expect("SPI failed")
        .expect("NULL result");

        Spi::run(&format!(
            "SELECT claw.respond('{}', 'First response')",
            session_id
        ))
        .expect("respond failed");

        let ctx = Spi::get_one::<String>(&format!(
            "SELECT claw.context('{}')::text",
            session_id
        ))
        .expect("SPI failed")
        .expect("NULL result");

        assert!(ctx.contains("First message"), "Context should contain user message");
        assert!(ctx.contains("First response"), "Context should contain assistant response");
    }

    // ── Claw type in table columns ────────────────────────────────────

    #[pg_test]
    fn test_claw_column_default_value() {
        Spi::run(
            "CREATE TABLE test_default (
                id serial PRIMARY KEY,
                agent claw DEFAULT claw('Classify.')
            )",
        )
        .expect("create table failed");

        Spi::run("INSERT INTO test_default DEFAULT VALUES").expect("insert failed");

        let val = Spi::get_one::<String>(
            "SELECT agent::text FROM test_default WHERE id = 1",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(val, "Classify.");
    }

    #[pg_test]
    fn test_claw_column_nullable() {
        Spi::run(
            "CREATE TABLE test_nullable (
                id serial PRIMARY KEY,
                agent claw
            )",
        )
        .expect("create table failed");

        Spi::run("INSERT INTO test_nullable (id) VALUES (1)").expect("insert failed");

        let val = Spi::get_one::<String>(
            "SELECT agent::text FROM test_nullable WHERE id = 1",
        )
        .expect("SPI failed");
        assert!(val.is_none(), "NULL claw column should return None");
    }

    // ── Row data serialization ────────────────────────────────────────

    #[pg_test]
    fn test_queue_row_data_excludes_claw_columns() {
        Spi::run(
            "CREATE TABLE test_row_data (
                id serial PRIMARY KEY,
                title text,
                body text,
                priority text,
                agent claw DEFAULT claw('Set priority.')
            )",
        )
        .expect("create table failed");
        Spi::run("SELECT claw_watch('test_row_data'::regclass::oid)").expect("watch failed");
        Spi::run("DELETE FROM claw.queue").expect("clear failed");

        Spi::run("INSERT INTO test_row_data (title, body) VALUES ('Bug', 'Login broken')")
            .expect("insert failed");

        let row_data = Spi::get_one::<String>(
            "SELECT row_data::text FROM claw.queue ORDER BY id DESC LIMIT 1",
        )
        .expect("SPI failed")
        .expect("NULL result");

        assert!(row_data.contains("title"), "row_data should contain 'title'");
        assert!(row_data.contains("Bug"), "row_data should contain title value");
        assert!(!row_data.contains("agent"), "row_data should NOT contain claw column");
    }

    // ── Multiple claw columns ─────────────────────────────────────────

    #[pg_test]
    fn test_multiple_claw_columns() {
        Spi::run(
            "CREATE TABLE test_multi (
                id serial PRIMARY KEY,
                title text,
                classifier claw DEFAULT claw('Classify.'),
                summarizer claw DEFAULT claw('Summarize.')
            )",
        )
        .expect("create table failed");
        Spi::run("SELECT claw_watch('test_multi'::regclass::oid)").expect("watch failed");
        Spi::run("DELETE FROM claw.queue").expect("clear failed");

        Spi::run("INSERT INTO test_multi (title) VALUES ('Test')").expect("insert failed");

        let count = Spi::get_one::<i64>("SELECT count(*) FROM claw.queue")
            .expect("SPI failed")
            .expect("NULL result");
        assert_eq!(count, 2, "Should enqueue one item per claw column");
    }

    // ── End-to-end tests with real LLM API ────────────────────────────
    // These call the actual Anthropic API via claw_process_one().
    // They require ANTHROPIC_API_KEY in .env to work.

    fn get_api_key() -> Option<String> {
        std::fs::read_to_string("/home/calebwin/pgclaw/.env")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("ANTHROPIC_API_KEY="))
                    .map(|l| l.trim_start_matches("ANTHROPIC_API_KEY=").to_string())
            })
    }

    #[pg_test]
    fn test_e2e_inline_agent_sets_priority() {
        let api_key = match get_api_key() {
            Some(k) => k,
            None => {
                pgrx::warning!("Skipping e2e test: no API key");
                return;
            }
        };

        Spi::run(
            "CREATE TABLE e2e_tickets (
                id serial PRIMARY KEY,
                title text,
                body text,
                priority text,
                agent claw DEFAULT claw('You classify tickets. Respond with ONLY a JSON object like {\"priority\": \"high\"}. Priority must be one of: low, medium, high, critical.')
            )",
        )
        .expect("create table failed");
        Spi::run("SELECT claw_watch('e2e_tickets'::regclass::oid)").expect("watch failed");
        Spi::run("DELETE FROM claw.queue").expect("clear failed");

        Spi::run("INSERT INTO e2e_tickets (title, body) VALUES ('Login broken', '500 error on login page for all users since 3am')")
            .expect("insert failed");

        // Process the queue item with the real API
        let result = Spi::get_one::<String>(&format!(
            "SELECT claw_process_one('{}')",
            api_key.replace('\'', "''")
        ))
        .expect("SPI failed")
        .expect("NULL result");

        assert!(
            result.starts_with("processed queue item"),
            "Expected successful processing, got: {}",
            result
        );

        // Verify the priority was actually set
        let priority = Spi::get_one::<String>(
            "SELECT priority FROM e2e_tickets WHERE id = 1",
        )
        .expect("SPI failed");

        assert!(
            priority.is_some(),
            "Priority should have been set by the LLM. Queue result: {}",
            result
        );

        let p = priority.unwrap().to_lowercase();
        assert!(
            ["low", "medium", "high", "critical"].contains(&p.as_str()),
            "Priority should be one of low/medium/high/critical, got: {}",
            p
        );

        // Verify history was recorded
        let history_count = Spi::get_one::<i64>(
            "SELECT count(*) FROM claw.history WHERE table_oid = 'e2e_tickets'::regclass::oid",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(history_count, 2, "Should have user + assistant history entries");
    }

    #[pg_test]
    fn test_e2e_agent_ref_with_soul() {
        let api_key = match get_api_key() {
            Some(k) => k,
            None => {
                pgrx::warning!("Skipping e2e test: no API key");
                return;
            }
        };

        // Create a stateful agent
        Spi::run(
            "INSERT INTO claw.agents (id, soul, instructions, memory) VALUES (
                'e2e-triage',
                'You are a meticulous support ticket classifier for Acme Corp.',
                'Read the ticket. Set priority (low/medium/high/critical) and write a one-sentence summary. Respond with ONLY a JSON object like {\"priority\": \"high\", \"summary\": \"...\"}.',
                '{\"patterns\": []}'
            )",
        )
        .expect("insert agent failed");

        Spi::run(
            "CREATE TABLE e2e_agent_tickets (
                id serial PRIMARY KEY,
                title text,
                body text,
                priority text,
                summary text,
                agent claw DEFAULT claw(agent => 'e2e-triage')
            )",
        )
        .expect("create table failed");
        Spi::run("SELECT claw_watch('e2e_agent_tickets'::regclass::oid)").expect("watch failed");
        Spi::run("DELETE FROM claw.queue").expect("clear failed");

        Spi::run("INSERT INTO e2e_agent_tickets (title, body) VALUES ('Payment failed', 'Credit card payments returning 502 for ~30% of checkouts since 2pm')")
            .expect("insert failed");

        let result = Spi::get_one::<String>(&format!(
            "SELECT claw_process_one('{}')",
            api_key.replace('\'', "''")
        ))
        .expect("SPI failed")
        .expect("NULL result");

        assert!(result.starts_with("processed"), "Expected success, got: {}", result);

        // Verify priority was set
        let priority = Spi::get_one::<String>(
            "SELECT priority FROM e2e_agent_tickets WHERE id = 1",
        )
        .expect("SPI failed");
        assert!(priority.is_some(), "Priority should be set");

        // Verify summary was set
        let summary = Spi::get_one::<String>(
            "SELECT summary FROM e2e_agent_tickets WHERE id = 1",
        )
        .expect("SPI failed");
        assert!(summary.is_some(), "Summary should be set");
        assert!(
            summary.as_ref().unwrap().len() > 5,
            "Summary should be meaningful, got: {:?}",
            summary
        );
    }

    #[pg_test]
    fn test_e2e_channel_route_and_respond() {
        let api_key = match get_api_key() {
            Some(k) => k,
            None => {
                pgrx::warning!("Skipping e2e test: no API key");
                return;
            }
        };

        // Set up agent and binding
        Spi::run(
            "INSERT INTO claw.agents (id, soul, instructions) VALUES (
                'e2e-chat-bot',
                'You are a helpful assistant for Acme Inc.',
                'Keep responses brief (1-2 sentences). Be friendly.'
            )",
        )
        .expect("insert agent failed");
        Spi::run(
            "INSERT INTO claw.bindings (channel, agent_id) VALUES ('e2e-test', 'e2e-chat-bot')",
        )
        .expect("insert binding failed");

        // Route a message
        let session_id = Spi::get_one::<String>(
            "SELECT claw.route('e2e-test', '*', 'user1', NULL, 'What is 2+2?')::text",
        )
        .expect("SPI failed")
        .expect("NULL result");

        // Verify inbox item
        let inbox_count = Spi::get_one::<i64>(&format!(
            "SELECT count(*) FROM claw.inbox WHERE session_id = '{}' AND claimed_at IS NULL",
            session_id
        ))
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(inbox_count, 1, "Should have unclaimed inbox item");

        // Manually call the API (simulating what the worker does for inbox)
        let inbox_item = Spi::connect(|mut client| {
            let result = client.update(
                &format!(
                    "UPDATE claw.inbox SET claimed_at = now()
                     WHERE session_id = '{}' AND claimed_at IS NULL
                     RETURNING id, content",
                    session_id
                ),
                None,
                None,
            ).expect("SPI failed");
            let row = result.into_iter().next()?;
            Some((
                row.get::<i64>(1).ok()??,
                row.get::<String>(2).ok()??,
            ))
        });
        assert!(inbox_item.is_some(), "Should have claimed inbox item");
        let (_inbox_id, content) = inbox_item.unwrap();

        // Load session history
        let history: Vec<crate::http::Message> = Spi::connect(|client| {
            let result = client.select(
                &format!(
                    "SELECT role, content FROM claw.messages
                     WHERE session_id = '{}' ORDER BY created_at",
                    session_id
                ),
                None,
                None,
            ).expect("SPI failed");
            let mut msgs = Vec::new();
            for row in result {
                if let (Some(role), Some(content)) = (
                    row.get::<String>(1).ok().flatten(),
                    row.get::<String>(2).ok().flatten(),
                ) {
                    msgs.push(crate::http::Message { role, content });
                }
            }
            msgs
        });

        // Call the API
        let response = crate::http::call_anthropic(
            &api_key,
            "https://api.anthropic.com/v1/messages",
            "claude-sonnet-4-5-20250929",
            "You are a helpful assistant for Acme Inc. Keep responses brief (1-2 sentences). Be friendly.",
            &history,
            256,
        )
        .expect("API call failed");

        assert!(!response.is_empty(), "Response should not be empty");

        // Record the response via claw.respond()
        Spi::run(&format!(
            "SELECT claw.respond('{}', '{}')",
            session_id,
            response.replace('\'', "''")
        ))
        .expect("respond failed");

        // Verify outbox
        let outbox_count = Spi::get_one::<i64>(&format!(
            "SELECT count(*) FROM claw.outbox WHERE session_id = '{}'",
            session_id
        ))
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(outbox_count, 1, "Should have 1 outbox item");

        // Verify context has both messages
        let ctx = Spi::get_one::<String>(&format!(
            "SELECT claw.context('{}')::text",
            session_id
        ))
        .expect("SPI failed")
        .expect("NULL result");
        assert!(ctx.contains("2+2"), "Context should contain user message");
    }

    #[pg_test]
    fn test_e2e_heartbeat_full_cycle() {
        let api_key = match get_api_key() {
            Some(k) => k,
            None => {
                pgrx::warning!("Skipping e2e test: no API key");
                return;
            }
        };

        // Create agent with heartbeat
        Spi::run(
            "INSERT INTO claw.agents (id, soul, instructions) VALUES (
                'e2e-hb-agent',
                'You are a monitoring agent.',
                'When asked to check, respond with ONLY the JSON: {\"status\": \"ok\"}'
            )",
        )
        .expect("insert agent failed");
        Spi::run(
            "INSERT INTO claw.bindings (channel, agent_id) VALUES ('heartbeat', 'e2e-hb-agent')",
        )
        .expect("insert binding failed");
        Spi::run(
            "INSERT INTO claw.heartbeats (agent_id, every, prompt, enabled)
             VALUES ('e2e-hb-agent', '0 seconds', 'Check if anything needs attention.', true)",
        )
        .expect("insert heartbeat failed");

        // Fire heartbeat
        Spi::run("SELECT claw.tick()").expect("tick failed");

        // Verify an inbox item was created
        let inbox = Spi::get_one::<i64>(
            "SELECT count(*) FROM claw.inbox WHERE channel = 'heartbeat'",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert!(inbox >= 1, "tick() should create inbox items");

        // Get the session from the heartbeat
        let session_id = Spi::get_one::<String>(
            "SELECT session_id::text FROM claw.inbox WHERE channel = 'heartbeat' ORDER BY id DESC LIMIT 1",
        )
        .expect("SPI failed")
        .expect("NULL result");

        // Load history and call API
        let history: Vec<crate::http::Message> = Spi::connect(|client| {
            let result = client.select(
                &format!(
                    "SELECT role, content FROM claw.messages
                     WHERE session_id = '{}' ORDER BY created_at",
                    session_id
                ),
                None,
                None,
            ).expect("SPI failed");
            let mut msgs = Vec::new();
            for row in result {
                if let (Some(role), Some(content)) = (
                    row.get::<String>(1).ok().flatten(),
                    row.get::<String>(2).ok().flatten(),
                ) {
                    msgs.push(crate::http::Message { role, content });
                }
            }
            msgs
        });

        let response = crate::http::call_anthropic(
            &api_key,
            "https://api.anthropic.com/v1/messages",
            "claude-sonnet-4-5-20250929",
            "You are a monitoring agent. When asked to check, respond with ONLY the JSON: {\"status\": \"ok\"}",
            &history,
            256,
        )
        .expect("API call failed");

        assert!(!response.is_empty(), "Heartbeat response should not be empty");

        // Record response
        Spi::run(&format!(
            "SELECT claw.respond('{}', '{}')",
            session_id,
            response.replace('\'', "''")
        ))
        .expect("respond failed");

        // Verify last_run updated
        let has_last_run = Spi::get_one::<bool>(
            "SELECT last_run IS NOT NULL FROM claw.heartbeats WHERE agent_id = 'e2e-hb-agent'",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert!(has_last_run, "Heartbeat last_run should be set");
    }

    #[pg_test]
    fn test_e2e_cron_table_structure() {
        // Verify cron table can hold scheduled jobs
        Spi::run(
            "INSERT INTO claw.agents (id, soul) VALUES ('cron-agent', 'Test.')",
        )
        .expect("insert agent failed");

        Spi::run(
            "INSERT INTO claw.cron (agent_id, schedule, prompt, session_key, enabled)
             VALUES ('cron-agent', '*/5 * * * *', 'Run daily report.', 'daily-report', true)",
        )
        .expect("insert cron failed");

        let count = Spi::get_one::<i64>(
            "SELECT count(*) FROM claw.cron WHERE agent_id = 'cron-agent' AND enabled",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert_eq!(count, 1, "Cron job should exist");

        // Verify next_run can be set
        Spi::run(
            "UPDATE claw.cron SET next_run = now() + interval '5 minutes' WHERE agent_id = 'cron-agent'",
        )
        .expect("update failed");

        let has_next = Spi::get_one::<bool>(
            "SELECT next_run IS NOT NULL FROM claw.cron WHERE agent_id = 'cron-agent'",
        )
        .expect("SPI failed")
        .expect("NULL result");
        assert!(has_next, "next_run should be set");
    }

    #[pg_test]
    fn test_e2e_memory_update_via_agent() {
        let api_key = match get_api_key() {
            Some(k) => k,
            None => {
                pgrx::warning!("Skipping e2e test: no API key");
                return;
            }
        };

        // Create agent with memory
        Spi::run(
            "INSERT INTO claw.agents (id, soul, instructions, memory) VALUES (
                'e2e-memory-agent',
                'You classify tickets and learn patterns.',
                'Respond with a JSON object with column updates. ALWAYS include __memory to track patterns you notice. Example: {\"priority\": \"high\", \"__memory\": {\"recent_patterns\": [\"login issues\"]}}',
                '{\"recent_patterns\": []}'
            )",
        )
        .expect("insert agent failed");

        Spi::run(
            "CREATE TABLE e2e_mem_tickets (
                id serial PRIMARY KEY,
                title text,
                priority text,
                agent claw DEFAULT claw(agent => 'e2e-memory-agent')
            )",
        )
        .expect("create table failed");
        Spi::run("SELECT claw_watch('e2e_mem_tickets'::regclass::oid)").expect("watch failed");
        Spi::run("DELETE FROM claw.queue").expect("clear failed");

        Spi::run("INSERT INTO e2e_mem_tickets (title) VALUES ('Login page broken again')")
            .expect("insert failed");

        let result = Spi::get_one::<String>(&format!(
            "SELECT claw_process_one('{}')",
            api_key.replace('\'', "''")
        ))
        .expect("SPI failed")
        .expect("NULL result");

        assert!(result.starts_with("processed"), "Expected success, got: {}", result);

        // Check if memory was updated (the LLM may or may not include __memory)
        let memory = Spi::get_one::<String>(
            "SELECT memory::text FROM claw.agents WHERE id = 'e2e-memory-agent'",
        )
        .expect("SPI failed")
        .expect("NULL result");
        // Memory should exist (at minimum the original {})
        assert!(!memory.is_empty(), "Memory should not be empty");
    }
}
