use std::{
    fmt,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use tokio::task::JoinHandle;

use crate::{CatalogSnapshot, CredentialStatus, ProfileRoutingPolicy, ProviderId, PublicModelId};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstanceId(pub(crate) String);

impl InstanceId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HealthState {
    Ready,
    Draining,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[non_exhaustive]
pub enum ProxyCapability {
    Messages,
    CountTokens,
    CatalogV1,
    Responses,
    ChatCompletions,
}

impl ProxyCapability {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Messages => "messages",
            Self::CountTokens => "count_tokens",
            Self::CatalogV1 => "catalog_v1",
            Self::Responses => "responses",
            Self::ChatCompletions => "chat_completions",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HealthInfo {
    pub product: &'static str,
    pub api_version: u16,
    pub version: &'static str,
    pub instance_id: InstanceId,
    pub state: HealthState,
    pub capabilities: std::collections::BTreeSet<ProxyCapability>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiagnosticSeverity {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiagnosticEntry {
    pub code: &'static str,
    pub severity: DiagnosticSeverity,
    pub provider: Option<ProviderId>,
    pub model: Option<PublicModelId>,
}

#[derive(Clone, Debug)]
pub struct DiagnosticReport {
    pub issues: Vec<DiagnosticEntry>,
    pub credentials: Vec<CredentialStatus>,
    pub catalog: Option<std::sync::Arc<CatalogSnapshot>>,
    pub glm_capability_table_version: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct ProbeRequest {
    pub routing: ProfileRoutingPolicy,
    pub provider: ProviderId,
    pub model: Option<PublicModelId>,
    pub explicitly_authorized: bool,
    pub timeout: Duration,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ProbeOutcome {
    Available,
    Blocked,
    Unsupported,
    Skipped,
    AuthenticationRequired,
    RateLimited,
    Unreachable,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbeReport {
    pub provider: ProviderId,
    pub model: Option<PublicModelId>,
    pub outcome: ProbeOutcome,
    pub code: &'static str,
}

/// Failure stages allowed in diagnostics. Arbitrary strings are not accepted.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureStage {
    Preflight,
    Http,
    PreSse,
    PostSse,
}

/// A record containing only approved metadata from typed failures.
#[derive(Clone, Debug)]
pub struct FailureEvent {
    pub request_id: Option<String>,
    pub provider: ProviderId,
    pub model: Option<PublicModelId>,
    pub stage: FailureStage,
    pub http_status: Option<u16>,
    pub failure_code: &'static str,
    pub duration: Duration,
    pub request_bytes: Option<u64>,
    pub response_bytes: Option<u64>,
}

/// A metadata-only diagnostic writer for failures. It has no API that accepts raw requests or bodies.
#[derive(Clone, Debug)]
pub struct Diagnostics {
    path: PathBuf,
    policy: crate::DiagnosticsPolicy,
}

impl Diagnostics {
    /// Create the writer without performing file I/O.
    pub fn new(path: impl Into<PathBuf>, policy: crate::DiagnosticsPolicy) -> Self {
        Self {
            path: path.into(),
            policy,
        }
    }

    /// Save limited metadata on a blocking worker, separate from the request's response path.
    pub fn record(&self, event: FailureEvent) -> JoinHandle<std::io::Result<()>> {
        let path = self.path.clone();
        let limit = self.policy.max_dump_bytes.min(64 * 1024);
        let max_files = self.policy.max_files.min(100);
        let retention = self
            .policy
            .retention
            .min(Duration::from_secs(7 * 24 * 60 * 60));
        tokio::task::spawn_blocking(move || {
            write_failure_event(&path, event, limit, max_files, retention)
        })
    }
}

#[derive(Serialize)]
struct SafeFailureRecord<'a> {
    schema_version: u8,
    timestamp_unix_ms: u128,
    request_id: Option<&'a str>,
    provider: &'static str,
    model: Option<&'a str>,
    stage: FailureStage,
    http_status: Option<u16>,
    failure_code: &'static str,
    duration_ms: u64,
    request_bytes: Option<u64>,
    response_bytes: Option<u64>,
}

fn write_failure_event(
    path: &std::path::Path,
    event: FailureEvent,
    max_bytes: usize,
    max_files: usize,
    retention: Duration,
) -> std::io::Result<()> {
    use std::fs::{self, OpenOptions};
    use std::io::Write;

    #[cfg(unix)]
    use std::os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    };

    let mut directory = fs::DirBuilder::new();
    directory.recursive(true);
    #[cfg(unix)]
    directory.mode(0o700);
    directory.create(path)?;
    #[cfg(unix)]
    let _guard = {
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(path)?;
        let metadata = directory.metadata()?;
        // Validate ownership and permissions without changing them, and prevent replacement or deletion races.
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Diagnostics directory permissions are unsafe",
            ));
        }
        if unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        directory
    };
    #[cfg(not(unix))]
    let _guard = {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().map_err(std::io::Error::other)?
    };

    let now = SystemTime::now();
    let stamp = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let safe_id = event.request_id.as_deref().filter(|id| {
        !id.is_empty()
            && id.len() <= 80
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    });
    let record = SafeFailureRecord {
        schema_version: 1,
        timestamp_unix_ms: stamp,
        request_id: safe_id,
        provider: event.provider.as_str(),
        model: event.model.as_ref().map(PublicModelId::as_str),
        stage: event.stage,
        http_status: event.http_status,
        failure_code: safe_failure_code(event.failure_code),
        duration_ms: event.duration.as_millis().min(u64::MAX as u128) as u64,
        request_bytes: event.request_bytes,
        response_bytes: event.response_bytes,
    };
    let mut bytes = serde_json::to_vec(&record).map_err(std::io::Error::other)?;
    if bytes.len() >= max_bytes {
        return Ok(());
    }
    bytes.push(b'\n');
    enforce_diagnostic_bounds(path, now, retention, max_files.saturating_sub(1))?;

    let nonce = DIAGNOSTIC_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let file_path = path.join(format!(
        "failure-{stamp}-{}-{nonce}.json",
        std::process::id()
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(file_path)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    Ok(())
}

static DIAGNOSTIC_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn safe_failure_code(code: &'static str) -> &'static str {
    match code {
        "request_too_large"
        | "response_too_large"
        | "context_overflow"
        | "invalid_request"
        | "model_not_found"
        | "authentication_error"
        | "permission_error"
        | "plan_unavailable"
        | "rate_limit_error"
        | "overloaded_error"
        | "timeout"
        | "upstream_transport"
        | "upstream_protocol"
        | "upstream_unavailable"
        | "unsupported_capability"
        | "output_limit" => code,
        _ => "provider_failure",
    }
}

fn enforce_diagnostic_bounds(
    path: &std::path::Path,
    now: SystemTime,
    retention: Duration,
    max_files: usize,
) -> std::io::Result<()> {
    let mut files = std::fs::read_dir(path)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            let name = entry.file_name();
            let name = name
                .to_str()?
                .strip_prefix("failure-")?
                .strip_suffix(".json")?;
            if !metadata.is_file()
                || name.is_empty()
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b'-')
            {
                return None;
            }
            Some((entry.path(), metadata.modified().unwrap_or(UNIX_EPOCH)))
        })
        .collect::<Vec<_>>();
    files.sort_by_key(|(_, modified)| *modified);
    let cutoff = now.checked_sub(retention).unwrap_or(UNIX_EPOCH);
    let remove_count = files.len().saturating_sub(max_files);
    for (index, (file, modified)) in files.into_iter().enumerate() {
        if modified < cutoff || index < remove_count {
            std::fs::remove_file(file)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod diagnostics_writer_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn writes_private_metadata_only_file() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("diagnostics");
        let diagnostics = Diagnostics::new(&dir, crate::DiagnosticsPolicy::default());
        diagnostics
            .record(FailureEvent {
                request_id: Some("req-1".into()),
                provider: ProviderId::Claude,
                model: Some(PublicModelId::new("claude-test").unwrap()),
                stage: FailureStage::Http,
                http_status: Some(500),
                failure_code: "overloaded_error",
                duration: Duration::from_millis(12),
                request_bytes: Some(12),
                response_bytes: Some(20),
            })
            .await
            .unwrap()
            .unwrap();
        let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap();
        let data = std::fs::read_to_string(file.path()).unwrap();
        assert!(data.contains("overloaded_error"));
        assert!(!data.contains("prompt"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(file.path()).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
