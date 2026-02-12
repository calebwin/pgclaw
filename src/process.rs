use pgrx::prelude::*;
use serde_json::Value;

use crate::http;

/// Process the next unclaimed item in claw.queue using the given API key.
/// Returns a description of what happened, or NULL if the queue was empty.
///
/// Optionally specify provider ('anthropic' or 'openai') and api_url.
/// Defaults to the GUC settings, falling back to Anthropic.
///
/// This is useful for testing and manual processing when the background worker
/// is not running.
#[pg_extern]
fn claw_process_one(
    api_key: String,
    provider: default!(Option<String>, "NULL"),
    api_url: default!(Option<String>, "NULL"),
) -> Option<String> {
    let provider = provider.unwrap_or_else(crate::get_provider);
    let api_url = api_url.or_else(crate::get_api_url);

    // Claim one item
    let item = Spi::connect(|mut client| {
        let result = client
            .update(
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
            )
            .expect("SPI failed");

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
    });

    let item = match item {
        Some(item) => item,
        None => return None,
    };

    if item.agent_type == "claudecode" {
        mark_done(&item, "skipped: claudecode agent type");
        return Some("skipped: claudecode agent type".to_string());
    }

    // Resolve agent config
    let (model, system_prompt) = match resolve_config(&item) {
        Ok(v) => v,
        Err(e) => {
            mark_done(&item, &format!("error: {}", e));
            return Some(format!("error: {}", e));
        }
    };

    // Load history
    let history = load_history(&item);

    // Build user message
    let user_content = format!(
        "Event: {} on table (oid={}), row pk={}.\n\nCurrent row state:\n{}\n\nRespond with a JSON object of columns to update, e.g. {{\"column\": \"value\"}}.\nOr {{}} if no changes needed.\nTo update agent memory, include {{\"__memory\": {{...}}}}.",
        item.event, item.table_oid.as_u32(), item.pk_value, item.row_data
    );

    let mut messages: Vec<http::Message> = history;
    messages.push(http::Message {
        role: "user".to_string(),
        content: user_content.clone(),
    });

    // Call LLM
    let response = match http::call_llm(&provider, &api_key, api_url.as_deref(), &model, &system_prompt, &messages, 1024) {
        Ok(r) => r,
        Err(e) => {
            mark_done(&item, &format!("LLM error: {}", e));
            return Some(format!("LLM error: {}", e));
        }
    };

    // Record history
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

    // Apply updates
    if let Some(updates) = http::extract_column_updates(&response) {
        if let Err(e) = apply_updates(&item, &updates) {
            mark_done(&item, &format!("update error: {}", e));
            return Some(format!("update error: {}", e));
        }
    }

    mark_done(&item, "");
    Some(format!("processed queue item {}: {}", item.id, response))
}

const DEFAULT_MODEL: &str = "claude-sonnet-4-5-20250929";

fn resolve_config(item: &QueueItem) -> Result<(String, String), String> {
    let claw_value = &item.claw_value;

    if let Some(rest) = claw_value.strip_prefix("agent:") {
        let parts: Vec<&str> = rest.splitn(2, ':').collect();
        let agent_id = parts[0];
        let model_override = parts.get(1).map(|s| s.to_string());

        let agent = Spi::connect(|client| {
            let result = client
                .select(
                    &format!(
                        "SELECT model, soul, instructions, user_context, memory::text
                         FROM claw.agents WHERE id = '{}'",
                        agent_id.replace('\'', "''")
                    ),
                    None,
                    None,
                )
                .expect("SPI failed");

            result.into_iter().next().map(|row| AgentConfig {
                model: row
                    .get::<String>(1)
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| DEFAULT_MODEL.to_string()),
                soul: row.get::<String>(2).ok().flatten(),
                instructions: row.get::<String>(3).ok().flatten(),
                user_context: row.get::<String>(4).ok().flatten(),
                memory: row.get::<String>(5).ok().flatten(),
            })
        });

        let agent = agent.ok_or_else(|| format!("agent '{}' not found", agent_id))?;
        let model = model_override.unwrap_or(agent.model);

        let mut parts = Vec::new();
        if let Some(s) = &agent.soul {
            if !s.is_empty() { parts.push(s.clone()); }
        }
        if let Some(s) = &agent.instructions {
            if !s.is_empty() { parts.push(s.clone()); }
        }
        if let Some(s) = &agent.user_context {
            if !s.is_empty() { parts.push(format!("About the user: {}", s)); }
        }
        if let Some(s) = &agent.memory {
            if !s.is_empty() && s != "{}" { parts.push(format!("Your memory: {}", s)); }
        }
        let system_prompt = if parts.is_empty() {
            "You are a helpful assistant.".to_string()
        } else {
            parts.join("\n\n")
        };

        Ok((model, system_prompt))
    } else {
        if let Some(colon_pos) = claw_value.find(':') {
            let before = &claw_value[..colon_pos];
            if !before.contains(' ') {
                let model = before.to_string();
                let prompt = claw_value[colon_pos + 1..].to_string();
                return Ok((model, prompt));
            }
        }
        Ok((DEFAULT_MODEL.to_string(), claw_value.clone()))
    }
}

fn load_history(item: &QueueItem) -> Vec<http::Message> {
    Spi::connect(|client| {
        let result = client
            .select(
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
            )
            .expect("SPI failed");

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
}

fn apply_updates(
    item: &QueueItem,
    updates: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    if updates.is_empty() {
        return Ok(());
    }

    let memory_update = updates.get("__memory");
    let column_updates: serde_json::Map<String, Value> = updates
        .iter()
        .filter(|(k, _)| k.as_str() != "__memory")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let table_name = Spi::get_one::<String>(&format!(
        "SELECT relname::text FROM pg_class WHERE oid = {}",
        item.table_oid.as_u32()
    ))
    .expect("SPI failed")
    .expect("table not found");

    let pk_columns = Spi::get_one::<Vec<String>>(&format!(
        "SELECT pk_columns FROM claw.watched WHERE table_oid = {}",
        item.table_oid.as_u32()
    ))
    .expect("SPI failed")
    .expect("watched table not found");

    if !column_updates.is_empty() {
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

        let pk_values: Vec<&str> = item.pk_value.split('|').collect();
        let where_parts: Vec<String> = pk_columns
            .iter()
            .zip(pk_values.iter())
            .map(|(col, val)| format!("{} = '{}'", col, val.replace('\'', "''")))
            .collect();

        let sql = format!(
            "SET pgclaw.skip_trigger = 'true'; UPDATE {} SET {} WHERE {}; SET pgclaw.skip_trigger = 'false'",
            table_name,
            set_parts.join(", "),
            where_parts.join(" AND ")
        );

        Spi::run(&sql).map_err(|e| format!("update failed: {}", e))?;
    }

    if let Some(mem) = memory_update {
        if let Some(agent_ref) = item.claw_value.strip_prefix("agent:") {
            let agent_id = agent_ref.split(':').next().unwrap_or(agent_ref);
            let mem_json = serde_json::to_string(mem).unwrap_or_else(|_| "{}".to_string());

            Spi::run(&format!(
                "UPDATE claw.agents SET memory = memory || '{}' WHERE id = '{}'",
                mem_json.replace('\'', "''"),
                agent_id.replace('\'', "''")
            ))
            .map_err(|e| format!("memory update failed: {}", e))?;
        }
    }

    Ok(())
}

fn mark_done(item: &QueueItem, error: &str) {
    if error.is_empty() {
        Spi::run(&format!(
            "UPDATE claw.queue SET done_at = now() WHERE id = {}",
            item.id
        ))
        .expect("SPI failed");
    } else {
        Spi::run(&format!(
            "UPDATE claw.queue SET done_at = now(), error = '{}' WHERE id = {}",
            error.replace('\'', "''"),
            item.id
        ))
        .expect("SPI failed");
    }
}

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
}
