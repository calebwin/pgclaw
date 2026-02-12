use pgrx::bgworkers::*;
use pgrx::prelude::*;
use serde_json::Value;
use std::ffi::CStr;
use std::path::PathBuf;
use std::time::Duration;

use crate::http;
use futures::StreamExt;
use tokio::pin;

const DEFAULT_MODEL: &str = "claude-sonnet-4-5-20250929";

/// Register the background worker. Called from _PG_init.
pub fn register_bgworker() {
    BackgroundWorkerBuilder::new("pgclaw worker")
        .set_function("pgclaw_worker_main")
        .set_library("pgclaw")
        .set_argument(0i32.into_datum())
        .enable_spi_access()
        .set_start_time(BgWorkerStartTime::RecoveryFinished)
        .set_restart_time(Some(Duration::from_secs(10)))
        .load();
}

/// Main entry point for the background worker.
#[pg_guard]
#[no_mangle]
pub extern "C" fn pgclaw_worker_main(_arg: pg_sys::Datum) {
    BackgroundWorker::attach_signal_handlers(SignalWakeFlags::SIGHUP | SignalWakeFlags::SIGTERM);

    let database = match crate::GUC_DATABASE.get() {
        Some(db) => match db.to_str() {
            Ok(s) if !s.is_empty() => s.to_string(),
            _ => {
                log!("pgclaw worker: pgclaw.database not set or invalid, exiting");
                return;
            }
        },
        None => {
            log!("pgclaw worker: pgclaw.database not set, exiting");
            return;
        }
    };

    let enabled = crate::GUC_ENABLED.get();
    if !enabled {
        log!("pgclaw worker: pgclaw.enabled = false, exiting");
        return;
    }

    BackgroundWorker::connect_worker_to_spi(Some(&database), None);

    log!(
        "pgclaw worker started, connected to database '{}'",
        database
    );

    while BackgroundWorker::wait_latch(Some(Duration::from_secs(1))) {
        if BackgroundWorker::sighup_received() {
            // Reload config on SIGHUP
        }

        let enabled = crate::GUC_ENABLED.get();
        if !enabled {
            continue;
        }

        // Process row-agent queue
        if process_queue_item() {
            continue; // More work might be available
        }

        // Process channel inbox
        if process_inbox_item() {
            continue;
        }

        // Check heartbeats (less frequently — only when no other work)
        process_heartbeats();
    }

    log!("pgclaw worker shutting down");
}

/// Claim and process one item from claw.queue.
/// Returns true if an item was processed.
fn process_queue_item() -> bool {
    let item = BackgroundWorker::transaction(|| {
        Spi::connect(|client| {
            let result = client.select(
                "UPDATE claw.queue
                 SET claimed_at = now()
                 WHERE id = (
                     SELECT id FROM claw.queue
                     WHERE claimed_at IS NULL
                     ORDER BY id
                     FOR UPDATE SKIP LOCKED
                     LIMIT 1
                 )
                 RETURNING id, table_oid, pk_value, claw_col, row_data::text,
                           event, claw_value, agent_type",
                None,
                None,
            ).expect("SPI failed");

            let row = result.into_iter().next()?;

            Some(QueueItem {
                id: row.get::<i64>(1).ok()??,
                table_oid: row.get::<pg_sys::Oid>(2).ok()??,
                pk_value: row.get::<String>(3).ok()??,
                claw_col: row.get::<String>(4).ok()??,
                row_data: row.get::<String>(5).ok()??,
                event: row.get::<String>(6).ok()??,
                claw_value: row.get::<String>(7).ok()??,
                agent_type: row.get::<String>(8).ok()??,
            })
        })
    });

    let item = match item {
        Some(item) => item,
        None => return false,
    };

    let result = if item.agent_type == "claudecode" {
        process_claudecode_queue_item(&item)
    } else {
        process_model_queue_item(&item)
    };

    BackgroundWorker::transaction(|| {
        Spi::connect(|mut client| {
            match &result {
                Ok(()) => {
                    client
                        .update(
                            &format!(
                                "UPDATE claw.queue SET done_at = now() WHERE id = {}",
                                item.id
                            ),
                            None,
                            None,
                        )
                        .expect("SPI failed");
                }
                Err(e) => {
                    client
                        .update(
                            &format!(
                                "UPDATE claw.queue SET done_at = now(), error = '{}' WHERE id = {}",
                                e.replace('\'', "''"),
                                item.id
                            ),
                            None,
                            None,
                        )
                        .expect("SPI failed");
                }
            }
        })
    });

    true
}

/// Process a single model-type queue item: build prompt, call LLM, update row.
fn process_model_queue_item(item: &QueueItem) -> Result<(), String> {
    let api_key = crate::GUC_API_KEY
        .get()
        .ok_or("pgclaw.api_key not set")?
        .to_str()
        .map_err(|_| "pgclaw.api_key is not valid UTF-8")?
        .to_string();

    let provider = crate::get_provider();
    let api_url = crate::get_api_url();

    // Resolve agent config
    let (model, system_prompt) = resolve_agent_config(item)?;

    // Load conversation history
    let history = load_row_history(item);

    // Build user message with row context
    let user_content = format!(
        "Event: {} on table (oid={}), row pk={}.\n\nCurrent row state:\n{}\n\nRespond with a JSON object of columns to update, e.g. {{\"column\": \"value\"}}.\nOr {{}} if no changes needed.\nTo update agent memory, include {{\"__memory\": {{...}}}}.",
        item.event, item.table_oid.as_u32(), item.pk_value, item.row_data
    );

    // Build messages array
    let mut messages: Vec<http::Message> = Vec::new();
    for h in &history {
        messages.push(h.clone());
    }
    messages.push(http::Message {
        role: "user".to_string(),
        content: user_content.clone(),
    });

    // Call LLM
    let response = http::call_llm(&provider, &api_key, api_url.as_deref(), &model, &system_prompt, &messages, 1024)?;

    // Record in history
    BackgroundWorker::transaction(|| {
        Spi::run(&format!(
            "INSERT INTO claw.history (table_oid, pk_value, claw_col, role, content)
             VALUES ({}, '{}', '{}', 'user', '{}')",
            item.table_oid.as_u32(),
            item.pk_value.replace('\'', "''"),
            item.claw_col.replace('\'', "''"),
            user_content.replace('\'', "''")
        ))
        .expect("SPI failed");

        Spi::run(&format!(
            "INSERT INTO claw.history (table_oid, pk_value, claw_col, role, content)
             VALUES ({}, '{}', '{}', 'assistant', '{}')",
            item.table_oid.as_u32(),
            item.pk_value.replace('\'', "''"),
            item.claw_col.replace('\'', "''"),
            response.replace('\'', "''")
        ))
        .expect("SPI failed");
    });

    // Extract and apply column updates
    if let Some(updates) = http::extract_column_updates(&response) {
        apply_row_updates(item, &updates)?;
    }

    Ok(())
}

/// Process a single claudecode-type queue item: set up workspace, spawn Claude Code agent.
fn process_claudecode_queue_item(item: &QueueItem) -> Result<(), String> {
    // Resolve agent config (need workspace path, soul, instructions)
    let agent = load_full_agent_config(item)?;

    // Resolve workspace path
    let workspace_path = resolve_workspace_path(&agent, item)?;

    // Create workspace directory
    std::fs::create_dir_all(&workspace_path)
        .map_err(|e| format!("failed to create workspace: {}", e))?;

    // Write agent files into workspace
    if let Some(soul) = &agent.soul {
        if !soul.is_empty() {
            std::fs::write(workspace_path.join("SOUL.md"), soul)
                .map_err(|e| format!("write SOUL.md: {}", e))?;
        }
    }
    if let Some(instructions) = &agent.instructions {
        if !instructions.is_empty() {
            std::fs::write(workspace_path.join("AGENTS.md"), instructions)
                .map_err(|e| format!("write AGENTS.md: {}", e))?;
        }
    }
    std::fs::write(workspace_path.join("context.json"), &item.row_data)
        .map_err(|e| format!("write context.json: {}", e))?;

    // Build system prompt
    let system_prompt = build_system_prompt(
        &agent.soul,
        &agent.instructions,
        &agent.user_context,
        &agent.memory,
    );

    // Build the prompt for Claude Code
    let prompt = format!(
        "Event: {} on table (oid={}), row pk={}.\n\n\
         Current row state (also in context.json):\n{}\n\n\
         Respond with a JSON object of columns to update, e.g. {{\"column\": \"value\"}}.\n\
         Or {{}} if no changes needed.\n\
         To update agent memory, include {{\"__memory\": {{...}}}}.",
        item.event, item.table_oid.as_u32(), item.pk_value, item.row_data
    );

    // Spawn Claude Code agent via SDK
    let mut options = claude_agent_sdk::ClaudeAgentOptions::builder()
        .system_prompt(system_prompt.clone())
        .cwd(workspace_path)
        .permission_mode(claude_agent_sdk::PermissionMode::AcceptEdits)
        .build();
    options.model = Some(agent.model.clone());

    let response = http::runtime().block_on(async {
        let stream = claude_agent_sdk::query(&prompt, Some(options))
            .await
            .map_err(|e| format!("Claude Code spawn error: {}", e))?;
        pin!(stream);

        let mut result_text = String::new();
        while let Some(msg) = stream.next().await {
            match msg {
                Ok(claude_agent_sdk::Message::Result { result, .. }) => {
                    if let Some(text) = result {
                        result_text = text;
                    }
                }
                Ok(claude_agent_sdk::Message::Assistant { message, .. }) => {
                    for block in &message.content {
                        if let claude_agent_sdk::ContentBlock::Text { text } = block {
                            result_text.push_str(text);
                        }
                    }
                }
                Ok(_) => {}
                Err(e) => return Err(format!("Claude Code stream error: {}", e)),
            }
        }
        Ok::<String, String>(result_text)
    })?;

    // Record in history
    BackgroundWorker::transaction(|| {
        Spi::run(&format!(
            "INSERT INTO claw.history (table_oid, pk_value, claw_col, role, content)
             VALUES ({}, '{}', '{}', 'user', '{}')",
            item.table_oid.as_u32(),
            item.pk_value.replace('\'', "''"),
            item.claw_col.replace('\'', "''"),
            prompt.replace('\'', "''")
        ))
        .expect("SPI failed");

        Spi::run(&format!(
            "INSERT INTO claw.history (table_oid, pk_value, claw_col, role, content)
             VALUES ({}, '{}', '{}', 'assistant', '{}')",
            item.table_oid.as_u32(),
            item.pk_value.replace('\'', "''"),
            item.claw_col.replace('\'', "''"),
            response.replace('\'', "''")
        ))
        .expect("SPI failed");
    });

    // Extract and apply column updates
    if let Some(updates) = http::extract_column_updates(&response) {
        apply_row_updates(item, &updates)?;
    }

    Ok(())
}

/// Load full agent config from the database for a queue item.
fn load_full_agent_config(item: &QueueItem) -> Result<AgentConfig, String> {
    let agent_id = item.claw_value
        .strip_prefix("agent:")
        .ok_or("claudecode items must use agent: prefix")?
        .split(':')
        .next()
        .ok_or("invalid agent reference")?;

    let agent = BackgroundWorker::transaction(|| {
        Spi::connect(|client| {
            let result = client.select(
                &format!(
                    "SELECT model, soul, instructions, user_context, memory::text, workspace
                     FROM claw.agents WHERE id = '{}'",
                    agent_id.replace('\'', "''")
                ),
                None,
                None,
            ).expect("SPI failed");

            result.into_iter().next().map(|row| AgentConfig {
                model: row.get::<String>(1).ok().flatten().unwrap_or_else(|| DEFAULT_MODEL.to_string()),
                soul: row.get::<String>(2).ok().flatten(),
                instructions: row.get::<String>(3).ok().flatten(),
                user_context: row.get::<String>(4).ok().flatten(),
                memory: row.get::<String>(5).ok().flatten(),
                workspace: row.get::<String>(6).ok().flatten(),
            })
        })
    });

    agent.ok_or_else(|| format!("agent '{}' not found", agent_id))
}

/// Resolve workspace directory path from agent config and queue item.
fn resolve_workspace_path(agent: &AgentConfig, item: &QueueItem) -> Result<PathBuf, String> {
    let workspace = agent.workspace.as_deref().ok_or("agent has no workspace configured")?;

    // Get table name for path construction
    let table_name = BackgroundWorker::transaction(|| {
        Spi::get_one::<String>(&format!(
            "SELECT relname::text FROM pg_class WHERE oid = {}",
            item.table_oid.as_u32()
        ))
        .expect("SPI failed")
        .expect("table not found")
    });

    let agent_id = item.claw_value
        .strip_prefix("agent:")
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("unknown");

    if workspace == "auto" {
        let base_dir = crate::get_workspace_dir();
        Ok(PathBuf::from(base_dir)
            .join(agent_id)
            .join(&table_name)
            .join(&item.pk_value))
    } else {
        // Template: substitute {agent}, {table}, {pk}
        let resolved = workspace
            .replace("{agent}", agent_id)
            .replace("{table}", &table_name)
            .replace("{pk}", &item.pk_value);
        Ok(PathBuf::from(resolved))
    }
}

/// Resolve model and system prompt from a claw value.
fn resolve_agent_config(item: &QueueItem) -> Result<(String, String), String> {
    let claw_value = &item.claw_value;

    if let Some(rest) = claw_value.strip_prefix("agent:") {
        let parts: Vec<&str> = rest.splitn(2, ':').collect();
        let agent_id = parts[0];
        let model_override = parts.get(1).map(|s| s.to_string());

        // Look up agent
        let agent = BackgroundWorker::transaction(|| {
            Spi::connect(|client| {
                let result = client.select(
                    &format!(
                        "SELECT model, soul, instructions, user_context, memory::text, workspace
                         FROM claw.agents WHERE id = '{}'",
                        agent_id.replace('\'', "''")
                    ),
                    None,
                    None,
                ).expect("SPI failed");

                result.into_iter().next().map(|row| AgentConfig {
                    model: row.get::<String>(1).ok().flatten().unwrap_or_else(|| DEFAULT_MODEL.to_string()),
                    soul: row.get::<String>(2).ok().flatten(),
                    instructions: row.get::<String>(3).ok().flatten(),
                    user_context: row.get::<String>(4).ok().flatten(),
                    memory: row.get::<String>(5).ok().flatten(),
                    workspace: row.get::<String>(6).ok().flatten(),
                })
            })
        });

        let agent = agent.ok_or_else(|| format!("agent '{}' not found", agent_id))?;

        let model = model_override.unwrap_or(agent.model);
        let system_prompt = build_system_prompt(&agent.soul, &agent.instructions, &agent.user_context, &agent.memory);

        Ok((model, system_prompt))
    } else {
        // Inline claw — parse model:prompt or just prompt
        let default_model = crate::GUC_DEFAULT_MODEL
            .get()
            .map(|s: &CStr| s.to_str().unwrap_or(DEFAULT_MODEL).to_string())
            .unwrap_or_else(|| DEFAULT_MODEL.to_string());

        if let Some(colon_pos) = claw_value.find(':') {
            let before = &claw_value[..colon_pos];
            if !before.contains(' ') {
                let model = before.to_string();
                let prompt = claw_value[colon_pos + 1..].to_string();
                return Ok((model, prompt));
            }
        }

        Ok((default_model, claw_value.clone()))
    }
}

/// Build system prompt from agent fields (mirroring OpenClaw's session-start ritual).
fn build_system_prompt(
    soul: &Option<String>,
    instructions: &Option<String>,
    user_context: &Option<String>,
    memory: &Option<String>,
) -> String {
    let mut parts = Vec::new();

    if let Some(s) = soul {
        if !s.is_empty() {
            parts.push(s.clone());
        }
    }
    if let Some(s) = instructions {
        if !s.is_empty() {
            parts.push(s.clone());
        }
    }
    if let Some(s) = user_context {
        if !s.is_empty() {
            parts.push(format!("About the user: {}", s));
        }
    }
    if let Some(s) = memory {
        if !s.is_empty() && s != "{}" {
            parts.push(format!("Your memory: {}", s));
        }
    }

    if parts.is_empty() {
        "You are a helpful assistant.".to_string()
    } else {
        parts.join("\n\n")
    }
}

/// Load conversation history for a row-agent instance.
fn load_row_history(item: &QueueItem) -> Vec<http::Message> {
    BackgroundWorker::transaction(|| {
        Spi::connect(|client| {
            let result = client.select(
                &format!(
                    "SELECT role, content FROM claw.history
                     WHERE table_oid = {} AND pk_value = '{}' AND claw_col = '{}'
                     ORDER BY created_at
                     LIMIT 20",
                    item.table_oid.as_u32(),
                    item.pk_value.replace('\'', "''"),
                    item.claw_col.replace('\'', "''")
                ),
                None,
                None,
            ).expect("SPI failed");

            let mut messages = Vec::new();
            for row in result {
                if let (Some(role), Some(content)) = (
                    row.get::<String>(1).ok().flatten(),
                    row.get::<String>(2).ok().flatten(),
                ) {
                    messages.push(http::Message { role, content });
                }
            }
            messages
        })
    })
}

/// Apply column updates to the target row.
fn apply_row_updates(
    item: &QueueItem,
    updates: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    if updates.is_empty() {
        return Ok(());
    }

    // Handle __memory updates separately
    let memory_update = updates.get("__memory");
    let column_updates: serde_json::Map<String, Value> = updates
        .iter()
        .filter(|(k, _)| k.as_str() != "__memory")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    // Get table name from OID
    let table_name = BackgroundWorker::transaction(|| {
        Spi::get_one::<String>(&format!(
            "SELECT relname::text FROM pg_class WHERE oid = {}",
            item.table_oid.as_u32()
        ))
        .expect("SPI failed")
        .expect("table not found")
    });

    // Get PK column names
    let pk_columns = BackgroundWorker::transaction(|| {
        Spi::get_one::<Vec<String>>(&format!(
            "SELECT pk_columns FROM claw.watched WHERE table_oid = {}",
            item.table_oid.as_u32()
        ))
        .expect("SPI failed")
        .expect("watched table not found")
    });

    if !column_updates.is_empty() {
        // Build SET clause
        let set_parts: Vec<String> = column_updates
            .iter()
            .map(|(col, val)| {
                let val_str = match val {
                    Value::String(s) => format!("'{}'", s.replace('\'', "''")),
                    Value::Null => "NULL".to_string(),
                    other => format!("'{}'", other.to_string().replace('\'', "''")),
                };
                format!("{} = {}", col, val_str)
            })
            .collect();

        // Build WHERE clause from PK
        let pk_values: Vec<&str> = item.pk_value.split('|').collect();
        let where_parts: Vec<String> = pk_columns
            .iter()
            .zip(pk_values.iter())
            .map(|(col, val)| format!("{} = '{}'", col, val.replace('\'', "''")))
            .collect();

        let sql = format!(
            "SET pgclaw.skip_trigger = 'true'; UPDATE {} SET {} WHERE {}",
            table_name,
            set_parts.join(", "),
            where_parts.join(" AND ")
        );

        BackgroundWorker::transaction(|| {
            Spi::run(&sql).expect("failed to update row");
        });
    }

    // Handle memory updates
    if let Some(mem) = memory_update {
        if let Some(agent_ref) = item.claw_value.strip_prefix("agent:") {
            let agent_id = agent_ref.split(':').next().unwrap_or(agent_ref);
            let mem_json = serde_json::to_string(mem).unwrap_or_else(|_| "{}".to_string());

            BackgroundWorker::transaction(|| {
                Spi::run(&format!(
                    "UPDATE claw.agents SET memory = memory || '{}' WHERE id = '{}'",
                    mem_json.replace('\'', "''"),
                    agent_id.replace('\'', "''")
                ))
                .expect("failed to update agent memory");
            });
        }
    }

    Ok(())
}

/// Process one item from the channel inbox.
fn process_inbox_item() -> bool {
    let item = BackgroundWorker::transaction(|| {
        Spi::connect(|mut client| {
            let result = client.select(
                "SELECT i.id, i.session_id::text, i.content,
                        a.id as agent_id, a.model, a.soul, a.instructions,
                        a.user_context, a.memory::text, a.config::text
                 FROM claw.inbox i
                 JOIN claw.sessions s ON s.id = i.session_id
                 JOIN claw.agents a ON a.id = s.agent_id
                 WHERE i.claimed_at IS NULL
                 ORDER BY i.id
                 LIMIT 1
                 FOR UPDATE OF i SKIP LOCKED",
                None,
                None,
            ).expect("SPI failed");

            let row = result.into_iter().next()?;

            let inbox_id = row.get::<i64>(1).ok()??;

            // Mark as claimed
            client
                .update(
                    &format!("UPDATE claw.inbox SET claimed_at = now() WHERE id = {}", inbox_id),
                    None,
                    None,
                )
                .expect("SPI failed");

            Some(InboxItem {
                id: inbox_id,
                session_id: row.get::<String>(2).ok()??,
                content: row.get::<String>(3).ok()??,
                agent_id: row.get::<String>(4).ok()??,
                model: row.get::<String>(5).ok().flatten().unwrap_or_else(|| DEFAULT_MODEL.to_string()),
                soul: row.get::<String>(6).ok().flatten(),
                instructions: row.get::<String>(7).ok().flatten(),
                user_context: row.get::<String>(8).ok().flatten(),
                memory: row.get::<String>(9).ok().flatten(),
            })
        })
    });

    let item = match item {
        Some(i) => i,
        None => return false,
    };

    let api_key = match crate::GUC_API_KEY.get() {
        Some(k) => {
            let k: &CStr = k;
            k.to_str().unwrap_or("").to_string()
        }
        None => {
            warning!("pgclaw: api_key not set, skipping inbox item {}", item.id);
            return true;
        }
    };

    let provider = crate::get_provider();
    let api_url = crate::get_api_url();

    let system_prompt = build_system_prompt(
        &item.soul,
        &item.instructions,
        &item.user_context,
        &item.memory,
    );

    // Load session history
    let history: Vec<http::Message> = BackgroundWorker::transaction(|| {
        Spi::connect(|client| {
            let result = client.select(
                &format!(
                    "SELECT role, content FROM claw.messages
                     WHERE session_id = '{}'
                     ORDER BY created_at
                     LIMIT 50",
                    item.session_id.replace('\'', "''")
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
                    msgs.push(http::Message { role, content });
                }
            }
            msgs
        })
    });

    // Call LLM
    match http::call_llm(&provider, &api_key, api_url.as_deref(), &item.model, &system_prompt, &history, 4096) {
        Ok(response) => {
            BackgroundWorker::transaction(|| {
                Spi::run(&format!(
                    "SELECT claw.respond('{}', '{}')",
                    item.session_id.replace('\'', "''"),
                    response.replace('\'', "''")
                ))
                .expect("SPI failed");
            });
        }
        Err(e) => {
            warning!("pgclaw: LLM call failed for inbox {}: {}", item.id, e);
        }
    }

    true
}

/// Check and fire due heartbeats.
fn process_heartbeats() {
    BackgroundWorker::transaction(|| {
        Spi::run("SELECT claw.tick()").ok();
    });
}

// ── Internal types ────────────────────────────────────────────────────

struct QueueItem {
    id: i64,
    table_oid: pg_sys::Oid,
    pk_value: String,
    claw_col: String,
    row_data: String,
    event: String,
    claw_value: String,
    agent_type: String,
}

struct AgentConfig {
    model: String,
    soul: Option<String>,
    instructions: Option<String>,
    user_context: Option<String>,
    memory: Option<String>,
    workspace: Option<String>,
}

struct InboxItem {
    id: i64,
    session_id: String,
    content: String,
    agent_id: String,
    model: String,
    soul: Option<String>,
    instructions: Option<String>,
    user_context: Option<String>,
    memory: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_system_prompt_all_fields() {
        let result = build_system_prompt(
            &Some("You are a ticket classifier.".to_string()),
            &Some("Set priority and summary.".to_string()),
            &Some("Caleb, a developer".to_string()),
            &Some(r#"{"patterns": ["login issues"]}"#.to_string()),
        );
        assert!(result.contains("You are a ticket classifier."));
        assert!(result.contains("Set priority and summary."));
        assert!(result.contains("About the user: Caleb, a developer"));
        assert!(result.contains("Your memory:"));
        assert!(result.contains("login issues"));
    }

    #[test]
    fn test_build_system_prompt_empty() {
        let result = build_system_prompt(&None, &None, &None, &None);
        assert_eq!(result, "You are a helpful assistant.");
    }

    #[test]
    fn test_build_system_prompt_soul_only() {
        let result = build_system_prompt(
            &Some("You are a meticulous engineer.".to_string()),
            &None,
            &None,
            &None,
        );
        assert_eq!(result, "You are a meticulous engineer.");
    }

    #[test]
    fn test_build_system_prompt_skips_empty_strings() {
        let result = build_system_prompt(
            &Some("".to_string()),
            &Some("".to_string()),
            &None,
            &None,
        );
        assert_eq!(result, "You are a helpful assistant.");
    }

    #[test]
    fn test_build_system_prompt_skips_empty_memory() {
        let result = build_system_prompt(
            &Some("Soul text.".to_string()),
            &None,
            &None,
            &Some("{}".to_string()),
        );
        assert_eq!(result, "Soul text.");
        assert!(!result.contains("memory"));
    }

    #[test]
    fn test_build_system_prompt_instructions_only() {
        let result = build_system_prompt(
            &None,
            &Some("Always respond in JSON.".to_string()),
            &None,
            &None,
        );
        assert_eq!(result, "Always respond in JSON.");
    }

    #[test]
    fn test_build_system_prompt_parts_joined_with_double_newline() {
        let result = build_system_prompt(
            &Some("Soul.".to_string()),
            &Some("Instructions.".to_string()),
            &None,
            &None,
        );
        assert_eq!(result, "Soul.\n\nInstructions.");
    }
}
