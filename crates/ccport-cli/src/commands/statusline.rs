use std::{
    ffi::OsString,
    io::{self, Read, Write},
    path::Path,
    process::{Command, Stdio},
};

use serde_json::Value;

use crate::{
    diagnostic::{CliError, Result},
    launch::env,
    platform::{self, Environment},
};

const MAX: u64 = 256 * 1024;
const ACTIVE: &str = "CCPORT_STATUSLINE_RENDERING";

pub(crate) fn run(
    env: &Environment,
    cwd: &Path,
    mut input: impl Read,
    mut output: impl Write,
) -> Result<u8> {
    if env.get(ACTIVE).is_some() {
        return Ok(0);
    }
    let mut prefix = Vec::new();
    (&mut input)
        .take(MAX + 1)
        .read_to_end(&mut prefix)
        .map_err(|_| io_failure())?;
    let limits = |name| {
        env.get(name)
            .and_then(|v| v.to_str())
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|v| *v > 0)
    };
    let corrected = if prefix.len() as u64 <= MAX {
        let context = limits("CCPORT_STATUSLINE_CONTEXT");
        let compact = limits("CCPORT_STATUSLINE_COMPACT");
        context
            .zip(compact)
            .and_then(|(context, compact)| correct(&prefix, context, compact))
    } else {
        None
    };
    let renderer = env
        .get("CCPORT_STATUSLINE_RENDERER")
        .and_then(|name| platform::find_executable(name, env, cwd))
        .filter(|path| {
            !std::env::current_exe().is_ok_and(|current| platform::same_file(&current, path))
        });
    if let Some(path) = renderer {
        let mut child_env = env::inherited(env);
        child_env.insert(OsString::from(ACTIVE), OsString::from("1"));
        let mut child = Command::new(path)
            .env_clear()
            .envs(child_env)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|_| io_failure())?;
        let mut stdin = child.stdin.take().ok_or_else(io_failure)?;
        let sent = match corrected {
            Some((value, _)) => serde_json::to_writer(&mut stdin, &value).map_err(io::Error::from),
            None => io::copy(&mut prefix.as_slice().chain(input), &mut stdin).map(|_| ()),
        };
        drop(stdin);
        let status = child.wait().map_err(|_| io_failure())?;
        if sent.is_err_and(|error| error.kind() != io::ErrorKind::BrokenPipe) {
            return Err(io_failure());
        }
        return Ok(status
            .code()
            .and_then(|n| u8::try_from(n).ok())
            .unwrap_or(1));
    }
    if let Some((_, usage)) = corrected {
        writeln!(
            output,
            "Context {:.0}% (compaction target {} / model limit {})",
            usage.percent, usage.compact, usage.context
        )
        .map_err(|_| io_failure())?;
    } else {
        io::copy(&mut prefix.as_slice().chain(input), &mut output).map_err(|_| io_failure())?;
    }
    Ok(0)
}

struct Usage {
    percent: f64,
    compact: u32,
    context: u32,
}

fn correct(bytes: &[u8], context: u32, compact: u32) -> Option<(Value, Usage)> {
    if compact == 0 || compact > context {
        return None;
    }
    let mut json: Value = serde_json::from_slice(bytes).ok()?;
    let window = json.get_mut("context_window")?.as_object_mut()?;
    let current = window.get("current_usage")?.as_object()?;
    let mut any_tokens = false;
    let mut tokens = 0_u64;
    for key in [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ] {
        if let Some(value) = current.get(key).filter(|value| !value.is_null()) {
            tokens = tokens.saturating_add(value.as_u64()?);
            any_tokens = true;
        }
    }
    if !any_tokens {
        return None;
    }
    let percent = (100.0 * tokens as f64 / f64::from(compact)).clamp(0.0, 100.0);
    window.insert("context_window_size".into(), Value::from(context));
    window.insert("auto_compact_window".into(), Value::from(compact));
    window.insert("used_percentage".into(), Value::from(percent));
    if window.contains_key("remaining_percentage") {
        window.insert("remaining_percentage".into(), Value::from(100.0 - percent));
    }
    Some((
        json,
        Usage {
            percent,
            compact,
            context,
        },
    ))
}

fn io_failure() -> CliError {
    CliError::failure("statusline_io", "Could not render the status line")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn percentages_use_compaction_budget_without_overwriting_model_limit() {
        let data = br#"{"keep":1,"context_window":{"current_usage":{"input_tokens":50,"cache_read_input_tokens":10},"remaining_percentage":1}}"#;
        let (json, _) = correct(data, 200, 100).unwrap();
        assert_eq!(json["keep"], 1);
        assert_eq!(json["context_window"]["context_window_size"], 200);
        assert_eq!(json["context_window"]["auto_compact_window"], 100);
        assert_eq!(json["context_window"]["used_percentage"], 60.0);
        assert_eq!(json["context_window"]["remaining_percentage"], 40.0);
        assert_eq!(correct(data, 80, 50).unwrap().1.percent, 100.0);
    }

    #[test]
    fn invalid_unknown_or_oversized_pass_through_and_recursion_stops() {
        let huge = vec![b'x'; MAX as usize + 6];
        for bytes in [b"unknown".as_slice(), b"{\"context_window\":{}}", &huge] {
            let mut out = Vec::new();
            assert_eq!(
                run(&Environment::default(), Path::new("/"), bytes, &mut out).unwrap(),
                0
            );
            assert_eq!(bytes, out);
        }
        let mut out = Vec::new();
        let env = Environment::fixture(&[(ACTIVE, OsStr::new("1"))]);
        assert_eq!(
            run(&env, Path::new("/"), "ignored".as_bytes(), &mut out).unwrap(),
            0
        );
        assert!(out.is_empty());
    }
}
