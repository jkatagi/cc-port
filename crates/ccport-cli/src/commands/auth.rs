use ccport_proxy::{
    AuthAction, AuthEvent, AuthObserver, CredentialMode, CredentialState, CredentialStatus,
    ProfileRoutingPolicy, ProviderId, ProxyErrorKind, ShutdownSignal,
};
use secrecy::SecretString;
use serde_json::json;
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::{
    io::{self, Read, Write},
    sync::Arc,
};

use super::LocalRuntime;
use crate::{
    diagnostic::{Check, CliError, Response, Result, Status, checks_exit},
    platform::Clock,
};

fn source(mode: CredentialMode) -> &'static str {
    match mode {
        CredentialMode::Owned(ccport_proxy::OwnedBackend::File) => "file",
        CredentialMode::Owned(ccport_proxy::OwnedBackend::Keychain) => "keychain",
        CredentialMode::CodexCliReadOnly => "codex-cli",
        CredentialMode::OpenCodeGlmReadOnly => "opencode",
        CredentialMode::EphemeralGlm => "env",
        CredentialMode::ClaudeClient => "claude-cli",
        _ => "unknown",
    }
}

fn state(status: &CredentialStatus, clock: &dyn Clock) -> (Check, &'static str) {
    let state = if status.state == CredentialState::Usable
        && status.expires_at.is_some_and(|t| t <= clock.now())
    {
        CredentialState::Expired
    } else {
        status.state
    };
    let (code, level, message) = match state {
        CredentialState::Usable => (
            "credential_available",
            Status::Ok,
            "Local credentials are present. Connectivity has not been checked",
        ),
        CredentialState::Missing => (
            "missing_credential",
            Status::SetupRequired,
            "Set up credentials first",
        ),
        CredentialState::Expired => (
            "expired_credential",
            Status::SetupRequired,
            "The credentials have expired",
        ),
        CredentialState::ClientManaged => (
            "client_managed_credential",
            Status::Warning,
            "Claude Code manages authentication. Sign-in has not been checked",
        ),
        _ => (
            "credential_unavailable",
            Status::Error,
            "Could not check credential status",
        ),
    };
    (
        Check {
            code,
            status: level,
            message,
            provider: Some(status.provider.as_str()),
        },
        source(status.mode),
    )
}

pub(crate) async fn collect(
    runtime: &impl LocalRuntime,
    policy: &ProfileRoutingPolicy,
    provider: Option<ProviderId>,
    clock: &dyn Clock,
) -> Result<Vec<(Check, Option<&'static str>)>> {
    if provider.is_some_and(|p| !policy.bindings.contains_key(&p)) {
        return Err(CliError::invalid(
            "provider_not_in_profile",
            "The requested provider is not part of this profile",
        ));
    }
    let mut checks = Vec::new();
    for (&p, id) in policy
        .bindings
        .iter()
        .filter(|(p, _)| provider.is_none_or(|selected| **p == selected))
    {
        let result = match runtime.auth_status(id).await {
            Ok(status) => {
                let (check, src) = state(&status, clock);
                (check, Some(src))
            }
            Err(err) if err.kind() == ProxyErrorKind::NotImplemented => (
                Check {
                    code: "credential_status_unimplemented",
                    status: Status::Warning,
                    provider: Some(p.as_str()),
                    message: "Status checks are not yet available for this credential source",
                },
                None,
            ),
            Err(err) if err.kind() == ProxyErrorKind::MissingCredential => (
                Check {
                    code: "missing_credential",
                    status: Status::SetupRequired,
                    provider: Some(p.as_str()),
                    message: "Set up credentials first",
                },
                None,
            ),
            Err(_) => (
                Check {
                    code: "credential_status_error",
                    status: Status::Error,
                    provider: Some(p.as_str()),
                    message: "Could not check credential status",
                },
                None,
            ),
        };
        checks.push(result);
    }
    Ok(checks)
}

pub(crate) async fn run(
    runtime: &impl LocalRuntime,
    policy: &ProfileRoutingPolicy,
    provider: Option<ProviderId>,
    clock: &dyn Clock,
    json_output: bool,
) -> Result<Response> {
    let checks = collect(runtime, policy, provider, clock).await?;
    let mut text = String::new();
    let checks: Vec<_> = checks
        .into_iter()
        .map(|(check, source)| {
            use std::fmt::Write;
            let _ = writeln!(
                text,
                "{}: {}{}",
                check.provider.unwrap_or("?"),
                check.message,
                source.map_or_else(String::new, |src| format!(" ({src})"))
            );
            (check, source)
        })
        .collect();
    let output: Vec<_> = checks.iter().map(|(check, source)| json!({ "provider": check.provider, "source": source, "code": check.code, "status": check.status, "message": check.message })).collect();
    let checks: Vec<_> = checks.into_iter().map(|(check, _)| check).collect();
    Ok(Response::display(
        json_output,
        json!({"schema_version": 1, "profile": policy.name.as_str(), "checks": output}),
        text,
        checks_exit(&checks),
    ))
}

const MAX_GLM_KEY_BYTES: usize = 4096;

struct TerminalAuthObserver;

impl AuthObserver for TerminalAuthObserver {
    fn on_event(&self, event: AuthEvent) {
        use secrecy::ExposeSecret;
        let output = terminal_output();
        let Ok(mut stderr) = output else { return };
        match event {
            AuthEvent::Browser { url } => {
                let _ = writeln!(
                    stderr,
                    "Open this URL in your browser to authenticate (shown only in this terminal):\n{}",
                    url.expose_secret()
                );
            }
            AuthEvent::Device {
                verification_uri,
                user_code,
            } => {
                let _ = writeln!(
                    stderr,
                    "Open this URL and enter the device code (shown only in this terminal):\nURL: {}\nCode: {}",
                    verification_uri.expose_secret(),
                    user_code.expose_secret()
                );
            }
            AuthEvent::Progress { code } => {
                let _ = writeln!(stderr, "Authentication in progress ({code})");
            }
        }
    }
}

fn terminal_output() -> io::Result<std::fs::File> {
    let terminal = std::fs::OpenOptions::new().write(true).open("/dev/tty")?;
    if !std::io::IsTerminal::is_terminal(&terminal) {
        return Err(io::Error::other("not a terminal"));
    }
    Ok(terminal)
}

#[cfg(unix)]
struct NoEchoGuard<'a> {
    fd: BorrowedFd<'a>,
    original: libc::termios,
}

#[cfg(unix)]
impl<'a> NoEchoGuard<'a> {
    fn enable(fd: BorrowedFd<'a>) -> io::Result<Self> {
        // SAFETY: Initialize storage for tcgetattr to write to.
        let mut original = unsafe { std::mem::zeroed() };
        // SAFETY: Pass a live terminal descriptor and a valid termios pointer.
        retry_terminal_call(|| unsafe { libc::tcgetattr(fd.as_raw_fd(), &mut original) })?;
        let mut hidden = original;
        hidden.c_lflag &= !libc::ECHO;
        // SAFETY: Set valid termios on the same terminal without waiting for output to drain.
        retry_terminal_call(|| unsafe { libc::tcsetattr(fd.as_raw_fd(), libc::TCSANOW, &hidden) })?;
        let guard = Self { fd, original };
        guard.flush_input()?;
        Ok(guard)
    }

    fn flush_input(&self) -> io::Result<()> {
        // SAFETY: Discard only unread input on the borrowed terminal descriptor.
        retry_terminal_call(|| unsafe { libc::tcflush(self.fd.as_raw_fd(), libc::TCIFLUSH) })
    }
}

#[cfg(unix)]
impl Drop for NoEchoGuard<'_> {
    fn drop(&mut self) {
        let _ = self.flush_input();
        // SAFETY: Restore the saved termios settings on the same terminal.
        let _ = retry_terminal_call(|| unsafe {
            libc::tcsetattr(self.fd.as_raw_fd(), libc::TCSANOW, &self.original)
        });
    }
}

#[cfg(unix)]
fn retry_terminal_call(mut call: impl FnMut() -> libc::c_int) -> io::Result<()> {
    loop {
        if call() == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn parse_glm_key_line(bytes: &[u8]) -> Result<SecretString> {
    if bytes.len() > MAX_GLM_KEY_BYTES + 2 {
        return Err(CliError::invalid(
            "invalid_glm_key_input",
            "The GLM API key exceeds the input size limit",
        ));
    }
    let value = std::str::from_utf8(bytes).map_err(|_| {
        CliError::invalid(
            "invalid_glm_key_input",
            "Enter the GLM API key as one UTF-8 line",
        )
    })?;
    let value = value
        .strip_suffix('\n')
        .map_or(value, |line| line.strip_suffix('\r').unwrap_or(line));
    if value.is_empty()
        || value.len() > MAX_GLM_KEY_BYTES
        || !value.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(CliError::invalid(
            "invalid_glm_key_input",
            "The GLM API key cannot contain spaces or control characters",
        ));
    }
    Ok(SecretString::from(value.to_owned()))
}

async fn read_glm_key(stdin_flag: bool) -> Result<SecretString> {
    use std::io::IsTerminal;
    let is_tty = io::stdin().is_terminal();
    if is_tty && stdin_flag {
        return Err(CliError::invalid(
            "stdin_requires_pipe",
            "--stdin requires non-terminal input",
        ));
    }
    if is_tty {
        return read_glm_terminal().await;
    }
    if !stdin_flag {
        return Err(CliError::invalid(
            "stdin_required",
            "Use --stdin when input is not a terminal",
        ));
    }
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take((MAX_GLM_KEY_BYTES + 3) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| input_failed())?;
    parse_glm_key_line(&bytes)
}

#[cfg(unix)]
async fn read_glm_terminal() -> Result<SecretString> {
    let mut signals = crate::launch::supervise::Signals::new()?;
    let (cancel_reader, cancel_writer) = io::pipe().map_err(|_| input_failed())?;
    let mut reader = tokio::task::spawn_blocking(move || read_glm_terminal_blocking(cancel_reader));
    let signal = tokio::select! {
        biased;
        signal = signals.next() => signal,
        result = &mut reader => return result.map_err(|_| input_failed())?,
    };
    // Close the writer to wake the input worker, then wait for it to restore terminal settings.
    drop(cancel_writer);
    let _ = reader.await;
    Err(auth_interrupted(signal))
}

#[cfg(unix)]
fn read_glm_terminal_blocking(cancel: io::PipeReader) -> Result<SecretString> {
    use std::os::unix::fs::OpenOptionsExt;

    let terminal = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/tty")
        .map_err(|_| input_failed())?;
    // SAFETY: Only queries a live terminal descriptor and the current process group.
    if unsafe { libc::tcgetpgrp(terminal.as_raw_fd()) != libc::getpgrp() } {
        return Err(input_failed());
    }
    let no_echo = NoEchoGuard::enable(terminal.as_fd()).map_err(|_| {
        CliError::failure(
            "terminal_echo_control_failed",
            "Could not disable terminal echo",
        )
    })?;
    let mut prompt = &terminal;
    writeln!(prompt, "Enter your GLM API key (input will not be shown):")
        .and_then(|()| prompt.flush())
        .map_err(|_| input_failed())?;
    let result = poll_glm_key(&terminal, &cancel);
    drop(no_echo);
    let _ = writeln!(prompt);
    result
}

#[cfg(unix)]
fn poll_glm_key(mut terminal: &std::fs::File, cancel: &io::PipeReader) -> Result<SecretString> {
    let mut buffer = [0_u8; MAX_GLM_KEY_BYTES + 3];
    let mut used = 0;
    loop {
        wait_glm_input(terminal.as_fd(), cancel.as_fd())?;
        match terminal.read(&mut buffer[used..]) {
            Ok(0) => return parse_glm_key_line(&buffer[..used]),
            Ok(n) => {
                used += n;
                if buffer[..used].contains(&b'\n') || used == buffer.len() {
                    return parse_glm_key_line(&buffer[..used]);
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            Err(_) => return Err(input_failed()),
        }
    }
}

#[cfg(unix)]
fn wait_glm_input(terminal: BorrowedFd<'_>, cancel: BorrowedFd<'_>) -> Result<()> {
    let tty = terminal.as_raw_fd();
    let cancel = cancel.as_raw_fd();
    let mut fds = [
        libc::pollfd {
            fd: cancel,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: tty,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    #[cfg(target_os = "macos")]
    // On macOS, poll rejects /dev/tty. Watch stdin only if it refers to the same controlling terminal.
    // SAFETY: Only queries session IDs and does not change terminal settings or descriptors.
    if unsafe { libc::tcgetsid(libc::STDIN_FILENO) == libc::getsid(0) } {
        fds[1].fd = libc::STDIN_FILENO;
    }
    loop {
        // SAFETY: Pass a writable pollfd array with its exact length for the duration of the call.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(input_failed());
        }
        if fds[0].revents != 0 {
            return Err(input_failed());
        }
        #[cfg(target_os = "macos")]
        if fds[1].revents & libc::POLLNVAL != 0 {
            // If stdin was opened from /dev/tty, use select on the same terminal instead.
            return select_glm_input(tty, cancel);
        }
        return if fds[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            Ok(())
        } else {
            Err(input_failed())
        };
    }
}

#[cfg(target_os = "macos")]
fn select_glm_input(terminal: libc::c_int, cancel: libc::c_int) -> Result<()> {
    let fds = [terminal, cancel];
    if !fds
        .iter()
        .all(|&fd| usize::try_from(fd).is_ok_and(|fd| fd < libc::FD_SETSIZE))
    {
        return Err(input_failed());
    }
    loop {
        // SAFETY: The descriptor indices are in range, and the descriptor set is writable.
        let (count, cancelled) = unsafe {
            let mut readable = std::mem::zeroed();
            for fd in fds {
                libc::FD_SET(fd, &mut readable);
            }
            let count = libc::select(
                terminal.max(cancel) + 1,
                &mut readable,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            (count, libc::FD_ISSET(cancel, &readable))
        };
        if count < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return if count > 0 && !cancelled {
            Ok(())
        } else {
            Err(input_failed())
        };
    }
}

#[cfg(not(unix))]
async fn read_glm_terminal() -> Result<SecretString> {
    Err(CliError::failure(
        "terminal_echo_unsupported",
        "Input without terminal echo is not available on this platform",
    ))
}

fn input_failed() -> CliError {
    CliError::failure("glm_key_input_failed", "Could not read the GLM API key")
}

fn auth_interrupted(signal: i32) -> CliError {
    let mut error = CliError::failure("auth_cancelled", "Authentication was cancelled");
    error.exit = u8::try_from(128 + signal).unwrap_or(1);
    error
}

fn binding(
    policy: &ProfileRoutingPolicy,
    provider: ProviderId,
) -> Result<&ccport_proxy::CredentialProfileId> {
    policy.bindings.get(&provider).ok_or_else(|| {
        CliError::invalid(
            "provider_not_in_profile",
            "The requested provider is not part of this profile",
        )
    })
}

fn require_owned(status: &CredentialStatus) -> Result<()> {
    let message = match status.mode {
        CredentialMode::Owned(_) => return Ok(()),
        CredentialMode::CodexCliReadOnly => {
            "codex-cli credentials are read-only. Run codex login to authenticate"
        }
        CredentialMode::OpenCodeGlmReadOnly => {
            "OpenCode credentials are read-only. Authenticate with OpenCode"
        }
        CredentialMode::EphemeralGlm => {
            "Credentials from environment variables cannot be changed here. Set the environment variable directly"
        }
        CredentialMode::ClaudeClient => "Manage Claude Code authentication in Claude Code",
        _ => "This credential source cannot be changed",
    };
    Err(CliError::invalid("credential_source_read_only", message))
}

pub(crate) async fn login(
    runtime: &impl LocalRuntime,
    policy: &ProfileRoutingPolicy,
    provider: ProviderId,
    device: bool,
    stdin: bool,
) -> Result<Response> {
    let id = binding(policy, provider)?;
    let before = runtime.auth_status(id).await?;
    require_owned(&before)?;
    if provider == ProviderId::Codex {
        terminal_output().map_err(|_| {
            CliError::invalid(
                "auth_terminal_required",
                "Use a terminal to display the authentication URL or device code",
            )
        })?;
    }
    let action = match provider {
        ProviderId::Codex if device => AuthAction::CodexDevice,
        ProviderId::Codex => AuthAction::CodexBrowser,
        ProviderId::Glm => AuthAction::GlmApiKey(read_glm_key(stdin).await?),
        _ => {
            return Err(CliError::invalid(
                "unsupported_auth_provider",
                "Manage Claude Code authentication in Claude Code",
            ));
        }
    };
    let mut signals = crate::launch::supervise::Signals::new()?;
    let cancel = ShutdownSignal::new();
    let observer: Arc<dyn AuthObserver> = Arc::new(TerminalAuthObserver);
    let operation = runtime.auth_login(id, action, observer, cancel.clone());
    tokio::pin!(operation);
    tokio::select! {
        result = &mut operation => {
            let status = result?;
            let (check, _) = state(&status, &crate::platform::SystemClock);
            let text = format!("{}: Authentication status: {}\n", provider.as_str(), check.message);
            let exit = checks_exit(std::slice::from_ref(&check));
            Ok(Response::display(false, json!({"schema_version": 1, "provider": provider.as_str(), "code": check.code, "status": check.status}), text, exit))
        }
        signal = signals.next() => {
            cancel.cancel();
            let result = tokio::time::timeout(std::time::Duration::from_secs(3), &mut operation).await;
            if matches!(result, Ok(Ok(status)) if status.state == CredentialState::Usable) {
                return Ok(Response::display(false, json!({"schema_version": 1, "provider": provider.as_str(), "status": "usable"}), "Authentication completed before the interruption.\n", 0));
            }
            Err(auth_interrupted(signal))
        }
    }
}

pub(crate) async fn logout(
    runtime: &impl LocalRuntime,
    policy: &ProfileRoutingPolicy,
    provider: ProviderId,
) -> Result<Response> {
    let id = binding(policy, provider)?;
    let before = runtime.auth_status(id).await?;
    require_owned(&before)?;
    let status = runtime.auth_logout(id).await?;
    let text = format!(
        "{}: Removed local credentials managed by ccport. Credentials in running processes and upstream sessions will not be revoked.\n",
        provider.as_str()
    );
    Ok(Response::display(
        false,
        json!({"schema_version": 1, "provider": provider.as_str(), "status": format!("{:?}", status.state), "warning": "Credentials in running processes and upstream sessions will not be revoked"}),
        text,
        0,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use secrecy::ExposeSecret;

    #[test]
    fn glm_input_parser_accepts_only_one_bounded_nonempty_line() {
        assert_eq!(
            parse_glm_key_line(b"dummy-glm-key\n")
                .unwrap()
                .expose_secret(),
            "dummy-glm-key"
        );
        for invalid in [
            b"".as_slice(),
            b" leading",
            b"trailing ",
            b"two\nlines",
            b"x\0y",
        ] {
            assert!(parse_glm_key_line(invalid).is_err());
        }
        assert!(parse_glm_key_line(&vec![b'x'; MAX_GLM_KEY_BYTES + 1]).is_err());
    }
}
