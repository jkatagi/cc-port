use std::io::Read;

use serde_json::{Value, json};

use crate::diagnostic::{CliError, Output, Response, Result};

const MAX_INPUT: u64 = 256 * 1024;
const ENABLED: &str = "CCPORT_DELEGATION_POLICY";
const ALLOWED_AGENTS: &str = "CCPORT_DELEGATION_AGENTS";
const MAX_DEPTH: &str = "CCPORT_DELEGATION_MAX_DEPTH";
const PRE_TOOL_USE: &str = "PreToolUse";
const CONFIG_CHANGE: &str = "ConfigChange";

#[derive(Clone, Debug, Eq, PartialEq)]
struct Policy {
    enabled: bool,
    allowed_agents: Vec<String>,
    max_depth: usize,
}

impl Policy {
    fn from_environment() -> std::result::Result<Self, ()> {
        let enabled = match std::env::var(ENABLED) {
            Ok(value) if value == "1" => true,
            Ok(value) if value == "0" => false,
            Err(std::env::VarError::NotPresent) => false,
            _ => return Err(()),
        };
        if !enabled {
            return Ok(Self {
                enabled: false,
                allowed_agents: Vec::new(),
                max_depth: 1,
            });
        }

        let allowed_agents = match std::env::var(ALLOWED_AGENTS) {
            Ok(value) => parse_agent_list(&value)?,
            Err(std::env::VarError::NotPresent) => Vec::new(),
            Err(_) => return Err(()),
        };
        let max_depth = match std::env::var(MAX_DEPTH) {
            Ok(value) => parse_depth(&value)?,
            Err(std::env::VarError::NotPresent) => 1,
            Err(_) => return Err(()),
        };
        Ok(Self {
            enabled: true,
            allowed_agents,
            max_depth,
        })
    }
}

fn parse_agent_list(value: &str) -> std::result::Result<Vec<String>, ()> {
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for name in value.split(',') {
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            || names.iter().any(|existing| existing == name)
        {
            return Err(());
        }
        names.push(name.to_owned());
    }
    Ok(names)
}

fn parse_depth(value: &str) -> std::result::Result<usize, ()> {
    let depth = value.parse::<usize>().map_err(|_| ())?;
    if !(1..=8).contains(&depth) {
        return Err(());
    }
    Ok(depth)
}

pub(crate) fn install(
    overlay: &mut Value,
    environment: &crate::platform::Environment,
) -> Result<()> {
    if ["disableAllHooks", "allowManagedHooksOnly"]
        .iter()
        .any(|key| {
            overlay
                .get(*key)
                .is_some_and(|value| value.as_bool() != Some(false))
        })
    {
        return Err(CliError::invalid(
            "hook_policy_conflict",
            "The hook settings conflict with the delegation policy",
        ));
    }
    let agents = environment.text(ALLOWED_AGENTS)?.unwrap_or("");
    let depth = environment.text(MAX_DEPTH)?.unwrap_or("1");
    if agents.len() > 4096 || parse_agent_list(agents).is_err() || parse_depth(depth).is_err() {
        return Err(invalid_policy());
    }
    let executable = std::env::current_exe().map_err(|_| invalid_policy())?;
    let path = executable
        .to_str()
        .filter(|path| !path.chars().any(char::is_control))
        .ok_or_else(invalid_policy)?;
    // Use only validated inputs and quote the executable as a single shell argument.
    let shell_path = format!("'{}'", path.replace('\'', "'\\''"));
    let command = format!(
        "{ENABLED}=1 {ALLOWED_AGENTS}='{agents}' {MAX_DEPTH}='{depth}' {shell_path} __hook delegation"
    );
    let hooks = overlay
        .as_object_mut()
        .ok_or_else(invalid_policy)?
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(invalid_policy)?;
    for (event, matcher) in [(PRE_TOOL_USE, Some("Agent|Task")), (CONFIG_CHANGE, None)] {
        let rules = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(invalid_policy)?;
        let mut rule = json!({"hooks":[{"type":"command","command":command,"timeout":10}]});
        if let Some(matcher) = matcher {
            rule["matcher"] = json!(matcher);
        }
        rules.push(rule);
    }
    Ok(())
}

pub(crate) fn run(input: impl Read) -> Result<Response> {
    let mut bytes = Vec::new();
    input
        .take(MAX_INPUT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| input_error())?;
    if bytes.len() as u64 > MAX_INPUT {
        return Err(CliError::invalid(
            "hook_input_too_large",
            "The hook input exceeds the size limit",
        ));
    }
    let event: Value = serde_json::from_slice(&bytes).map_err(|_| input_error())?;
    if !event.is_object() {
        return Err(input_error());
    }
    let policy = Policy::from_environment().map_err(|_| invalid_policy())?;
    evaluate(&event, &policy)
}

fn evaluate(event: &Value, policy: &Policy) -> Result<Response> {
    let hook_event = event
        .get("hook_event_name")
        .and_then(Value::as_str)
        .ok_or_else(input_error)?;
    if !matches!(hook_event, PRE_TOOL_USE | CONFIG_CHANGE) {
        return Err(input_error());
    }
    if !policy.enabled {
        return Ok(allow());
    }

    match hook_event {
        PRE_TOOL_USE => evaluate_pre_tool(event, policy),
        // Until ConfigChange provides a stable way to inspect changes to hooks,
        // block all changes while the policy is enabled so they cannot disable it.
        CONFIG_CHANGE => Ok(config_change_denied()),
        _ => Err(input_error()),
    }
}

fn evaluate_pre_tool(event: &Value, policy: &Policy) -> Result<Response> {
    let tool_name = event
        .get("tool_name")
        .and_then(Value::as_str)
        .ok_or_else(input_error)?;
    if !matches!(tool_name, "Agent" | "Task") {
        return Ok(allow());
    }

    let tool_input = event
        .get("tool_input")
        .and_then(Value::as_object)
        .ok_or_else(input_error)?;
    let agent_name = tool_input
        .get("subagent_type")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(input_error)?;

    // Agent/Task PreToolUse does not provide a stable nesting depth.
    // Treat calls from the root (with no agent_id) as depth 1,
    // and reject calls whose depth cannot be proven.
    let is_nested = match event.get("agent_id") {
        None | Some(Value::Null) => false,
        Some(Value::String(id)) if !id.is_empty() => true,
        _ => return Err(input_error()),
    };
    if is_nested && policy.max_depth > 1 {
        return Ok(policy_denied(
            "Delegation was denied because the call depth could not be verified",
        ));
    }
    if is_nested || policy.max_depth < 1 {
        return Ok(policy_denied("Nested delegation is not allowed"));
    }
    if policy.allowed_agents.is_empty()
        || !policy.allowed_agents.iter().any(|name| name == agent_name)
    {
        return Ok(policy_denied(
            "The delegation policy does not allow this agent",
        ));
    }
    Ok(allow())
}

fn allow() -> Response {
    hook_response(json!({"continue": true}), 0)
}

fn policy_denied(reason: &'static str) -> Response {
    hook_response(
        json!({
            "hookSpecificOutput": {
                "hookEventName": PRE_TOOL_USE,
                "permissionDecision": "deny",
                "permissionDecisionReason": reason
            }
        }),
        0,
    )
}

fn config_change_denied() -> Response {
    hook_response(
        json!({"decision": "block", "reason": "The ccport delegation policy blocked this settings change"}),
        0,
    )
}

fn hook_response(document: Value, exit: u8) -> Response {
    Response {
        output: Output::Json(document),
        exit,
    }
}

fn input_error() -> CliError {
    CliError::invalid(
        "invalid_hook_input",
        "Could not safely parse the hook input",
    )
}

fn invalid_policy() -> CliError {
    CliError::invalid(
        "invalid_hook_policy",
        "Invalid delegation policy configuration",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(names: &[&str], max_depth: usize) -> Policy {
        Policy {
            enabled: true,
            allowed_agents: names.iter().map(|name| (*name).to_owned()).collect(),
            max_depth,
        }
    }

    fn event(event: &str, tool: &str, name: &str) -> Value {
        json!({
            "hook_event_name": event,
            "tool_name": tool,
            "tool_input": {"subagent_type": name}
        })
    }

    fn output(response: Response) -> Value {
        assert_eq!(response.exit, 0);
        let mut bytes = Vec::new();
        response.output.write(&mut bytes).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn opt_out_is_inert_and_non_delegation_tools_continue() {
        assert_eq!(
            output(
                evaluate(
                    &event(PRE_TOOL_USE, "Agent", "worker"),
                    &Policy {
                        enabled: false,
                        allowed_agents: vec![],
                        max_depth: 1,
                    }
                )
                .unwrap()
            ),
            json!({"continue": true})
        );
        assert_eq!(
            output(evaluate(&event(PRE_TOOL_USE, "Bash", ""), &policy(&[], 1)).unwrap()),
            json!({"continue": true})
        );
    }

    #[test]
    fn allowlist_and_default_restrictions_are_enforced() {
        assert_eq!(
            output(
                evaluate(
                    &event(PRE_TOOL_USE, "Agent", "worker"),
                    &policy(&["worker"], 1)
                )
                .unwrap()
            ),
            json!({"continue": true})
        );
        let denied = output(
            evaluate(
                &event(PRE_TOOL_USE, "Task", "other"),
                &policy(&["worker"], 1),
            )
            .unwrap(),
        );
        assert_eq!(denied["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(denied["hookSpecificOutput"]["hookEventName"], PRE_TOOL_USE);
        assert_eq!(
            output(evaluate(&event(PRE_TOOL_USE, "Agent", "worker"), &policy(&[], 1)).unwrap())["hookSpecificOutput"]
                ["permissionDecision"],
            "deny"
        );
    }

    #[test]
    fn nested_delegation_is_denied_and_depth_is_fail_closed() {
        let mut nested = event(PRE_TOOL_USE, "Agent", "worker");
        nested["agent_id"] = json!("opaque-agent-id");
        let response = evaluate(&nested, &policy(&["worker"], 1)).unwrap();
        assert_eq!(
            output(response)["hookSpecificOutput"]["permissionDecision"],
            "deny"
        );
        let response = evaluate(&nested, &policy(&["worker"], 3)).unwrap();
        assert_eq!(
            output(response)["hookSpecificOutput"]["permissionDecision"],
            "deny"
        );
    }

    #[test]
    fn config_change_is_denied_only_when_policy_is_opted_in() {
        let change = json!({"hook_event_name": CONFIG_CHANGE, "source": "user_settings"});
        assert_eq!(
            output(evaluate(&change, &policy(&[], 1)).unwrap())["decision"],
            "block"
        );
        assert_eq!(
            output(
                evaluate(
                    &change,
                    &Policy {
                        enabled: false,
                        allowed_agents: vec![],
                        max_depth: 1
                    }
                )
                .unwrap()
            )["continue"],
            true
        );
    }

    #[test]
    fn malformed_events_and_policy_values_are_rejected_without_echoing_input() {
        for event in [
            json!({}),
            json!({"hook_event_name": "PreToolUse", "tool_name": "Agent", "tool_input": {}}),
            json!({"hook_event_name": "Unknown"}),
        ] {
            assert!(evaluate(&event, &policy(&["worker"], 1)).is_err());
        }
        assert!(parse_agent_list("worker,,other").is_err());
        assert!(parse_agent_list("worker,worker").is_err());
        assert!(parse_depth("0").is_err());
        assert!(parse_depth("9").is_err());
        assert_eq!(
            input_error().document()["error"]["code"],
            "invalid_hook_input"
        );
    }

    #[test]
    fn input_is_bounded_and_never_echoed() {
        let too_large = vec![b'x'; MAX_INPUT as usize + 1];
        let error = match run(too_large.as_slice()) {
            Ok(_) => panic!("oversized hook input must fail"),
            Err(error) => error,
        };
        assert_eq!(error.document()["error"]["code"], "hook_input_too_large");
        assert!(!error.document().to_string().contains(&"x".repeat(128)));
    }

    #[test]
    fn parsers_accept_only_explicit_constrained_configuration() {
        assert_eq!(
            parse_agent_list("worker.alpha,Worker-2").unwrap(),
            ["worker.alpha", "Worker-2"]
        );
        assert_eq!(parse_depth("3").unwrap(), 3);
        assert!(parse_agent_list("worker name").is_err());
        assert!(parse_agent_list(&"a".repeat(65)).is_err());
    }
}
