use ccport_proxy::{
    AuthAction, AuthEvent, AuthObserver, CredentialMode, CredentialState, CredentialStatus,
    ManualCallbackReader, ModelVisibility, ProfileRoutingPolicy, ProviderId, ProxyError,
    ProxyErrorKind, ResolveOptions, ShutdownSignal, SiwcLoginOptions,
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
        if status.provider == ProviderId::OpenAi {
            "siwc"
        } else {
            source(status.mode)
        },
    )
}

pub(crate) async fn collect(
    runtime: &impl LocalRuntime,
    policy: &ProfileRoutingPolicy,
    provider: Option<ProviderId>,
    clock: &dyn Clock,
) -> Result<Vec<(Check, Option<&'static str>, Option<CredentialStatus>)>> {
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
                (check, Some(src), Some(status))
            }
            Err(err) if err.kind() == ProxyErrorKind::NotImplemented => (
                Check {
                    code: "credential_status_unimplemented",
                    status: Status::Warning,
                    provider: Some(p.as_str()),
                    message: "Status checks are not yet available for this credential source",
                },
                None,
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
        .map(|(check, source, status)| {
            use std::fmt::Write;
            let _ = writeln!(
                text,
                "{}: {}{}",
                check.provider.unwrap_or("?"),
                check.message,
                source.map_or_else(String::new, |src| format!(" ({src})"))
            );
            if check.provider == Some("openai") {
                let label = |value: Option<bool>| match value {
                    Some(true) => "yes",
                    Some(false) => "no",
                    None => "unknown",
                };
                let _ = writeln!(text, "  Client registered: {}; granted scopes reported: {}; ChatGPT plan use: {}; resource access: {}",
                    label(status.as_ref().and_then(|s| s.client_registered)),
                    label(status.as_ref().and_then(|s| s.granted_scopes_present)),
                    label(status.as_ref().and_then(|s| s.chatgpt_tokens_use_direct)),
                    label(status.as_ref().and_then(|s| s.resource_invoke_granted)),
                );
                let _ = writeln!(text, "  Manage usage: https://chatgpt.com/settings/usage");
            }
            (check, source, status)
        })
        .collect();
    let output: Vec<_> = checks
        .iter()
        .map(|(check, source, status)| {
            let mut item = json!({ "provider": check.provider, "source": source, "code": check.code, "status": check.status, "message": check.message });
            if check.provider == Some(ProviderId::OpenAi.as_str()) {
                item["client_registered"] = json!(status.as_ref().and_then(|s| s.client_registered));
                item["granted_scopes_present"] = json!(status.as_ref().and_then(|s| s.granted_scopes_present));
                item["chatgpt_tokens_use_direct"] = json!(status.as_ref().and_then(|s| s.chatgpt_tokens_use_direct));
                item["resource_invoke_granted"] = json!(status.as_ref().and_then(|s| s.resource_invoke_granted));
                item["credential_state"] = json!(status.as_ref().map(|s| format!("{:?}", s.state).to_lowercase()));
            }
            item
        })
        .collect();
    let checks: Vec<_> = checks.into_iter().map(|(check, _, _)| check).collect();
    Ok(Response::display(
        json_output,
        json!({"schema_version": 1, "profile": policy.name.as_str(), "checks": output}),
        text,
        checks_exit(&checks),
    ))
}

#[cfg(unix)]
async fn confirm_siwc_privacy(signals: &mut crate::launch::supervise::Signals) -> Result<()> {
    use std::io::IsTerminal;
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(CliError::invalid(
            "auth_terminal_required",
            "Sign-in requires a foreground terminal for the privacy notice and consent",
        ));
    }
    cancellable_terminal(signals, |cancel| {
        let terminal = open_input_terminal().map_err(|_| CliError::invalid(
            "auth_terminal_required",
            "Sign-in requires a foreground terminal for the privacy notice and consent",
        ))?;
        // SAFETY: Discard only input queued before the notice on this live terminal.
        retry_terminal_call(|| unsafe { libc::tcflush(terminal.as_raw_fd(), libc::TCIFLUSH) })
            .map_err(|_| input_failed())?;
        let mut prompt = &terminal;
        writeln!(prompt, "cc-port sends your input to OpenAI and uses your ChatGPT plan allowance. Optional ChatGPT credits may also be involved.")
            .and_then(|()| writeln!(prompt, "Credentials are stored locally under this user account's cc-port state directory (siwc/). Manage app limits at https://chatgpt.com/settings/usage. You can disconnect cc-port in ChatGPT Settings."))
            .and_then(|()| writeln!(prompt, "Type 'Continue with ChatGPT' to continue:"))
            .and_then(|()| prompt.flush())
            .map_err(|_| input_failed())?;
        let mut answer = [0; 64];
        let n = read_terminal_line(&terminal, &cancel, &mut answer)?;
        if matches!(&answer[..n], b"Continue with ChatGPT\n" | b"Continue with ChatGPT\r\n") {
            Ok(())
        } else {
            Err(CliError::invalid("auth_consent_required", "Sign-in was cancelled because consent was not given"))
        }
    }).await
}

#[cfg(not(unix))]
async fn confirm_siwc_privacy(_: &mut crate::launch::supervise::Signals) -> Result<()> {
    Err(CliError::invalid(
        "auth_terminal_required",
        "Sign-in requires a supported foreground terminal",
    ))
}

const MAX_GLM_KEY_BYTES: usize = 4096;
const MAX_CALLBACK_URL_BYTES: usize = 8192;

struct TerminalManualCallbackReader;

impl ManualCallbackReader for TerminalManualCallbackReader {
    fn read_callback_url(
        &self,
        cancel: ShutdownSignal,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = std::result::Result<SecretString, ProxyError>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async move { read_manual_callback_terminal(cancel).await })
    }
}

#[cfg(unix)]
async fn read_manual_callback_terminal(
    cancel: ShutdownSignal,
) -> std::result::Result<SecretString, ProxyError> {
    if cancel.is_cancelled() {
        return Err(ProxyError::AuthenticationCancelled);
    }
    let (cancel_reader, cancel_writer) =
        io::pipe().map_err(|_| ProxyError::AuthenticationFailed)?;
    let mut reader = tokio::task::spawn_blocking(move || read_callback_url_blocking(cancel_reader));
    tokio::select! {
        biased;
        () = cancel.cancelled() => {
            drop(cancel_writer);
            let _ = reader.await;
            Err(ProxyError::AuthenticationCancelled)
        }
        result = &mut reader => result.map_err(|_| ProxyError::AuthenticationFailed)?,
    }
}

#[cfg(unix)]
fn read_callback_url_blocking(
    cancel: io::PipeReader,
) -> std::result::Result<SecretString, ProxyError> {
    let terminal = open_input_terminal().map_err(|_| ProxyError::AuthenticationFailed)?;
    let no_echo =
        NoEchoGuard::enable(terminal.as_fd()).map_err(|_| ProxyError::AuthenticationFailed)?;
    let mut prompt = &terminal;
    writeln!(
        prompt,
        "Paste the full redirect URL from your browser (input will not be shown):"
    )
    .and_then(|()| prompt.flush())
    .map_err(|_| ProxyError::AuthenticationFailed)?;
    let mut buffer = vec![0_u8; MAX_CALLBACK_URL_BYTES + 3];
    let result = read_terminal_line(&terminal, &cancel, &mut buffer)
        .map_err(|_| ProxyError::AuthenticationFailed)
        .and_then(|n| parse_callback_url_line(&buffer[..n]));
    drop(no_echo);
    let _ = writeln!(prompt);
    result
}

#[cfg(not(unix))]
async fn read_manual_callback_terminal(
    _cancel: ShutdownSignal,
) -> std::result::Result<SecretString, ProxyError> {
    Err(ProxyError::AuthenticationFailed)
}

fn parse_callback_url_line(bytes: &[u8]) -> std::result::Result<SecretString, ProxyError> {
    if bytes.len() > MAX_CALLBACK_URL_BYTES + 2 {
        return Err(ProxyError::AuthenticationFailed);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| ProxyError::AuthenticationFailed)?;
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_CALLBACK_URL_BYTES
        || trimmed.bytes().any(|b| b.is_ascii_control())
    {
        return Err(ProxyError::AuthenticationFailed);
    }
    Ok(SecretString::from(trimmed.to_owned()))
}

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
    cancellable_terminal(&mut signals, read_glm_terminal_blocking).await
}

#[cfg(unix)]
async fn cancellable_terminal<T: Send + 'static>(
    signals: &mut crate::launch::supervise::Signals,
    read: impl FnOnce(io::PipeReader) -> Result<T> + Send + 'static,
) -> Result<T> {
    let (cancel_reader, cancel_writer) = io::pipe().map_err(|_| input_failed())?;
    let mut reader = tokio::task::spawn_blocking(move || read(cancel_reader));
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
fn open_input_terminal() -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    let terminal = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/tty")?;
    // SAFETY: Only queries a live terminal descriptor and the current process group.
    if unsafe { libc::tcgetpgrp(terminal.as_raw_fd()) != libc::getpgrp() } {
        return Err(io::Error::other("not the foreground terminal"));
    }
    Ok(terminal)
}

#[cfg(unix)]
fn read_glm_terminal_blocking(cancel: io::PipeReader) -> Result<SecretString> {
    let terminal = open_input_terminal().map_err(|_| input_failed())?;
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
    let mut buffer = [0_u8; MAX_GLM_KEY_BYTES + 3];
    let result = read_terminal_line(&terminal, &cancel, &mut buffer)
        .and_then(|n| parse_glm_key_line(&buffer[..n]));
    drop(no_echo);
    let _ = writeln!(prompt);
    result
}

#[cfg(unix)]
fn read_terminal_line(
    mut terminal: &std::fs::File,
    cancel: &io::PipeReader,
    buffer: &mut [u8],
) -> Result<usize> {
    let mut used = 0;
    loop {
        wait_terminal_input(terminal.as_fd(), cancel.as_fd())?;
        match terminal.read(&mut buffer[used..]) {
            Ok(0) => return Ok(used),
            Ok(n) => {
                used += n;
                if buffer[..used].contains(&b'\n') || used == buffer.len() {
                    return Ok(used);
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
fn wait_terminal_input(terminal: BorrowedFd<'_>, cancel: BorrowedFd<'_>) -> Result<()> {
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
            return select_terminal_input(tty, cancel);
        }
        return if fds[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            Ok(())
        } else {
            Err(input_failed())
        };
    }
}

#[cfg(target_os = "macos")]
fn select_terminal_input(terminal: libc::c_int, cancel: libc::c_int) -> Result<()> {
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
    stdin: bool,
    callback_port: Option<u16>,
    manual_callback: bool,
) -> Result<Response> {
    let id = binding(policy, provider)?;
    let before = runtime.auth_status(id).await?;
    require_owned(&before)?;
    let mut signals = crate::launch::supervise::Signals::new()?;
    if provider == ProviderId::OpenAi {
        if before.client_registered != Some(true) {
            confirm_siwc_privacy(&mut signals).await?;
        }
        if manual_callback {
            use std::io::IsTerminal;
            if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
                return Err(CliError::invalid(
                    "auth_terminal_required",
                    "--manual-callback requires a foreground terminal",
                ));
            }
        }
        terminal_output().map_err(|_| {
            CliError::invalid(
                "auth_terminal_required",
                "Use a terminal to display the authentication URL",
            )
        })?;
    }
    let action = match provider {
        ProviderId::OpenAi => AuthAction::OpenAiSiwc(SiwcLoginOptions {
            callback_port,
            manual_callback: manual_callback
                .then(|| Arc::new(TerminalManualCallbackReader) as Arc<dyn ManualCallbackReader>),
        }),
        ProviderId::Glm => AuthAction::GlmApiKey(read_glm_key(stdin).await?),
        _ => {
            return Err(CliError::invalid(
                "unsupported_auth_provider",
                "Manage Claude Code authentication in Claude Code",
            ));
        }
    };
    tokio::select! {
        biased;
        signal = signals.next() => return Err(auth_interrupted(signal)),
        () = std::future::ready(()) => (),
    }
    let cancel = ShutdownSignal::new();
    let observer: Arc<dyn AuthObserver> = Arc::new(TerminalAuthObserver);
    let operation = runtime.auth_login(id, action, observer, cancel.clone());
    tokio::pin!(operation);
    let signal = tokio::select! {
        biased;
        signal = signals.next() => signal,
        result = &mut operation => {
            let status = result?;
            let (check, _) = state(&status, &crate::platform::SystemClock);
            let mut text = format!("{}: Authentication status: {}\n", provider.as_str(), check.message);
            let refreshed = post_login_refresh(runtime, policy, provider, &status, Some(&mut signals)).await;
            match refreshed {
                RefreshResult::Skipped => {}
                RefreshResult::Refreshed(count) => {
                    use std::fmt::Write;
                    let _ = writeln!(text, "openai: Cached {count} available models from OpenAI.");
                }
                RefreshResult::Failed => {
                    use std::fmt::Write;
                    let _ = writeln!(
                        text,
                        "Warning: could not refresh the OpenAI model catalog automatically. Run 'ccport models --profile {} --refresh'.",
                        policy.name.as_str()
                    );
                }
            }
            let exit = checks_exit(std::slice::from_ref(&check));
            return Ok(Response::display(false, json!({"schema_version": 1, "provider": provider.as_str(), "code": check.code, "status": check.status}), text, exit));
        }
    };
    cancel.cancel();
    let result = tokio::time::timeout(std::time::Duration::from_secs(3), &mut operation).await;
    if matches!(result, Ok(Ok(status)) if status.state == CredentialState::Usable) {
        return Ok(Response::display(
            false,
            json!({"schema_version": 1, "provider": provider.as_str(), "status": "usable"}),
            "Authentication completed before the interruption.\n",
            0,
        ));
    }
    Err(auth_interrupted(signal))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RefreshResult {
    Skipped,
    Refreshed(usize),
    Failed,
}

async fn post_login_refresh(
    runtime: &impl LocalRuntime,
    policy: &ProfileRoutingPolicy,
    provider: ProviderId,
    status: &CredentialStatus,
    signals: Option<&mut crate::launch::supervise::Signals>,
) -> RefreshResult {
    if provider != ProviderId::OpenAi || status.state != CredentialState::Usable {
        return RefreshResult::Skipped;
    }
    let options = ResolveOptions {
        routing: policy.clone(),
    };
    let refresh = runtime.refresh_catalog(&options);
    let outcome = match signals {
        Some(signals) => tokio::select! {
            biased;
            _ = signals.next() => return RefreshResult::Failed,
            result = refresh => result,
        },
        None => refresh.await,
    };
    match outcome {
        Ok(snapshot) => {
            let count = snapshot
                .entries()
                .iter()
                .filter(|entry| {
                    entry.provider == ProviderId::OpenAi
                        && entry.visibility == ModelVisibility::Listed
                })
                .count();
            RefreshResult::Refreshed(count)
        }
        Err(_) => RefreshResult::Failed,
    }
}

pub(crate) async fn logout(
    runtime: &impl LocalRuntime,
    policy: &ProfileRoutingPolicy,
    provider: ProviderId,
    forget_registration: bool,
) -> Result<Response> {
    let id = binding(policy, provider)?;
    let before = runtime.auth_status(id).await?;
    require_owned(&before)?;
    let outcome = runtime
        .auth_logout(
            id,
            ccport_proxy::LogoutOptions {
                forget_registration,
            },
        )
        .await?;
    if provider != ProviderId::OpenAi {
        return Ok(Response::display(
            false,
            json!(null),
            format!(
                "{}: Removed local credentials managed by ccport. Credentials in running processes and upstream sessions will not be revoked.\n",
                provider.as_str()
            ),
            0,
        ));
    }
    let mut text = if outcome.already_signed_out {
        String::from("openai: Already signed out locally.\n")
    } else if outcome.local_session_cleared {
        String::from("openai: Local session cleared.\n")
    } else {
        String::from("openai: Local session removal was not confirmed.\n")
    };
    if outcome.remote_revoked {
        text.push_str("The upstream session was revoked.\n");
    } else if !outcome.already_signed_out {
        text.push_str("Warning: upstream revocation was not confirmed.\n");
    }
    text.push_str("To remove the app connection, disconnect cc-port in ChatGPT Settings.\n");
    if outcome.registration_forgotten {
        text.push_str("The local registration was forgotten.\n");
    }
    Ok(Response::display(
        false,
        json!({
            "schema_version": 1,
            "provider": provider.as_str(),
            "remote_revoked": outcome.remote_revoked,
            "local_session_cleared": outcome.local_session_cleared,
            "registration_forgotten": outcome.registration_forgotten,
            "already_signed_out": outcome.already_signed_out,
            "warning": if outcome.remote_revoked || outcome.already_signed_out { serde_json::Value::Null } else { json!("Upstream revocation was not confirmed") }
        }),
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

    #[tokio::test]
    async fn post_login_refresh_runs_only_for_usable_openai_and_is_best_effort() {
        use ccport_proxy::{
            CatalogSnapshot, CredentialProfileId, DiagnosticReport, Freshness, LogoutOptions,
            LogoutOutcome, ModelAvailability, ModelCapabilities, ModelEntry, ModelLane,
            ModelSource, OwnedBackend, ProbeReport, ProbeRequest, PublicModelId, RoutingMode,
        };
        use std::{
            collections::BTreeMap,
            sync::atomic::{AtomicUsize, Ordering},
        };

        struct FakeRuntime {
            refreshes: AtomicUsize,
            fail_refresh: bool,
            models: Vec<ModelEntry>,
        }
        impl LocalRuntime for FakeRuntime {
            async fn catalog(
                &self,
                _: &ResolveOptions,
            ) -> std::result::Result<Arc<CatalogSnapshot>, ProxyError> {
                unreachable!()
            }
            async fn refresh_catalog(
                &self,
                _: &ResolveOptions,
            ) -> std::result::Result<Arc<CatalogSnapshot>, ProxyError> {
                self.refreshes.fetch_add(1, Ordering::SeqCst);
                if self.fail_refresh {
                    return Err(ProxyError::ServerFailure);
                }
                Ok(Arc::new(
                    CatalogSnapshot::new(1, self.models.clone(), BTreeMap::new()).unwrap(),
                ))
            }
            async fn probe(&self, _: ProbeRequest) -> std::result::Result<ProbeReport, ProxyError> {
                unreachable!()
            }
            async fn auth_status(
                &self,
                _: &CredentialProfileId,
            ) -> std::result::Result<CredentialStatus, ProxyError> {
                unreachable!()
            }
            async fn auth_login(
                &self,
                _: &CredentialProfileId,
                _: AuthAction,
                _: Arc<dyn AuthObserver>,
                _: ShutdownSignal,
            ) -> std::result::Result<CredentialStatus, ProxyError> {
                unreachable!()
            }
            async fn auth_logout(
                &self,
                _: &CredentialProfileId,
                _: LogoutOptions,
            ) -> std::result::Result<LogoutOutcome, ProxyError> {
                unreachable!()
            }
            async fn diagnose(
                &self,
                _: &ProfileRoutingPolicy,
            ) -> std::result::Result<DiagnosticReport, ProxyError> {
                unreachable!()
            }
        }

        let cred_id = CredentialProfileId::new("openai").unwrap();
        let policy = ProfileRoutingPolicy {
            name: "openai".parse().unwrap(),
            mode: RoutingMode::Single(ProviderId::OpenAi),
            allowed: [ProviderId::OpenAi].into(),
            bindings: [(ProviderId::OpenAi, cred_id.clone())].into(),
            aliases: BTreeMap::new(),
            reasoning: ccport_proxy::ReasoningPortability::Off,
            images: ccport_proxy::ImagePruning::Off,
        };
        let make_status = |state| CredentialStatus {
            profile: cred_id.clone(),
            provider: ProviderId::OpenAi,
            mode: CredentialMode::Owned(OwnedBackend::File),
            state,
            expires_at: None,
            code: None,
            client_registered: Some(true),
            granted_scopes_present: Some(true),
            chatgpt_tokens_use_direct: Some(state == CredentialState::Usable),
            resource_invoke_granted: Some(state == CredentialState::Usable),
            last_observed_at: None,
        };
        let entry = ModelEntry {
            public_id: PublicModelId::new("openai:gpt-6.2-sol").unwrap(),
            provider: ProviderId::OpenAi,
            upstream_id: "gpt-6.2-sol".into(),
            credential_profile: cred_id.clone(),
            lane: ModelLane::OpenAiResponses,
            service_tier: None,
            capabilities: ModelCapabilities::default(),
            availability: ModelAvailability::Ready,
            source: ModelSource::OpenAiCache,
            freshness: Freshness::BuiltIn,
            visibility: ModelVisibility::Listed,
        };

        let ok_runtime = FakeRuntime {
            refreshes: AtomicUsize::new(0),
            fail_refresh: false,
            models: vec![entry],
        };
        // Non-usable status (e.g. missing direct scope) must NOT call refresh_catalog.
        assert_eq!(
            post_login_refresh(
                &ok_runtime,
                &policy,
                ProviderId::OpenAi,
                &make_status(CredentialState::Unavailable),
                None,
            )
            .await,
            RefreshResult::Skipped
        );
        assert_eq!(ok_runtime.refreshes.load(Ordering::SeqCst), 0);

        // Usable OpenAI login refreshes and reports listed model count.
        assert_eq!(
            post_login_refresh(
                &ok_runtime,
                &policy,
                ProviderId::OpenAi,
                &make_status(CredentialState::Usable),
                None,
            )
            .await,
            RefreshResult::Refreshed(1)
        );
        assert_eq!(ok_runtime.refreshes.load(Ordering::SeqCst), 1);

        // Transient refresh failure degrades to Failed without failing login.
        let failing_runtime = FakeRuntime {
            refreshes: AtomicUsize::new(0),
            fail_refresh: true,
            models: vec![],
        };
        assert_eq!(
            post_login_refresh(
                &failing_runtime,
                &policy,
                ProviderId::OpenAi,
                &make_status(CredentialState::Usable),
                None,
            )
            .await,
            RefreshResult::Failed
        );
        assert_eq!(failing_runtime.refreshes.load(Ordering::SeqCst), 1);
    }
}
