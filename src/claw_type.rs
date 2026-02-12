use pgrx::prelude::*;
use serde::{Deserialize, Serialize};

/// Internal representation of a claw value.
///
/// A claw can be:
/// - Inline: just a prompt (optionally with an explicit model)
/// - AgentRef: a reference to a row in claw.agents
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ClawKind {
    Inline {
        model: Option<String>,
        prompt: String,
    },
    AgentRef {
        agent_id: String,
        model_override: Option<String>,
    },
}

/// The PostgreSQL `claw` data type.
///
/// Text representation:
///   "Set priority to low/medium/high."           → Inline, default model
///   "claude-sonnet:Set priority..."               → Inline, explicit model
///   "agent:ticket-triage"                         → AgentRef
///   "agent:ticket-triage:claude-opus"             → AgentRef + model override
#[derive(Debug, Clone, Serialize, Deserialize, PostgresType)]
#[inoutfuncs]
pub struct Claw {
    pub kind: ClawKind,
}

impl Claw {
    pub fn inline(prompt: String, model: Option<String>) -> Self {
        Self {
            kind: ClawKind::Inline { model, prompt },
        }
    }

    pub fn agent_ref(agent_id: String, model_override: Option<String>) -> Self {
        Self {
            kind: ClawKind::AgentRef {
                agent_id,
                model_override,
            },
        }
    }

    pub fn prompt(&self) -> Option<&str> {
        match &self.kind {
            ClawKind::Inline { prompt, .. } => Some(prompt.as_str()),
            ClawKind::AgentRef { .. } => None,
        }
    }

    pub fn model(&self) -> Option<&str> {
        match &self.kind {
            ClawKind::Inline { model, .. } => model.as_deref(),
            ClawKind::AgentRef { model_override, .. } => model_override.as_deref(),
        }
    }

    pub fn agent_id(&self) -> Option<&str> {
        match &self.kind {
            ClawKind::Inline { .. } => None,
            ClawKind::AgentRef { agent_id, .. } => Some(agent_id.as_str()),
        }
    }
}

impl InOutFuncs for Claw {
    /// Parse text representation into a Claw value.
    fn input(input: &core::ffi::CStr) -> Self
    where
        Self: Sized,
    {
        let s = input.to_str().expect("invalid UTF-8 in claw input");
        let s = s.trim();

        if let Some(rest) = s.strip_prefix("agent:") {
            // agent:id or agent:id:model
            let parts: Vec<&str> = rest.splitn(2, ':').collect();
            let agent_id = parts[0].to_string();
            let model_override = parts.get(1).map(|s| s.to_string());
            Claw::agent_ref(agent_id, model_override)
        } else if let Some(colon_pos) = s.find(':') {
            // Check if there's a space before the colon — if so, it's just a prompt
            let before_colon = &s[..colon_pos];
            if before_colon.contains(' ') {
                Claw::inline(s.to_string(), None)
            } else {
                let model = before_colon.to_string();
                let prompt = s[colon_pos + 1..].to_string();
                Claw::inline(prompt, Some(model))
            }
        } else {
            Claw::inline(s.to_string(), None)
        }
    }

    /// Convert Claw value to text representation.
    fn output(&self, buffer: &mut pgrx::StringInfo) {
        match &self.kind {
            ClawKind::Inline { model: None, prompt } => {
                buffer.push_str(prompt);
            }
            ClawKind::Inline {
                model: Some(model),
                prompt,
            } => {
                buffer.push_str(model);
                buffer.push_str(":");
                buffer.push_str(prompt);
            }
            ClawKind::AgentRef {
                agent_id,
                model_override: None,
            } => {
                buffer.push_str("agent:");
                buffer.push_str(agent_id);
            }
            ClawKind::AgentRef {
                agent_id,
                model_override: Some(model),
            } => {
                buffer.push_str("agent:");
                buffer.push_str(agent_id);
                buffer.push_str(":");
                buffer.push_str(model);
            }
        }
    }
}

// ── Constructor functions ──────────────────────────────────────────────

/// Create an inline claw from a prompt, optionally with model and/or agent reference.
///
/// Usage:
///   claw('Set priority to low/medium/high.')
///   claw('Set priority...', model => 'claude-sonnet')
///   claw(agent => 'ticket-triage')
///   claw(agent => 'ticket-triage', model => 'claude-opus')
#[pg_extern(immutable, name = "claw")]
fn claw_constructor(
    prompt: default!(Option<String>, "NULL"),
    model: default!(Option<String>, "NULL"),
    agent: default!(Option<String>, "NULL"),
) -> Claw {
    match (prompt, agent) {
        (_, Some(agent_id)) => Claw::agent_ref(agent_id, model),
        (Some(prompt), None) => Claw::inline(prompt, model),
        (None, None) => pgrx::error!("claw() requires either a prompt or agent parameter"),
    }
}

// ── Accessor functions ─────────────────────────────────────────────────

/// Extract the model from a claw value. Returns NULL for default model.
#[pg_extern(immutable)]
fn claw_model(c: Claw) -> Option<String> {
    c.model().map(|s| s.to_string())
}

/// Extract the prompt from a claw value. Returns NULL for agent references.
#[pg_extern(immutable)]
fn claw_prompt(c: Claw) -> Option<String> {
    c.prompt().map(|s| s.to_string())
}

/// Extract the agent_id from a claw value. Returns NULL for inline claws.
#[pg_extern(immutable)]
fn claw_agent_id(c: Claw) -> Option<String> {
    c.agent_id().map(|s| s.to_string())
}
