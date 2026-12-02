use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use ccport_proxy::{
    API_VERSION, IngressKey, ListenSpec, PRODUCT, ProfileRoutingPolicy, ProxyConfig, ProxyRuntime,
};
use serde::Serialize;
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

use crate::diagnostic::{CliError, Output, Response, Result};

const STOP_GRACE: Duration = Duration::from_secs(5);

#[derive(Serialize)]
struct InstanceMeta<'a> {
    mode: &'static str,
    profile: &'a str,
    version: &'static str,
    instance_id: &'a str,
    pid: u32,
    addr: SocketAddr,
}

struct InstanceDir(PathBuf);

impl Drop for InstanceDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn validate_bind(bind: Ipv4Addr) -> Result<()> {
    if bind != Ipv4Addr::LOCALHOST {
        return Err(CliError::invalid(
            "invalid_listener",
            "The proxy can bind only to 127.0.0.1",
        ));
    }
    Ok(())
}

pub(crate) fn validate_profile(policy: &ProfileRoutingPolicy) -> Result<()> {
    if policy.allowed.contains(&ccport_proxy::ProviderId::OpenAi) {
        return Err(CliError::invalid(
            "siwc_standalone_serve_forbidden",
            "Profiles that include Sign in with ChatGPT cannot be used with ccport serve. Use ccport launch or managed MCP delegation",
        ));
    }
    Ok(())
}

pub(crate) async fn run(
    runtime: &ProxyRuntime,
    policy: ProfileRoutingPolicy,
    state_dir: &Path,
    bind: Ipv4Addr,
    port: Option<u16>,
) -> Result<Response> {
    validate_bind(bind)?;
    validate_profile(&policy)?;
    runtime.validate_policy(&policy)?;
    let mut signals = crate::launch::supervise::Signals::new()?;
    let ingress = IngressKey::generate()?;
    let mut config = ProxyConfig::for_standalone_serve(policy.clone(), ingress.clone());
    config.bind = ListenSpec::Address(SocketAddr::new(bind.into(), port.unwrap_or(0)));
    let mut handle = tokio::select! {
        biased;
        _ = signals.next() => return Ok(Response { output: Output::Text(String::new()), exit: 0 }),
        started = runtime.start(config) => started?,
    };
    let health = handle.health();
    let addr = handle.addr();
    let instance_id = health.instance_id.as_str();
    let mut instance_guard = None;
    let outcome = async {
        tokio::select! {
            biased;
            _ = signals.next() => return Ok(()),
            ready = validate_health(addr, PRODUCT, API_VERSION, instance_id) => ready?,
        }
        ensure_private_dir(state_dir)?;
        let instances = state_dir.join("instances");
        ensure_private_dir(&instances)?;
        let instance_path = instances.join(instance_id);
        instance_guard = Some(create_instance(&instance_path)?);
        write_state(&instance_path, &policy, addr, instance_id, &ingress)?;
        eprintln!("ccport proxy listening at {addr}");
        tokio::select! {
            biased;
            _ = signals.next() => Ok(()),
            result = handle.wait() => match result {
                Ok(_) => Err(CliError::failure("proxy_stopped_early", "The proxy stopped unexpectedly")),
                Err(error) => Err(error.into()),
            },
        }
    }.await;
    let stopped = handle.shutdown(STOP_GRACE).await;
    drop(instance_guard);
    outcome?;
    stopped?;
    Ok(Response {
        output: Output::Text(format!("ccport proxy stopped at {addr}\n")),
        exit: 0,
    })
}

async fn validate_health(
    addr: SocketAddr,
    expected_product: &str,
    expected_api_version: u16,
    expected_instance_id: &str,
) -> Result<()> {
    let failure = || {
        CliError::failure(
            "proxy_identity_mismatch",
            "Could not verify the running proxy’s identity",
        )
    };
    let query = async {
        let mut stream = TcpStream::connect(addr).await?;
        let request = format!("GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await?;
        let mut bytes = Vec::new();
        stream.take(8193).read_to_end(&mut bytes).await?;
        Ok::<_, io::Error>(bytes)
    };
    let bytes = tokio::time::timeout(Duration::from_secs(2), query)
        .await
        .map_err(|_| failure())?
        .map_err(|_| failure())?;
    if bytes.len() > 8192 {
        return Err(failure());
    }
    let response = std::str::from_utf8(&bytes).map_err(|_| failure())?;
    let (headers, body) = response.split_once("\r\n\r\n").ok_or_else(failure)?;
    if !headers.starts_with("HTTP/1.1 200 ") && !headers.starts_with("HTTP/1.0 200 ") {
        return Err(failure());
    }
    let health: Value = serde_json::from_str(body).map_err(|_| failure())?;
    if health.get("product").and_then(Value::as_str) != Some(expected_product)
        || health.get("api_version").and_then(Value::as_u64)
            != Some(u64::from(expected_api_version))
        || health.get("instance_id").and_then(Value::as_str) != Some(expected_instance_id)
    {
        return Err(failure());
    }
    Ok(())
}

fn write_state(
    instance_dir: &Path,
    policy: &ProfileRoutingPolicy,
    addr: SocketAddr,
    instance_id: &str,
    ingress: &IngressKey,
) -> Result<()> {
    let meta = InstanceMeta {
        mode: "proxy",
        profile: policy.name.as_str(),
        version: env!("CARGO_PKG_VERSION"),
        instance_id,
        pid: std::process::id(),
        addr,
    };
    let json = serde_json::to_vec(&meta)
        .map_err(|_| CliError::failure("state_write_failed", "Could not write proxy state"))?;
    write_new_file(&instance_dir.join("meta.json"), &json, 0o600)?;
    write_new_file(
        &instance_dir.join("ingress.key"),
        ingress.expose_secret().as_bytes(),
        0o600,
    )
}

fn write_new_file(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    let mut file = options
        .open(path)
        .map_err(|_| CliError::failure("state_write_failed", "Could not write proxy state"))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|_| CliError::failure("state_write_failed", "Could not write proxy state"))
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    create_private_dir(path, true)?;
    let metadata = fs::symlink_metadata(path).map_err(|_| state_error())?;
    if !metadata.is_dir() || !is_private(&metadata) {
        return Err(state_error());
    }
    Ok(())
}

fn create_instance(path: &Path) -> Result<InstanceDir> {
    create_private_dir(path, false)?;
    Ok(InstanceDir(path.to_owned()))
}

fn create_private_dir(path: &Path, parents: bool) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(parents);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            CliError::failure(
                "instance_collision",
                "The proxy state directory already exists",
            )
        } else {
            state_error()
        }
    })
}

#[cfg(unix)]
fn is_private(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid only returns the effective user ID.
    meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0
}

#[cfg(not(unix))]
fn is_private(_: &fs::Metadata) -> bool {
    false
}

fn state_error() -> CliError {
    CliError::failure(
        "state_path_invalid",
        "Could not safely initialize the state directory",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ipv4_loopback_is_accepted() {
        assert!(validate_bind(Ipv4Addr::LOCALHOST).is_ok());
        assert_eq!(validate_bind(Ipv4Addr::UNSPECIFIED).unwrap_err().exit, 2);
        assert_eq!(
            validate_bind(Ipv4Addr::new(192, 168, 1, 2))
                .unwrap_err()
                .exit,
            2
        );
    }

    #[tokio::test]
    async fn health_identity_is_checked_against_expected_instance() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 256];
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut request).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 74\r\nConnection: close\r\n\r\n{\"product\":\"ccport-proxy\",\"api_version\":1,\"instance_id\":\"test-id\"}")
                .await
                .unwrap();
        });
        assert!(
            validate_health(addr, "ccport-proxy", 1, "test-id")
                .await
                .is_ok()
        );
        server.await.unwrap();
    }
}
