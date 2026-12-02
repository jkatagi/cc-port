use std::sync::Arc;

// Preserve upstream paths without connecting monitoring or raw-data capture in M1.
#[derive(Clone, Debug)]
pub(crate) struct RequestContext {
    pub req_id: String,
    pub request_checks: crate::compat::request_checks::RequestChecks,
    pub effort: crate::catalog::effort::Selection,
    pub session_id: Option<String>,
    pub credential_identity: Option<[u8; 32]>,
    pub traffic: Option<Arc<crate::traffic::TrafficCapture>>,
    pub monitor: Option<crate::monitor::MonitorHandle>,
    pub cancel: tokio_util::sync::CancellationToken,
    pub tasks: tokio_util::task::TaskTracker,
    pub budget: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
}

// Compatibility conversions beyond Codex native/chat.
#[allow(dead_code)]
pub(crate) enum GenerationBody {
    BufferedSse(bytes::Bytes),
    LiveSse(axum::body::Body),
}

pub(crate) struct Generation {
    pub body: GenerationBody,
    pub resolved_model: String,
}
