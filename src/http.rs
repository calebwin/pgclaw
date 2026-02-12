use rig::client::CompletionClient;
use rig::completion::Chat;
use rig::message::Message as RigMessage;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::OnceLock;

// ── Internal message type ────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Message {
    pub role: String,
    pub content: String,
}

// ── Tokio runtime for async-to-sync bridge ───────────────────────────

pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("failed to create tokio runtime")
    })
}

// ── Unified LLM call ─────────────────────────────────────────────────

/// Call an LLM API via rig and return the assistant's text response.
///
/// Supports Anthropic, OpenAI (and any OpenAI-compatible API), Ollama, and more.
/// The `provider` string selects which rig provider to use.
/// Optional `api_url` overrides the default endpoint for the provider.
pub fn call_llm(
    provider: &str,
    api_key: &str,
    api_url: Option<&str>,
    model: &str,
    system_prompt: &str,
    messages: &[Message],
    _max_tokens: u32,
) -> Result<String, String> {
    runtime().block_on(call_llm_async(
        provider,
        api_key,
        api_url,
        model,
        system_prompt,
        messages,
    ))
}

/// Convert our internal messages to rig messages and split into history + prompt.
fn prepare_messages(messages: &[Message]) -> (Vec<RigMessage>, RigMessage) {
    let rig_msgs: Vec<RigMessage> = messages
        .iter()
        .map(|m| match m.role.as_str() {
            "assistant" => RigMessage::assistant(&m.content),
            _ => RigMessage::user(&m.content),
        })
        .collect();

    if rig_msgs.is_empty() {
        (vec![], RigMessage::user(""))
    } else {
        let mut history = rig_msgs;
        let prompt = history.pop().unwrap();
        (history, prompt)
    }
}

async fn call_llm_async(
    provider: &str,
    api_key: &str,
    api_url: Option<&str>,
    model: &str,
    system_prompt: &str,
    messages: &[Message],
) -> Result<String, String> {
    let (history, prompt) = prepare_messages(messages);

    // Use provider-specific rig client, falling back to Anthropic.
    // Each provider branch creates a client, builds an agent, and calls chat.
    // Macro for standard providers that use Client::new(api_key)
    macro_rules! standard_provider {
        ($mod:ident) => {{
            let client: rig::providers::$mod::Client<reqwest::Client> =
                rig::providers::$mod::Client::new(api_key)
                    .map_err(|e| format!("client error: {}", e))?;
            let agent = client.agent(model).preamble(system_prompt).build();
            agent.chat(prompt, history).await.map_err(|e| format!("LLM error: {}", e))
        }};
    }

    // Macro for providers that support custom base_url via builder
    macro_rules! builder_provider {
        ($mod:ident) => {{
            let client: rig::providers::$mod::Client<reqwest::Client> = if let Some(url) = api_url {
                rig::providers::$mod::Client::builder()
                    .api_key(api_key)
                    .base_url(url)
                    .build()
                    .map_err(|e| format!("client error: {}", e))?
            } else {
                rig::providers::$mod::Client::builder()
                    .api_key(api_key)
                    .build()
                    .map_err(|e| format!("client error: {}", e))?
            };
            let agent = client.agent(model).preamble(system_prompt).build();
            agent.chat(prompt, history).await.map_err(|e| format!("LLM error: {}", e))
        }};
    }

    match provider.to_lowercase().as_str() {
        // Providers with custom base_url support
        "openai" => builder_provider!(openai),
        "anthropic" => builder_provider!(anthropic),

        // Ollama: local, no API key
        "ollama" => {
            let client: rig::providers::ollama::Client<reqwest::Client> =
                rig::providers::ollama::Client::new(rig::client::Nothing)
                    .map_err(|e| format!("client error: {}", e))?;
            let agent = client.agent(model).preamble(system_prompt).build();
            agent.chat(prompt, history).await.map_err(|e| format!("LLM error: {}", e))
        }

        // Gemini: query-parameter auth
        "gemini" => standard_provider!(gemini),

        // Standard providers (bearer token auth)
        "groq" => standard_provider!(groq),
        "together" => standard_provider!(together),
        "deepseek" => standard_provider!(deepseek),
        "perplexity" => standard_provider!(perplexity),
        "cohere" => standard_provider!(cohere),
        "mistral" => standard_provider!(mistral),
        "moonshot" => standard_provider!(moonshot),
        "openrouter" => standard_provider!(openrouter),
        "xai" => standard_provider!(xai),
        "hyperbolic" => standard_provider!(hyperbolic),
        "mira" => standard_provider!(mira),
        "galadriel" => standard_provider!(galadriel),

        // Default: Anthropic
        _ => builder_provider!(anthropic),
    }
}

/// Convenience wrapper for simple one-shot Anthropic calls (used in tests).
pub fn call_anthropic(
    api_key: &str,
    _api_url: &str,
    model: &str,
    system_prompt: &str,
    messages: &[Message],
    _max_tokens: u32,
) -> Result<String, String> {
    call_llm("anthropic", api_key, None, model, system_prompt, messages, 0)
}

/// Call the Anthropic API with a simple user message (convenience wrapper).
pub fn call_anthropic_simple(
    api_key: &str,
    model: &str,
    system_prompt: &str,
    user_message: &str,
) -> Result<String, String> {
    let messages = vec![Message {
        role: "user".to_string(),
        content: user_message.to_string(),
    }];
    call_llm("anthropic", api_key, None, model, system_prompt, &messages, 0)
}

// ── JSON extraction ──────────────────────────────────────────────────

/// Extract JSON column updates from an LLM response.
///
/// The response should contain a JSON object like {"priority": "high", "summary": "..."}.
/// We look for the first `{...}` in the response text.
pub fn extract_column_updates(response: &str) -> Option<serde_json::Map<String, Value>> {
    let start = response.find('{')?;
    let s = &response[start..];

    let mut depth = 0;
    let mut end = None;
    for (i, ch) in s.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(i + 1);
                    break;
                }
            }
            _ => {}
        }
    }

    let json_str = &s[..end?];
    let value: Value = serde_json::from_str(json_str).ok()?;
    value.as_object().cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── extract_column_updates ────────────────────────────────────────

    #[test]
    fn test_extract_simple_json() {
        let resp = r#"{"priority": "high"}"#;
        let updates = extract_column_updates(resp).unwrap();
        assert_eq!(updates.get("priority").unwrap(), "high");
    }

    #[test]
    fn test_extract_multiple_columns() {
        let resp = r#"{"priority": "high", "summary": "Server is down"}"#;
        let updates = extract_column_updates(resp).unwrap();
        assert_eq!(updates.get("priority").unwrap(), "high");
        assert_eq!(updates.get("summary").unwrap(), "Server is down");
    }

    #[test]
    fn test_extract_with_surrounding_text() {
        let resp = "Based on the ticket, I'll set:\n{\"priority\": \"critical\"}\nDone.";
        let updates = extract_column_updates(resp).unwrap();
        assert_eq!(updates.get("priority").unwrap(), "critical");
    }

    #[test]
    fn test_extract_no_json() {
        let resp = "I don't see any issues here.";
        assert!(extract_column_updates(resp).is_none());
    }

    #[test]
    fn test_extract_empty_object() {
        let resp = "{}";
        let updates = extract_column_updates(resp).unwrap();
        assert!(updates.is_empty());
    }

    #[test]
    fn test_extract_nested_json() {
        let resp = r#"{"priority": "high", "__memory": {"last_seen": "critical ticket"}}"#;
        let updates = extract_column_updates(resp).unwrap();
        assert_eq!(updates.get("priority").unwrap(), "high");
        assert!(updates.get("__memory").unwrap().is_object());
    }

    #[test]
    fn test_extract_with_code_fence() {
        let resp = "Here's the update:\n```json\n{\"status\": \"resolved\"}\n```";
        let updates = extract_column_updates(resp).unwrap();
        assert_eq!(updates.get("status").unwrap(), "resolved");
    }

    #[test]
    fn test_extract_null_value() {
        let resp = r#"{"notes": null, "priority": "low"}"#;
        let updates = extract_column_updates(resp).unwrap();
        assert!(updates.get("notes").unwrap().is_null());
        assert_eq!(updates.get("priority").unwrap(), "low");
    }

    #[test]
    fn test_extract_numeric_value() {
        let resp = r#"{"score": 42, "label": "good"}"#;
        let updates = extract_column_updates(resp).unwrap();
        assert_eq!(updates.get("score").unwrap(), 42);
    }

    #[test]
    fn test_extract_malformed_json() {
        let resp = r#"{"priority": "high""#;
        assert!(extract_column_updates(resp).is_none());
    }

    #[test]
    fn test_extract_first_object_only() {
        let resp = r#"{"a": 1} {"b": 2}"#;
        let updates = extract_column_updates(resp).unwrap();
        assert!(updates.contains_key("a"));
        assert!(!updates.contains_key("b"));
    }

    #[test]
    fn test_extract_deeply_nested() {
        let resp = r#"{"__memory": {"patterns": [{"name": "login", "count": 5}]}}"#;
        let updates = extract_column_updates(resp).unwrap();
        let mem = updates.get("__memory").unwrap();
        assert!(mem.is_object());
    }

    // ── call_anthropic_simple (live API) ──────────────────────────────

    #[test]
    #[ignore] // run with: cargo test -- --ignored
    fn test_call_anthropic_live() {
        let api_key = std::env::var("ANTHROPIC_API_KEY")
            .or_else(|_| {
                std::fs::read_to_string(".env")
                    .ok()
                    .and_then(|s| {
                        s.lines()
                            .find(|l| l.starts_with("ANTHROPIC_API_KEY="))
                            .map(|l| l.trim_start_matches("ANTHROPIC_API_KEY=").to_string())
                    })
                    .ok_or(std::env::VarError::NotPresent)
            })
            .expect("ANTHROPIC_API_KEY not set");

        let result = call_anthropic_simple(
            &api_key,
            "claude-sonnet-4-5-20250929",
            "You classify ticket priority. Respond with ONLY a JSON object like {\"priority\": \"high\"}.",
            "Ticket: Login page returns 500 error for all users",
        );

        let response = result.expect("API call failed");
        println!("LLM response: {}", response);

        let updates = extract_column_updates(&response);
        assert!(updates.is_some(), "Expected JSON in response: {}", response);
        let updates = updates.unwrap();
        assert!(
            updates.contains_key("priority"),
            "Expected 'priority' key in: {:?}",
            updates
        );
    }

    #[test]
    #[ignore]
    fn test_call_anthropic_multi_column_update() {
        let api_key = std::env::var("ANTHROPIC_API_KEY")
            .or_else(|_| {
                std::fs::read_to_string(".env")
                    .ok()
                    .and_then(|s| {
                        s.lines()
                            .find(|l| l.starts_with("ANTHROPIC_API_KEY="))
                            .map(|l| l.trim_start_matches("ANTHROPIC_API_KEY=").to_string())
                    })
                    .ok_or(std::env::VarError::NotPresent)
            })
            .expect("ANTHROPIC_API_KEY not set");

        let result = call_anthropic_simple(
            &api_key,
            "claude-sonnet-4-5-20250929",
            "You triage tickets. Respond with ONLY a JSON object with \"priority\" (low/medium/high/critical) and \"summary\" (one sentence).",
            "Ticket title: Payment processing broken\nBody: Users report that credit card payments fail with a 502 error. Affecting ~30% of checkout attempts since 2pm.",
        );

        let response = result.expect("API call failed");
        println!("LLM response: {}", response);

        let updates = extract_column_updates(&response).expect("Expected JSON");
        assert!(updates.contains_key("priority"), "Missing 'priority'");
        assert!(updates.contains_key("summary"), "Missing 'summary'");
    }

    #[test]
    #[ignore]
    fn test_call_anthropic_with_memory_update() {
        let api_key = std::env::var("ANTHROPIC_API_KEY")
            .or_else(|_| {
                std::fs::read_to_string(".env")
                    .ok()
                    .and_then(|s| {
                        s.lines()
                            .find(|l| l.starts_with("ANTHROPIC_API_KEY="))
                            .map(|l| l.trim_start_matches("ANTHROPIC_API_KEY=").to_string())
                    })
                    .ok_or(std::env::VarError::NotPresent)
            })
            .expect("ANTHROPIC_API_KEY not set");

        let result = call_llm(
            "anthropic",
            &api_key,
            None,
            "claude-sonnet-4-5-20250929",
            "You triage tickets. Respond with a JSON object with column updates. Include \"__memory\" to remember patterns.\n\nYour memory: {\"patterns\": []}",
            &[Message {
                role: "user".to_string(),
                content: "Event: INSERT on table (oid=12345), row pk=1.\n\nCurrent row state:\n{\"id\": 1, \"title\": \"Third login failure report today\", \"body\": \"Can't log in\"}\n\nRespond with a JSON object of columns to update, e.g. {\"column\": \"value\"}.\nTo update agent memory, include {\"__memory\": {...}}.".to_string(),
            }],
            1024,
        );

        let response = result.expect("API call failed");
        println!("LLM response: {}", response);

        let updates = extract_column_updates(&response);
        assert!(updates.is_some(), "Expected JSON in response");
    }

    // ── claude-agent-sdk (live CLI) ─────────────────────────────────

    #[test]
    #[ignore]
    fn test_claude_agent_sdk_live() {
        use futures::StreamExt;
        use tokio::pin;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("failed to create runtime");

        let result = rt.block_on(async {
            let tmp = std::env::temp_dir().join("pgclaw_test_workspace");
            std::fs::create_dir_all(&tmp).ok();
            std::fs::write(
                tmp.join("context.json"),
                r#"{"id": 1, "title": "Test ticket", "body": "This is a test"}"#,
            )
            .unwrap();

            let options = claude_agent_sdk::ClaudeAgentOptions::builder()
                .system_prompt(
                    "You classify tickets. Respond with ONLY a JSON object like {\"priority\": \"low\"}. No other text.",
                )
                .cwd(&tmp)
                .permission_mode(claude_agent_sdk::PermissionMode::Default)
                .max_turns(1)
                .build();

            let stream = claude_agent_sdk::query(
                "Classify this ticket: title='Test ticket', body='This is a test'. Respond with JSON only.",
                Some(options),
            )
            .await
            .map_err(|e| format!("spawn error: {}", e))?;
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
                    Err(e) => return Err(format!("stream error: {}", e)),
                }
            }
            Ok::<String, String>(result_text)
        });

        let response = result.expect("Claude Code call failed");
        println!("Claude Code response: {}", response);
        assert!(!response.is_empty(), "Expected non-empty response");
    }
}
