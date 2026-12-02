use std::{
    fmt,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    time::Duration,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use secrecy::{ExposeSecret, SecretString};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::{CredentialBinding, ProfileRoutingPolicy, ProxyError};

pub const INGRESS_HEADER: &str = "x-ccport-key";
pub const PRODUCT: &str = "ccport-proxy";
pub const API_VERSION: u16 = 1;
pub const DEFAULT_LISTEN_ADDR: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

#[derive(Clone, Debug)]
pub struct StatePaths {
    pub state_dir: PathBuf,
    pub diagnostics_dir: PathBuf,
    pub codex_models_cache: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CodexTransport {
    Http,
    WebSocket,
    #[default]
    Auto,
}

impl CodexTransport {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::WebSocket => "websocket",
            Self::Auto => "auto",
        }
    }
}

/// Explicit options for Codex only. The caller is responsible for resolving environment variables.
#[derive(Clone, Copy, Debug)]
pub struct CodexFeatures {
    pub transport: CodexTransport,
    pub full_lane: bool,
    pub continuation: bool,
    pub server_compaction: bool,
    pub request_compression: bool,
}

impl Default for CodexFeatures {
    fn default() -> Self {
        Self {
            transport: CodexTransport::Auto,
            full_lane: false,
            continuation: true,
            server_compaction: false,
            request_compression: false,
        }
    }
}

// Referenced by the upstream compatibility adapter. Do not read environment variables or home settings implicitly.
pub(crate) fn codex_model() -> Option<String> {
    None
}
pub(crate) fn codex_effort() -> Option<String> {
    None
}
pub(crate) fn codex_service_tier() -> Option<String> {
    None
}
pub(crate) fn codex_reasoning_summary() -> Option<String> {
    None
}
pub(crate) fn codex_originator(value: &str) -> String {
    value.to_owned()
}
pub(crate) fn codex_user_agent(value: &str) -> String {
    value.to_owned()
}

#[derive(Clone, Debug)]
pub struct CodexRuntimeOptions {
    pub max_concurrent: usize,
    pub protocol_version: String,
    pub remote_discovery: bool,
}

impl Default for CodexRuntimeOptions {
    fn default() -> Self {
        Self {
            max_concurrent: 8,
            protocol_version: "0.173.0".into(),
            remote_discovery: true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DiagnosticsPolicy {
    pub detailed_dumps: bool,
    pub max_dump_bytes: usize,
    pub max_files: usize,
    pub retention: Duration,
}

impl Default for DiagnosticsPolicy {
    fn default() -> Self {
        Self {
            detailed_dumps: false,
            max_dump_bytes: 64 * 1024,
            max_files: 100,
            retention: Duration::from_secs(7 * 24 * 60 * 60),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    pub paths: StatePaths,
    pub credentials: Vec<CredentialBinding>,
    pub codex: CodexRuntimeOptions,
    pub diagnostics: DiagnosticsPolicy,
}

impl RuntimeConfig {
    pub fn new(paths: StatePaths) -> Self {
        Self {
            paths,
            credentials: Vec::new(),
            codex: CodexRuntimeOptions::default(),
            diagnostics: DiagnosticsPolicy::default(),
        }
    }

    pub fn validate(&self) -> Result<(), ProxyError> {
        if !self.paths.state_dir.is_absolute()
            || !self.paths.diagnostics_dir.is_absolute()
            || self
                .paths
                .codex_models_cache
                .as_ref()
                .is_some_and(|p| !p.is_absolute())
        {
            return Err(ProxyError::InvalidConfiguration("relative_state_path"));
        }
        if self.codex.max_concurrent > tokio::sync::Semaphore::MAX_PERMITS {
            return Err(ProxyError::InvalidConfiguration(
                "codex_concurrency_too_large",
            ));
        }
        let pin = &self.codex.protocol_version;
        if pin.split('.').count() != 3
            || pin.split('.').any(|part| {
                part.is_empty() || part.len() > 5 || !part.bytes().all(|byte| byte.is_ascii_digit())
            })
        {
            return Err(ProxyError::InvalidConfiguration(
                "invalid_codex_protocol_version",
            ));
        }
        if self.diagnostics.max_dump_bytes == 0
            || self.diagnostics.max_files == 0
            || self.diagnostics.retention.is_zero()
        {
            return Err(ProxyError::InvalidConfiguration(
                "invalid_diagnostics_limit",
            ));
        }
        let mut profiles = std::collections::BTreeSet::new();
        for entry in &self.credentials {
            if !profiles.insert(&entry.profile) {
                return Err(ProxyError::InvalidConfiguration(
                    "duplicate_credential_profile",
                ));
            }
            entry.source.validate(entry.provider)?;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum ListenSpec {
    Address(SocketAddr),
    Listener(TcpListener),
}

impl Default for ListenSpec {
    fn default() -> Self {
        Self::Address(DEFAULT_LISTEN_ADDR)
    }
}

impl ListenSpec {
    pub fn validate(&self) -> Result<(), ProxyError> {
        let addr = match self {
            Self::Address(addr) => *addr,
            Self::Listener(listener) => listener
                .local_addr()
                .map_err(|_| ProxyError::InvalidConfiguration("invalid_listener_address"))?,
        };
        if addr.ip() != Ipv4Addr::LOCALHOST {
            return Err(ProxyError::InvalidConfiguration(
                "listener_must_be_ipv4_loopback",
            ));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct IngressKey(SecretString);

impl IngressKey {
    pub fn generate() -> Result<Self, ProxyError> {
        let mut bytes = secrecy::SecretBox::new(Box::new([0u8; 32]));
        getrandom::fill(secrecy::ExposeSecretMut::expose_secret_mut(&mut bytes))
            .map_err(|_| ProxyError::EntropyUnavailable)?;
        Ok(Self(SecretString::from(
            URL_SAFE_NO_PAD.encode(bytes.expose_secret()),
        )))
    }

    /// Use only for explicitly configured child environments, such as `ANTHROPIC_CUSTOM_HEADERS`.
    pub fn expose_secret(&self) -> &str {
        self.0.expose_secret()
    }
}

impl fmt::Debug for IngressKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(Debug)]
pub struct ProxyConfig {
    pub bind: ListenSpec,
    pub ingress: IngressKey,
    pub routing: ProfileRoutingPolicy,
}

impl ProxyConfig {
    pub fn new(routing: ProfileRoutingPolicy, ingress: IngressKey) -> Self {
        Self {
            bind: ListenSpec::default(),
            ingress,
            routing,
        }
    }
}

#[derive(Clone, Default)]
pub struct ShutdownSignal(CancellationToken);

impl ShutdownSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }

    pub async fn cancelled(&self) {
        self.0.cancelled().await;
    }
}
