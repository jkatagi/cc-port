use std::{future::Future, time::Duration};

use tokio::process::{Child, Command};

use crate::diagnostic::{CliError, Result};

const TERMINATION_GRACE: Duration = Duration::from_secs(2);

#[cfg(unix)]
pub(crate) struct Signals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
    interactive: bool,
}

#[cfg(unix)]
impl Signals {
    pub(crate) fn new() -> Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};

        let interrupt = signal(SignalKind::interrupt()).map_err(|_| {
            CliError::failure("signal_setup_error", "Could not initialize signal handling")
        })?;
        let terminate = signal(SignalKind::terminate()).map_err(|_| {
            CliError::failure("signal_setup_error", "Could not initialize signal handling")
        })?;
        let hangup = signal(SignalKind::hangup()).map_err(|_| {
            CliError::failure("signal_setup_error", "Could not initialize signal handling")
        })?;

        // A terminal sends Ctrl-C to the foreground process group, including
        // the child. Forwarding it again would interrupt Claude twice.
        // SAFETY: Only queries the terminal descriptor and current process group.
        let interactive = unsafe {
            libc::isatty(libc::STDIN_FILENO) == 1
                && libc::tcgetpgrp(libc::STDIN_FILENO) == libc::getpgrp()
        };

        Ok(Self {
            interrupt,
            terminate,
            hangup,
            interactive,
        })
    }

    pub(crate) async fn next(&mut self) -> i32 {
        tokio::select! {
            _ = self.interrupt.recv() => libc::SIGINT,
            _ = self.terminate.recv() => libc::SIGTERM,
            _ = self.hangup.recv() => libc::SIGHUP,
        }
    }

    pub(crate) fn interactive(&self) -> bool {
        self.interactive
    }
}

#[cfg(not(unix))]
pub(crate) struct Signals;

#[cfg(not(unix))]
impl Signals {
    pub(crate) fn new() -> Result<Self> {
        Err(CliError::failure(
            "unsupported_platform",
            "Signal supervision is not supported on this platform",
        ))
    }

    pub(crate) async fn next(&mut self) -> i32 {
        std::future::pending().await
    }

    pub(crate) fn interactive(&self) -> bool {
        false
    }
}

pub(crate) async fn run(
    mut command: Command,
    signals: &mut Signals,
    proxy_exit: impl Future<Output = ()>,
) -> Result<u8> {
    command
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true);

    let mut child = command
        .spawn()
        .map_err(|_| CliError::failure("claude_start_error", "Could not start Claude Code"))?;

    supervise(&mut child, signals, proxy_exit, None).await
}

pub(crate) async fn capture(
    mut command: Command,
    signals: &mut Signals,
    proxy_exit: impl Future<Output = ()>,
    prompt: String,
) -> Result<(u8, Vec<u8>)> {
    use std::process::Stdio;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const OUTPUT_LIMIT: u64 = 1024 * 1024;
    const TIME_LIMIT: Duration = Duration::from_secs(180);
    let capture_error = || {
        CliError::failure(
            "delegation_io",
            "Could not exchange data with the delegated process",
        )
    };
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| capture_error())?;
    let mut group = ProcessGroup(child.id());
    let mut stdin = child.stdin.take().ok_or_else(capture_error)?;
    let stdout = child.stdout.take().ok_or_else(capture_error)?;
    let exchange = async move {
        let send = async move {
            let sent = stdin.write_all(prompt.as_bytes()).await;
            drop(stdin);
            match sent {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
                Err(_) => Err(capture_error()),
            }
        };
        let receive = async move {
            let mut output = Vec::new();
            stdout
                .take(OUTPUT_LIMIT + 1)
                .read_to_end(&mut output)
                .await
                .map_err(|_| capture_error())?;
            if output.len() as u64 > OUTPUT_LIMIT {
                return Err(CliError::failure(
                    "delegation_output_limit",
                    "The delegated process exceeded the output limit",
                ));
            }
            Ok(output)
        };
        let (_, output) = tokio::try_join!(send, receive)?;
        Ok::<Vec<u8>, CliError>(output)
    };
    let outcome = tokio::time::timeout(TIME_LIMIT, async {
        let exit = supervise(&mut child, signals, proxy_exit, Some(&mut group));
        tokio::pin!(exchange, exit);
        tokio::select! {
            result = &mut exit => {
                let code = result?;
                // Do not wait indefinitely if a descendant keeps the stdout pipe open.
                let captured = tokio::time::timeout(TERMINATION_GRACE, &mut exchange)
                    .await.map_err(|_| capture_error())??;
                Ok((code, captured))
            }
            result = &mut exchange => {
                let captured = result?;
                Ok((exit.await?, captured))
            }
        }
    })
    .await;
    if !matches!(&outcome, Ok(Ok(_))) {
        terminate_child(&mut child, Some(&mut group)).await;
    }
    outcome
        .map_err(|_| CliError::failure("delegation_timeout", "The delegated process timed out"))?
}

async fn supervise(
    child: &mut Child,
    signals: &mut Signals,
    proxy_exit: impl Future<Output = ()>,
    group: Option<&mut ProcessGroup>,
) -> Result<u8> {
    tokio::pin!(proxy_exit);

    loop {
        tokio::select! {
            biased;
            signal = signals.next() => {
                if group.is_none() && signal == libc::SIGINT && signals.interactive() {
                    continue;
                }
                if let Some(group) = group.as_deref() {
                    group.signal(signal);
                } else {
                    forward_signal(child, signal);
                }
                return reap_after_signal(child, group).await;
            }
            status = child.wait() => {
                if let Some(group) = group {
                    // Stop remaining group members before draining the delegated output pipes.
                    group.stop();
                }
                let status = status.map_err(|_| {
                    CliError::failure("claude_wait_error", "Could not read the Claude Code exit status")
                })?;
                return Ok(exit_code(status));
            }
            () = &mut proxy_exit => {
                terminate_child(child, group).await;
                return Err(CliError::failure(
                    "proxy_stopped_early",
                    "The proxy stopped while Claude Code was running",
                ));
            }
        }
    }
}

struct ProcessGroup(Option<u32>);

impl ProcessGroup {
    fn signal(&self, signal: i32) {
        #[cfg(unix)]
        if let Some(pgid) = self
            .0
            .and_then(|id| libc::pid_t::try_from(id).ok())
            .filter(|id| *id > 0)
        {
            // SAFETY: Send only to the new process group created by process_group(0).
            let _ = unsafe { libc::kill(-pgid, signal) };
        }
        #[cfg(not(unix))]
        let _ = signal;
    }

    fn stop(&mut self) {
        #[cfg(unix)]
        self.signal(libc::SIGKILL);
        self.0 = None;
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(unix)]
fn forward_signal(child: &Child, signal: i32) {
    if let Some(pid) = child.id() {
        // SAFETY: Signal only the spawned child, never a PID supplied by the caller.
        let _ = unsafe { libc::kill(pid as libc::pid_t, signal) };
    }
}

#[cfg(not(unix))]
fn forward_signal(_child: &Child, _signal: i32) {}

async fn reap_after_signal(child: &mut Child, group: Option<&mut ProcessGroup>) -> Result<u8> {
    let waited = tokio::time::timeout(TERMINATION_GRACE, child.wait()).await;
    if let Some(group) = group {
        // Kill members that ignored the original signal, even if the group leader exited.
        group.stop();
    }
    let status = match waited {
        Ok(Ok(status)) => Ok(status),
        Ok(Err(error)) => {
            terminate_child(child, None).await;
            Err(error)
        }
        Err(_) => {
            let _ = child.start_kill();
            child.wait().await
        }
    };
    status.map(exit_code).map_err(|_| {
        CliError::failure(
            "claude_termination_error",
            "Could not terminate Claude Code",
        )
    })
}

async fn terminate_child(child: &mut Child, group: Option<&mut ProcessGroup>) {
    if let Some(group) = group {
        group.stop();
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
}

#[cfg(unix)]
fn exit_code(status: std::process::ExitStatus) -> u8 {
    use std::os::unix::process::ExitStatusExt;

    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
        .min(u8::MAX as i32) as u8
}

#[cfg(not(unix))]
fn exit_code(status: std::process::ExitStatus) -> u8 {
    status.code().unwrap_or(1).min(u8::MAX as i32) as u8
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn returns_child_exit_code_and_reaps_child() {
        let mut signals = Signals::new().unwrap();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 23"]);
        assert_eq!(
            run(command, &mut signals, std::future::pending())
                .await
                .unwrap(),
            23
        );
    }

    #[tokio::test]
    async fn proxy_exit_fails_and_reaps_child() {
        let mut signals = Signals::new().unwrap();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exec sleep 30"]);
        let result = run(command, &mut signals, async {}).await;
        assert!(result.is_err());
    }
}
