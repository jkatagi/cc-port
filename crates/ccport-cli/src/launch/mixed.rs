use std::{
    fs::{self, OpenOptions},
    io::{self, BufRead, IsTerminal, Read, Write},
    path::Path,
};

use ccport_proxy::{IngressKey, ProfileRoutingPolicy, ReasoningPortability};
use serde_json::{Value, json};

use crate::diagnostic::{CliError, Result};

pub(crate) fn confirm_for_launch(
    state: &Path,
    policy: &ProfileRoutingPolicy,
    print: bool,
) -> Result<()> {
    if !print && io::stdin().is_terminal() && io::stderr().is_terminal() {
        confirm(state, policy, io::stdin().lock(), io::stderr().lock())?;
    }
    Ok(())
}

pub(crate) fn require_saved_consent(state: &Path, policy: &ProfileRoutingPolicy) -> Result<()> {
    let dir = consent_dir(state)?;
    let path = dir.join(format!("{}.json", policy.name));
    if confirmed(&dir, &path, &consent_marker(policy))? {
        return Ok(());
    }
    Err(CliError::invalid(
        "mixed_consent_required",
        "Mixed delegation requires prior confirmation in an interactive ccport launch",
    ))
}

fn consent_dir(state: &Path) -> Result<std::path::PathBuf> {
    match fs::symlink_metadata(state) {
        Ok(metadata) if metadata.is_dir() && private(&metadata) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        _ => return Err(failed()),
    }
    Ok(state.join("mixed-consent"))
}

fn consent_marker(policy: &ProfileRoutingPolicy) -> Value {
    let provider_names: Vec<_> = policy
        .allowed
        .iter()
        .map(|provider| provider.as_str())
        .collect();
    let bindings: std::collections::BTreeMap<_, _> = policy
        .bindings
        .iter()
        .map(|(provider, id)| (provider.as_str(), id.as_str()))
        .collect();
    json!({"version":1,"providers":provider_names,"bindings":bindings,
        "portable_summary":policy.reasoning == ReasoningPortability::VerifiedProviderSummary})
}

fn confirm(
    state: &Path,
    policy: &ProfileRoutingPolicy,
    mut input: impl BufRead,
    mut explanation: impl Write,
) -> Result<()> {
    let marker = consent_marker(policy);
    let dir = consent_dir(state)?;
    let path = dir.join(format!("{}.json", policy.name));
    if confirmed(&dir, &path, &marker)? {
        return Ok(());
    }
    let provider_names: Vec<_> = policy
        .allowed
        .iter()
        .map(|provider| provider.as_str())
        .collect();
    writeln!(explanation, "Switching models in a mixed profile can send conversation history, prompts, and tool results to {}.", provider_names.join(" / ")).map_err(|_| failed())?;
    writeln!(
        explanation,
        "Portable summary sharing: {}. Check each provider’s terms and data handling requirements.",
        if marker["portable_summary"] == true {
            "enabled"
        } else {
            "disabled"
        }
    )
    .map_err(|_| failed())?;
    write!(explanation, "Continue with this profile? [y/N] ")
        .and_then(|()| explanation.flush())
        .map_err(|_| failed())?;
    let mut answer = Vec::new();
    (&mut input)
        .take(17)
        .read_until(b'\n', &mut answer)
        .map_err(|_| failed())?;
    if !matches!(
        answer.as_slice(),
        b"y\n" | b"Y\n" | b"yes\n" | b"y\r\n" | b"yes\r\n"
    ) {
        return Err(CliError::invalid(
            "mixed_consent_required",
            "Mixed launch cancelled. The default is not to consent",
        ));
    }
    save(state, &dir, &path, &marker)
}

fn confirmed(dir: &Path, path: &Path, marker: &Value) -> Result<bool> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if !meta.is_dir() || !private(&meta) => return Err(failed()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(failed()),
        Ok(_) => (),
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(failed()),
    };
    let meta = file.metadata().map_err(|_| failed())?;
    if !meta.is_file() || !private(&meta) {
        return Err(failed());
    }
    let mut bytes = Vec::new();
    file.take(16385)
        .read_to_end(&mut bytes)
        .map_err(|_| failed())?;
    Ok(bytes.len() <= 16384
        && serde_json::from_slice::<Value>(&bytes).is_ok_and(|prior| &prior == marker))
}

fn save(state: &Path, dir: &Path, path: &Path, marker: &Value) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        builder.mode(0o700);
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    for directory in [state, dir] {
        builder.create(directory).map_err(|_| failed())?;
        let metadata = fs::symlink_metadata(directory).map_err(|_| failed())?;
        if !metadata.is_dir() || !private(&metadata) {
            return Err(failed());
        }
    }
    let nonce = IngressKey::generate()?;
    let temporary = dir.join(format!(".consent-{}", nonce.expose_secret()));
    let mut file = options.open(&temporary).map_err(|_| failed())?;
    let result = serde_json::to_writer(&mut file, marker)
        .map_err(io::Error::from)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(|_| failed())
}

#[cfg(unix)]
fn private(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid only returns the effective user ID.
    metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0
}

#[cfg(not(unix))]
fn private(_: &fs::Metadata) -> bool {
    false
}

fn failed() -> CliError {
    CliError::failure(
        "mixed_consent_state",
        "Could not safely process consent for the mixed profile",
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn first_use_requires_affirmation_and_scope_changes_reprompt() {
        let tmp = tempfile::tempdir().unwrap();
        let loaded = crate::config::load(&tmp.path().join("config.toml")).unwrap();
        let mut policy = loaded.config.get("mixed").unwrap().policy("mixed").unwrap();
        let state = tmp.path().join("state");
        let mut prompt = Vec::new();
        assert_eq!(
            confirm(&state, &policy, b"\n".as_slice(), &mut prompt)
                .unwrap_err()
                .exit,
            2
        );
        assert!(!state.exists());
        assert_eq!(require_saved_consent(&state, &policy).unwrap_err().exit, 2);
        let prompt = String::from_utf8(prompt).unwrap();
        for provider in ["claude", "openai", "glm"] {
            assert!(prompt.contains(provider));
        }
        confirm(&state, &policy, b"yes\n".as_slice(), Vec::new()).unwrap();
        require_saved_consent(&state, &policy).unwrap();
        let mut no_prompt = Vec::new();
        confirm(&state, &policy, b"".as_slice(), &mut no_prompt).unwrap();
        assert!(no_prompt.is_empty());
        policy.reasoning = ReasoningPortability::VerifiedProviderSummary;
        assert_eq!(
            confirm(&state, &policy, b"no\n".as_slice(), Vec::new())
                .unwrap_err()
                .exit,
            2
        );
    }
}
