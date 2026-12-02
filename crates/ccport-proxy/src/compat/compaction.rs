use crate::{anthropic::schema::MessagesRequest, providers::translate_shared::flatten_system_text};

const COMPACT_SYSTEM_MARKERS: &[&str] = &[
    "You are a helpful AI assistant tasked with summarizing conversations",
    "You are an AI assistant tasked with summarizing the conversation",
];
const COMPACT_MESSAGE_PREFIX: &str = "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.";
const COMPACT_MESSAGE_TASK: &str =
    "Your task is to create a detailed summary of the conversation so far";

/// Detects the current Claude Code compaction boundary, not historical mentions.
pub(crate) fn is_compact_request(instructions: Option<&str>) -> bool {
    instructions.is_some_and(|text| {
        COMPACT_SYSTEM_MARKERS
            .iter()
            .any(|marker| active_instruction_text(text).contains(marker))
    })
}

pub(crate) fn is_compact_messages_request(request: &MessagesRequest) -> bool {
    if is_compact_request(flatten_system_text(request.extra.get("system")).as_deref()) {
        return true;
    }

    request
        .messages
        .iter()
        .rev()
        .find(|message| message.role != "system")
        .is_some_and(|message| message.role == "user" && content_is_compaction(&message.content))
}

fn content_is_compaction(content: &serde_json::Value) -> bool {
    match content {
        serde_json::Value::String(text) => is_compaction_instruction(text),
        serde_json::Value::Array(blocks) => blocks.iter().any(|block| {
            block.get("type").and_then(serde_json::Value::as_str) == Some("text")
                && block
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(is_compaction_instruction)
        }),
        _ => false,
    }
}

fn is_compaction_instruction(text: &str) -> bool {
    let active = active_instruction_text(text);
    let trimmed = active.trim_start();
    if is_current_compact_command(trimmed) {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    let has_prefix = lower
        .lines()
        .take(3)
        .any(|line| line.trim() == COMPACT_MESSAGE_PREFIX.to_ascii_lowercase());
    let has_summary_task = lower.contains(&COMPACT_MESSAGE_TASK.to_ascii_lowercase())
        || lower.lines().take(8).any(|line| {
            line.contains("create") && line.contains("detailed") && line.contains("summary")
        });
    has_prefix && has_summary_task
}

fn is_current_compact_command(text: &str) -> bool {
    let normalized = text
        .replace("<command-name>", "")
        .replace("</command-name>", "\n")
        .replace("<command-message>", "")
        .replace("</command-message>", "\n")
        .replace("<command-args>", "")
        .replace("</command-args>", "\n");
    let command = normalized.trim_start();
    command == "/compact"
        || command
            .strip_prefix("/compact")
            .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
}

pub(crate) fn is_compact_message_text(text: &str) -> bool {
    is_compaction_instruction(text)
}

fn active_instruction_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut in_code_fence = false;
    let mut in_quote = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_code_fence = !in_code_fence;
            continue;
        }
        if trimmed.starts_with("</quote>")
            || trimmed.starts_with("</quoted>")
            || trimmed.starts_with("</historical>")
        {
            in_quote = false;
            continue;
        }
        if in_code_fence || trimmed.starts_with('>') {
            continue;
        }
        if trimmed.starts_with("<quote>")
            || trimmed.starts_with("<quoted>")
            || trimmed.starts_with("<historical>")
        {
            in_quote = true;
            continue;
        }
        if in_quote {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if [
            "earlier the user said:",
            "previously the user said:",
            "history:",
        ]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
        {
            continue;
        }
        // XML tags in the live v0.1.50 prompt are structural wrappers around
        // instruction text; remove tags without joining adjacent words.
        let mut in_tag = false;
        for ch in line.chars() {
            match ch {
                '<' => {
                    in_tag = true;
                    output.push(' ');
                }
                '>' => in_tag = false,
                _ if !in_tag => output.push(ch),
                _ => {}
            }
        }
        output.push('\n');
    }
    output
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBudget {
    pub context_window: u64,
    pub max_output_tokens: u64,
    pub reserve_tokens: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextOverflow {
    pub estimated_input_tokens: u64,
    pub context_window: u64,
    pub max_output_tokens: u64,
    pub reserve_tokens: u64,
    pub available_input_tokens: u64,
}

impl ContextOverflow {
    /// Fixed recovery sentinel for retries after compaction.
    pub const RECOVERY_SENTINEL: &'static str = "ccport:context-overflow:compact-and-retry";
}

/// Checks the adapted request's estimated input against the target model's context window.
pub fn preflight_adapted_request(
    estimated_input_tokens: u64,
    budget: ContextBudget,
) -> Result<(), ContextOverflow> {
    let reserved = budget
        .max_output_tokens
        .saturating_add(budget.reserve_tokens);
    let available_input_tokens = budget.context_window.saturating_sub(reserved);
    if estimated_input_tokens > available_input_tokens {
        return Err(ContextOverflow {
            estimated_input_tokens,
            context_window: budget.context_window,
            max_output_tokens: budget.max_output_tokens,
            reserve_tokens: budget.reserve_tokens,
            available_input_tokens,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(content: serde_json::Value, system: &str) -> MessagesRequest {
        serde_json::from_value(json!({
            "model": "gpt-6",
            "messages": [{"role":"user", "content": content}],
            "system": system
        }))
        .unwrap()
    }

    #[test]
    fn detects_current_plain_and_xml_compaction_instructions() {
        let current = request(
            json!(format!("{COMPACT_MESSAGE_PREFIX}\n{COMPACT_MESSAGE_TASK}")),
            "You are Claude Code.",
        );
        assert!(is_compact_messages_request(&current));

        let xml = request(
            json!([{"type":"text", "text": format!("<compact>\n{COMPACT_MESSAGE_PREFIX}\n<task>{COMPACT_MESSAGE_TASK}</task>\n</compact>")}]),
            "You are Claude Code.",
        );
        assert!(is_compact_messages_request(&xml));
        let command = request(
            json!(
                "<command-name>/compact</command-name><command-args>preserve state</command-args>"
            ),
            "You are Claude Code.",
        );
        assert!(is_compact_messages_request(&command));
    }

    #[test]
    fn ignores_quoted_code_and_historical_compaction_text() {
        for content in [
            format!("> {COMPACT_MESSAGE_PREFIX}\n> {COMPACT_MESSAGE_TASK}"),
            format!("```text\n{COMPACT_MESSAGE_PREFIX}\n{COMPACT_MESSAGE_TASK}\n```"),
            format!("<quoted>\n{COMPACT_MESSAGE_PREFIX}\n{COMPACT_MESSAGE_TASK}\n</quoted>"),
            format!("Earlier the user said: {COMPACT_MESSAGE_PREFIX}\n{COMPACT_MESSAGE_TASK}"),
            "Investigate this log: <command-name>/compact</command-name> should not disable tools."
                .to_string(),
        ] {
            let req = request(json!(content), "You are Claude Code.");
            assert!(!is_compact_messages_request(&req), "{content}");
        }
        let historical_system = request(
            json!("continue"),
            &format!("> {}", COMPACT_SYSTEM_MARKERS[0]),
        );
        assert!(!is_compact_messages_request(&historical_system));
    }

    #[test]
    fn only_final_active_user_turn_is_considered() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model":"gpt-6",
            "messages":[
                {"role":"user", "content":format!("{COMPACT_MESSAGE_PREFIX}\n{COMPACT_MESSAGE_TASK}")},
                {"role":"assistant", "content":"summary"},
                {"role":"user", "content":"continue"}
            ],
            "system":"You are Claude Code."
        })).unwrap();
        assert!(!is_compact_messages_request(&req));
    }

    #[test]
    fn context_preflight_accounts_for_output_and_reserve() {
        let budget = ContextBudget {
            context_window: 100,
            max_output_tokens: 20,
            reserve_tokens: 5,
        };
        assert!(preflight_adapted_request(75, budget).is_ok());
        let overflow = preflight_adapted_request(76, budget).unwrap_err();
        assert_eq!(overflow.available_input_tokens, 75);
        assert_eq!(overflow.max_output_tokens, 20);
        assert_eq!(overflow.reserve_tokens, 5);
        assert_eq!(
            ContextOverflow::RECOVERY_SENTINEL,
            "ccport:context-overflow:compact-and-retry"
        );
    }
}
