use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs::OpenOptions,
    io::Read,
    path::Path,
};

use serde_json::Value;

use crate::{
    diagnostic::{CliError, Result},
    launch::settings,
};

pub(crate) struct ClaudeArgs {
    pub(crate) forwarded: Vec<OsString>,
    pub(crate) model: Option<String>,
    pub(crate) fallback: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) overlay: Option<Value>,
    pub(crate) append: Option<AppendPrompt>,
    pub(crate) denied_tools: BTreeSet<String>,
    pub(crate) resume: bool,
    pub(crate) print: bool,
    managed_boundaries: BTreeSet<usize>,
}

impl ClaudeArgs {
    pub(crate) fn keep_value_boundaries(&mut self, resolved_model: &str) {
        // Moving managed flags to the front can let a preceding optional or variadic flag
        // consume the next positional argument. Repeat the resolved model flag at that boundary.
        for &position in self.managed_boundaries.iter().rev() {
            if self
                .forwarded
                .get(position)
                .is_some_and(|arg| arg.as_encoded_bytes().first() != Some(&b'-'))
                && self.forwarded[..position]
                    .iter()
                    .any(|arg| arg.as_encoded_bytes().first() == Some(&b'-'))
            {
                self.forwarded.insert(
                    position,
                    OsString::from(format!("--model={resolved_model}")),
                );
            }
        }
    }
}

pub(crate) enum AppendPrompt {
    Text(OsString),
    File(OsString),
}

impl AppendPrompt {
    pub(crate) fn into_argv(self) -> OsString {
        let (flag, value) = match self {
            Self::Text(value) => ("--append-system-prompt=", value),
            Self::File(value) => ("--append-system-prompt-file=", value),
        };
        let mut arg = OsString::from(flag);
        arg.push(value);
        arg
    }

    pub(crate) fn contents(&self, cwd: &Path) -> Result<String> {
        let invalid = || {
            CliError::invalid(
                "invalid_append_prompt",
                "Supply the additional system prompt as UTF-8 text or a regular file",
            )
        };
        let bytes = match self {
            Self::Text(value) => {
                let value = value.to_str().ok_or_else(invalid)?;
                if value.len() > 1024 * 1024 {
                    return Err(invalid());
                }
                return Ok(value.to_owned());
            }
            Self::File(path) => read_regular(&cwd.join(path), invalid)?,
        };
        String::from_utf8(bytes).map_err(|_| invalid())
    }
}

pub(crate) fn information_only(args: &[OsString]) -> bool {
    args.len() == 1 && matches!(args[0].to_str(), Some("--version" | "-V" | "--help" | "-h"))
}

pub(crate) fn inspect(
    args: Vec<OsString>,
    cwd: &Path,
    delegation_policy: bool,
) -> Result<ClaudeArgs> {
    let mut result = ClaudeArgs {
        forwarded: Vec::with_capacity(args.len()),
        model: None,
        fallback: None,
        effort: None,
        overlay: None,
        append: None,
        denied_tools: BTreeSet::new(),
        resume: false,
        print: false,
        managed_boundaries: BTreeSet::new(),
    };
    let mut remaining = args.into_iter().peekable();
    while let Some(arg) = remaining.next() {
        if arg == "--" {
            // If the native CLI might consume the separator as an option value,
            // stop parsing and require an explicit value.
            if result.forwarded.last().is_some_and(may_consume_delimiter) {
                return Err(CliError::invalid(
                    "ambiguous_claude_delimiter",
                    "An option immediately before Claude’s -- has an ambiguous value. Use --flag=value",
                ));
            }
            result.forwarded.push(arg);
            result.forwarded.extend(remaining);
            break;
        }
        let Some(raw) = arg.to_str() else {
            // Keep non-UTF-8 positional arguments without interpreting them as flags.
            if arg.as_encoded_bytes().first() == Some(&b'-') {
                return Err(unsupported_args());
            }
            result.forwarded.push(arg);
            continue;
        };
        let (flag, inline) = raw
            .split_once('=')
            .map_or((raw, None), |(key, value)| (key, Some(value)));
        let (short_print, short_resume) = short_launch_modes(flag);
        result.resume |= matches!(
            flag,
            "--resume" | "--continue" | "--fork-session" | "--session-id"
        ) || short_resume;
        result.print |= flag == "--print" || short_print;
        match flag {
            "--settings" | "--model" | "--fallback-model" | "--effort" => {
                result.managed_boundaries.insert(result.forwarded.len());
                let value = inline
                    .map(OsString::from)
                    .or_else(|| remaining.next())
                    .ok_or_else(unsupported_args)?;
                if value.is_empty()
                    || (inline.is_none() && value.as_encoded_bytes().first() == Some(&b'-'))
                {
                    return Err(unsupported_args());
                }
                match flag {
                    "--settings" if result.overlay.is_none() => {
                        result.overlay = Some(read_overlay(&value, cwd)?)
                    }
                    "--model" if result.model.is_none() => result.model = Some(to_text(value)?),
                    "--fallback-model" if result.fallback.is_none() => {
                        result.fallback = Some(to_text(value)?)
                    }
                    "--effort" if result.effort.is_none() => result.effort = Some(to_text(value)?),
                    _ => return Err(unsupported_args()),
                }
            }
            "--append-system-prompt" | "--append-system-prompt-file" => {
                result.managed_boundaries.insert(result.forwarded.len());
                let value = inline
                    .map(OsString::from)
                    .or_else(|| remaining.next())
                    .ok_or_else(unsupported_args)?;
                if result.append.is_some()
                    || value.is_empty()
                    || (inline.is_none() && value.as_encoded_bytes().first() == Some(&b'-'))
                {
                    return Err(CliError::invalid(
                        "append_prompt_conflict",
                        "Specify only one additional system prompt",
                    ));
                }
                result.append = Some(if flag == "--append-system-prompt" {
                    AppendPrompt::Text(value)
                } else {
                    AppendPrompt::File(value)
                });
            }
            "--disallowedTools" | "--disallowed-tools" => {
                result.managed_boundaries.insert(result.forwarded.len());
                let before = result.denied_tools.len();
                if let Some(value) = inline {
                    insert_denials(value, &mut result.denied_tools)?;
                } else {
                    let first = remaining
                        .peek()
                        .filter(|arg| arg.as_encoded_bytes().first() != Some(&b'-'))
                        .ok_or_else(unsupported_args)?;
                    insert_denials(
                        first.to_str().ok_or_else(unsupported_args)?,
                        &mut result.denied_tools,
                    )?;
                    remaining.next();
                    while let Some(next) =
                        remaining.next_if(|arg| arg.as_encoded_bytes().first() != Some(&b'-'))
                    {
                        insert_denials(
                            next.to_str().ok_or_else(unsupported_args)?,
                            &mut result.denied_tools,
                        )?;
                    }
                }
                if before == 0 && result.denied_tools.is_empty() {
                    return Err(unsupported_args());
                }
            }
            "--setting-sources" => {
                return Err(CliError::invalid(
                    "managed_claude_argument",
                    "--setting-sources is managed by ccport and cannot be set explicitly",
                ));
            }
            "--safe-mode" | "--bare" if delegation_policy => {
                return Err(CliError::invalid(
                    "managed_claude_argument",
                    "Options that disable the delegation policy are not allowed",
                )
                .with_safe_detail(flag));
            }
            "--permission-mode"
            | "--output-format"
            | "--input-format"
            | "--session-id"
            | "--system-prompt"
            | "--system-prompt-file"
            | "--agents"
            | "--agent"
            | "--max-budget-usd"
            | "--json-schema" => {
                let value = inline
                    .map(OsString::from)
                    .or_else(|| remaining.next())
                    .ok_or_else(unsupported_args)?;
                if value.is_empty()
                    || (inline.is_none() && value.as_encoded_bytes().first() == Some(&b'-'))
                {
                    return Err(unsupported_args());
                }
                let separate = inline.is_none();
                result.forwarded.push(arg);
                if separate {
                    result.forwarded.push(value);
                }
            }
            // Let Claude Code parse the syntax and values of unmanaged options.
            _ => result.forwarded.push(arg),
        }
    }
    Ok(result)
}

fn short_launch_modes(flag: &str) -> (bool, bool) {
    let Some(cluster) = flag
        .strip_prefix('-')
        .filter(|value| !value.starts_with('-'))
    else {
        return (false, false);
    };
    let (mut print, mut resume) = (false, false);
    for ch in cluster.bytes() {
        match ch {
            b'p' => print = true,
            b'c' => resume = true,
            b'r' => {
                resume = true;
                break;
            }
            _ => break, // Do not guess the meaning of unknown short flags or attached values.
        }
    }
    (print, resume)
}

fn may_consume_delimiter(arg: &OsString) -> bool {
    let Some(flag) = arg.to_str() else {
        return false;
    };
    if !flag.starts_with('-') || flag == "-" || flag.contains('=') {
        return false;
    }
    !matches!(
        flag,
        "-p" | "--print"
            | "-c"
            | "--continue"
            | "-r"
            | "--resume"
            | "-w"
            | "--worktree"
            | "-d"
            | "--debug"
            | "--verbose"
            | "--fork-session"
            | "--no-session-persistence"
            | "--include-partial-messages"
            | "--strict-mcp-config"
            | "--dangerously-skip-permissions"
            | "--allow-dangerously-skip-permissions"
            | "--disable-sandbox"
            | "--safe-mode"
            | "--bare"
            | "--ide"
            | "--chrome"
            | "--no-chrome"
            | "--help"
            | "--version"
            | "-h"
            | "-V"
    ) && !flag
        .strip_prefix('-')
        .is_some_and(|cluster| cluster.bytes().all(|ch| matches!(ch, b'p' | b'c')))
}

pub(crate) fn tool_deny_arg(tools: &BTreeSet<String>) -> Option<OsString> {
    if tools.is_empty() {
        return None;
    }
    Some(
        format!(
            "--disallowedTools={}",
            tools
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(",")
        )
        .into(),
    )
}

fn insert_denials(value: &str, into: &mut BTreeSet<String>) -> Result<()> {
    let mut depth = 0_u32;
    let mut start = 0;
    let mut found = false;
    for (index, ch) in value.char_indices() {
        if ch.is_control() && ch != '\t' {
            return Err(unsupported_args());
        }
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.checked_sub(1).ok_or_else(unsupported_args)?,
            ',' | ' ' | '\t' if depth == 0 => {
                if start < index {
                    into.insert(value[start..index].to_owned());
                    found = true;
                }
                start = index + 1;
            }
            _ => (),
        }
    }
    if depth != 0 {
        return Err(unsupported_args());
    }
    if start < value.len() {
        into.insert(value[start..].to_owned());
        found = true;
    }
    if !found {
        return Err(unsupported_args());
    }
    Ok(())
}

fn unsupported_args() -> CliError {
    CliError::invalid(
        "invalid_claude_arguments",
        "Unsupported or ambiguous Claude arguments. Put positional arguments starting with - after Claude’s -- separator",
    )
}

fn to_text(value: OsString) -> Result<String> {
    value.into_string().map_err(|_| unsupported_args())
}

fn read_overlay(value: &OsStr, cwd: &Path) -> Result<Value> {
    const MAX: u64 = 1024 * 1024;
    let invalid = || {
        CliError::invalid(
            "invalid_claude_settings",
            "--settings requires a valid JSON object or JSON file",
        )
    };
    let value: Value =
        if let Some(json) = value.to_str().filter(|s| s.trim_start().starts_with('{')) {
            if json.len() as u64 > MAX {
                return Err(invalid());
            }
            serde_json::from_str(json).map_err(|_| invalid())?
        } else {
            let bytes = read_regular(&cwd.join(value), invalid)?;
            serde_json::from_slice(&bytes).map_err(|_| invalid())?
        };
    settings::validate_overlay(&value).map_err(|_| {
        CliError::invalid(
            "reserved_claude_setting",
            "--settings contains connection, authentication, or model options managed by ccport",
        )
    })?;
    Ok(value)
}

fn read_regular(path: &Path, invalid: impl Fn() -> CliError) -> Result<Vec<u8>> {
    const MAX: u64 = 1024 * 1024;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|_| invalid())?;
    if !file.metadata().map_err(|_| invalid())?.is_file() {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid())?;
    if bytes.len() as u64 > MAX {
        return Err(invalid());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn extracts_managed_options_only_before_inner_boundary() {
        let plan = inspect(
            args(&[
                "--model=gpt-example",
                "-p",
                "hello world",
                "--",
                "--settings",
                "--direct",
            ]),
            Path::new("/"),
            false,
        )
        .unwrap();
        assert_eq!(plan.model.as_deref(), Some("gpt-example"));
        assert_eq!(
            plan.forwarded,
            args(&["-p", "hello world", "--", "--settings", "--direct"])
        );
    }

    #[test]
    fn forwards_permissions_normal_and_future_options_without_injecting_them() {
        let passthrough = args(&[
            "--dangerously-skip-permissions",
            "--allow-dangerously-skip-permissions",
            "--disable-sandbox",
            "--permission-mode",
            "bypassPermissions",
            "--add-dir",
            "/some/path",
            "--worktree",
            "-w",
            "--name",
            "my-session",
            "--ide",
            "--chrome",
            "--debug",
            "api",
            "--max-turns=3",
            "--plugin-dir",
            "/plugins",
            "--mcp-config",
            "fixture.json",
            "--allowedTools",
            "Read",
            "--allowed-tools=Glob",
            "--future-mode",
            "future-value",
            "--future-config=--settings",
            "--",
            "--bare",
            "--setting-sources",
            "literal",
        ]);
        let mut input = args(&["--model", "gpt-6.2-sol"]);
        input.extend_from_slice(&passthrough);
        let parsed = inspect(input, Path::new("/"), true).unwrap();
        assert_eq!(parsed.model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(parsed.forwarded, passthrough);
        let no_flags = inspect(vec![], Path::new("/"), false).unwrap();
        assert!(no_flags.forwarded.is_empty());
        let short = inspect(args(&["-pcrsession"]), Path::new("/"), false).unwrap();
        assert!(short.print && short.resume);
    }

    #[test]
    fn refuses_only_the_policy_flags_when_the_delegation_hook_is_enabled() {
        for flag in ["--safe-mode", "--bare"] {
            assert_eq!(
                inspect(args(&[flag]), Path::new("/"), false)
                    .unwrap()
                    .forwarded,
                args(&[flag])
            );
            for arg in [flag.to_owned(), format!("{flag}=dummy-private-value")] {
                let failure = inspect(vec![arg.into()], Path::new("/"), true)
                    .err()
                    .unwrap()
                    .to_string();
                assert!(failure.contains(flag));
                assert!(!failure.contains("dummy-private-value"));
            }
        }
        let failed = inspect(
            args(&["--setting-sources", "dummy-private-value"]),
            Path::new("/"),
            false,
        )
        .err()
        .unwrap()
        .to_string();
        assert!(failed.contains("--setting-sources"));
        assert!(!failed.contains("dummy-private-value"));
    }

    #[test]
    fn managed_settings_and_ambiguous_arguments_fail_closed() {
        for input in [
            &["--future-value", "--", "--setting-sources=local"][..],
            &[
                "--mcp-config",
                "--model",
                "gpt-6.2-sol",
                "--",
                "--setting-sources=local",
            ],
            &["--model", "--continue"],
            &["--model", "gpt-6.2-sol", "--model=openai:gpt-6.2-sol"],
            &[
                "--append-system-prompt",
                "one",
                "--append-system-prompt-file=two",
            ],
            &[
                "--settings",
                r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"fixture-secret"}}"#,
            ],
            &["--setting-sources=user,local"],
        ] {
            assert!(
                inspect(args(input), Path::new("/"), false).is_err(),
                "{input:?}"
            );
        }
    }
}
