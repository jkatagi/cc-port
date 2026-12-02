use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::State,
    http::{HeaderMap, HeaderName, Method, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::any,
};
use serde_json::json;
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::{ExitStatus, HealthInfo, HealthState, IngressKey, ProxyError};

const MAX_REQUEST_BYTES: usize = crate::anthropic::MAX_ANTHROPIC_REQUEST_BYTES;
const INGRESS_HEADER: HeaderName = HeaderName::from_static("x-ccport-key");

/// `cancel` is monitored while handling requests and streaming responses; cancellation stops upstream work.
#[async_trait::async_trait]
pub(crate) trait Dispatch: Send + Sync {
    async fn drained(&self) {}
    async fn handle(
        &self,
        path: &str,
        query: Option<&str>,
        headers: HeaderMap,
        body: Bytes,
        cancel: CancellationToken,
    ) -> Response;
}

#[derive(Clone)]
struct AppState {
    ingress: Arc<IngressKey>,
    port: u16,
    health: Arc<std::sync::RwLock<HealthInfo>>,
    draining: Arc<AtomicBool>,
    forced: CancellationToken,
    openai_surface: bool,
    dispatch: Arc<dyn Dispatch>,
}

pub struct ServerHandle {
    health: Arc<std::sync::RwLock<HealthInfo>>,
    draining: Arc<AtomicBool>,
    shutdown_signal: CancellationToken,
    grace: Arc<OnceLock<Duration>>,
    forced: CancellationToken,
    task: Option<JoinHandle<Result<ExitStatus, ProxyError>>>,
    completion: Option<Result<ExitStatus, ()>>,
}

impl ServerHandle {
    pub fn request_shutdown(&self) {
        self.begin_shutdown(Duration::from_secs(5));
    }

    fn begin_shutdown(&self, grace: Duration) {
        self.grace.get_or_init(|| grace);
        begin_draining(&self.health, &self.draining);
        self.shutdown_signal.cancel();
    }

    pub fn health(&self) -> HealthInfo {
        read_health(&self.health)
    }

    pub async fn wait(&mut self) -> Result<ExitStatus, ProxyError> {
        self.join().await
    }

    pub async fn shutdown(&mut self, grace: Duration) -> Result<ExitStatus, ProxyError> {
        self.begin_shutdown(grace);
        match tokio::time::timeout(grace, self.join()).await {
            Ok(result) => result,
            Err(_) => {
                self.forced.cancel();
                self.join().await
            }
        }
    }

    async fn join(&mut self) -> Result<ExitStatus, ProxyError> {
        if let Some(result) = self.completion {
            return result.map_err(|_| ProxyError::ServerFailure);
        }
        let joined = match self.task.as_mut() {
            Some(task) => task.await,
            None => return Ok(ExitStatus { forced: false }),
        };
        self.task = None;
        let result = match joined {
            Ok(Ok(status)) => Ok(status),
            Ok(Err(_)) | Err(_) => Err(()),
        };
        self.completion = Some(result);
        result.map_err(|_| ProxyError::ServerFailure)
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.request_shutdown();
        self.forced.cancel();
    }
}

/// Starts a local-only HTTP server using a bound listener.
/// `start` returns after spawning the server task; it does not wait for the listener to become ready.
pub fn start(
    listener: TcpListener,
    ingress: IngressKey,
    health: HealthInfo,
    openai_surface: bool,
    dispatch: Arc<dyn Dispatch>,
) -> Result<ServerHandle, ProxyError> {
    let port = listener
        .local_addr()
        .map_err(|_| ProxyError::ListenerFailure)?
        .port();
    let draining = Arc::new(AtomicBool::new(health.state == HealthState::Draining));
    let health = Arc::new(std::sync::RwLock::new(health));
    let shutdown_signal = CancellationToken::new();
    let forced = CancellationToken::new();
    let grace = Arc::new(OnceLock::new());
    let state = AppState {
        ingress: Arc::new(ingress),
        port,
        health: Arc::clone(&health),
        draining: Arc::clone(&draining),
        forced: forced.clone(),
        openai_surface,
        dispatch: dispatch.clone(),
    };
    let app = Router::new()
        .fallback(any(handle_request))
        .with_state(state);
    let task_shutdown = shutdown_signal.clone();
    let task_forced = forced.clone();
    let task_grace = grace.clone();
    let task = tokio::spawn(async move {
        let run = async {
            let result = axum::serve(listener, app)
                .with_graceful_shutdown(task_shutdown.clone().cancelled_owned())
                .await;
            dispatch.drained().await;
            result
        };
        let deadline = async {
            task_shutdown.cancelled().await;
            tokio::time::sleep(
                *task_grace
                    .get()
                    .expect("Set the shutdown deadline before starting the task"),
            )
            .await;
        };
        tokio::pin!(run);
        let result = tokio::select! {
            result = &mut run => result,
            _ = deadline => {
                task_forced.cancel();
                run.await
            }
        };
        result
            .map(|_| ExitStatus {
                forced: task_forced.is_cancelled(),
            })
            .map_err(|_| ProxyError::ServerFailure)
    });

    Ok(ServerHandle {
        health,
        draining,
        shutdown_signal,
        grace,
        forced,
        task: Some(task),
        completion: None,
    })
}

async fn handle_request(State(state): State<AppState>, request: Request<Body>) -> Response {
    if !valid_host(request.headers(), state.port) || request.headers().contains_key("origin") {
        return StatusCode::BAD_REQUEST.into_response();
    }

    let path = request.uri().path().to_owned();
    if path == "/health" || path == "/healthz" {
        return if request.method() == Method::GET {
            health_response(&state)
        } else {
            StatusCode::METHOD_NOT_ALLOWED.into_response()
        };
    }

    if !valid_ingress(request.headers(), state.ingress.expose_secret().as_bytes()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    let expected_method = match path.as_str() {
        "/v1/models" => Method::GET,
        "/v1/messages" | "/v1/messages/count_tokens" => Method::POST,
        "/v1/chat/completions" | "/v1/responses" if state.openai_surface => Method::POST,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    if request.method() != expected_method {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }

    let too_large = || {
        crate::gateway::failure_response(
            crate::compat::errors::ProviderFailure::InboundTooLarge,
            matches!(path.as_str(), "/v1/responses" | "/v1/chat/completions"),
        )
    };
    let content_length = match request_content_length(request.headers()) {
        Ok(length) => length,
        Err(()) => return StatusCode::BAD_REQUEST.into_response(),
    };
    if content_length.is_some_and(|length| length > MAX_REQUEST_BYTES as u64) {
        return too_large();
    }

    let (mut parts, body) = request.into_parts();
    parts.headers.remove(&INGRESS_HEADER);
    let body = tokio::select! {
        result = to_bytes(body, MAX_REQUEST_BYTES) => match result {
            Ok(body) => body,
            Err(_) => return too_large(),
        },
        _ = state.forced.cancelled() => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if state.draining.load(Ordering::Acquire) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }

    let cancel = state.forced.child_token();
    let dispatched = state
        .dispatch
        .handle(&path, parts.uri.query(), parts.headers, body, cancel);
    tokio::select! {
        response = dispatched => response,
        _ = state.forced.cancelled() => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

fn health_response(state: &AppState) -> Response {
    let draining = state.draining.load(Ordering::Acquire);
    let health = read_health(&state.health);
    let body = json!({
        "product": health.product,
        "api_version": health.api_version,
        "version": health.version,
        "instance_id": health.instance_id.as_str(),
        "state": if draining { "draining" } else { "ready" },
        "capabilities": health.capabilities.iter().map(|cap| cap.as_str()).collect::<Vec<_>>(),
    });
    let status = if draining {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    (status, axum::Json(body)).into_response()
}

fn valid_host(headers: &HeaderMap, port: u16) -> bool {
    let values: Vec<_> = headers.get_all("host").iter().collect();
    if values.len() != 1 {
        return false;
    }
    let expected = format!("127.0.0.1:{port}");
    values[0].as_bytes() == expected.as_bytes()
}

fn valid_ingress(headers: &HeaderMap, expected: &[u8]) -> bool {
    let values: Vec<_> = headers.get_all(&INGRESS_HEADER).iter().collect();
    values.len() == 1 && constant_time_equal(values[0].as_bytes(), expected)
}

fn constant_time_equal(actual: &[u8], expected: &[u8]) -> bool {
    let mut difference = actual.len() ^ expected.len();
    for index in 0..expected.len() {
        difference |= usize::from(
            actual.get(index).copied().unwrap_or(0) ^ expected.get(index).copied().unwrap_or(0),
        );
    }
    difference == 0
}

fn request_content_length(headers: &HeaderMap) -> Result<Option<u64>, ()> {
    let values: Vec<_> = headers.get_all("content-length").iter().collect();
    match values.as_slice() {
        [] => Ok(None),
        [value] => value
            .to_str()
            .map_err(|_| ())?
            .parse::<u64>()
            .map(Some)
            .map_err(|_| ()),
        _ => Err(()),
    }
}

fn begin_draining(health: &std::sync::RwLock<HealthInfo>, draining: &AtomicBool) {
    draining.store(true, Ordering::Release);
    if let Ok(mut info) = health.write() {
        info.state = HealthState::Draining;
    }
}

fn read_health(health: &std::sync::RwLock<HealthInfo>) -> HealthInfo {
    health
        .read()
        .map(|info| info.clone())
        .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
}

#[cfg(test)]
mod tests;
