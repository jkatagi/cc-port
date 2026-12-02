use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use http::{HeaderMap, HeaderName, StatusCode};
use serde_json::{Map, Value, json};

use crate::anthropic::sse::parse_sse_events;
use crate::provider::RequestContext;
use crate::traffic::{
    MAX_SSE_CAPTURE_BYTES, MAX_STREAM_CAPTURE_EVENT_BYTES, MAX_STREAM_CAPTURE_EVENTS,
    MAX_STREAM_CAPTURE_FRAME_BYTES,
};

use super::client::{CodexError, CodexHttpClient};
use super::translate::model_allowlist::{full_lane_web_search_model, service_tier_for_model};

pub struct CodexNativeBackend {
    client: Arc<CodexHttpClient>,
}

impl CodexNativeBackend {
    pub(crate) fn with_client(client: Arc<CodexHttpClient>) -> Self {
        Self { client }
    }
    pub async fn handle(
        &self,
        mut body: Value,
        ctx: RequestContext,
        entry: &crate::ModelEntry,
    ) -> Response {
        let resolved = match shape_native_request(&mut body, entry) {
            Ok(resolved) => resolved,
            Err(response) => return response,
        };
        if let Some(monitor) = ctx.monitor.as_ref() {
            monitor.model_resolved(&ctx.req_id, &resolved.model);
            monitor.upstream_started(&ctx.req_id);
        }

        let upstream = match self
            .client
            .post_native_responses(&body, &ctx, resolved.use_responses_lite, resolved.stream)
            .await
        {
            Ok(response) => response,
            Err(error) => return local_codex_error(error),
        };

        passthrough_response(upstream, ctx, self.client.body_idle_timeout_ms())
    }
}

struct NativeResolved {
    model: String,
    use_responses_lite: bool,
    stream: bool,
}

#[allow(clippy::result_large_err)]
fn shape_native_request(
    body: &mut Value,
    entry: &crate::ModelEntry,
) -> Result<NativeResolved, Response> {
    let object = body.as_object_mut().ok_or_else(|| {
        openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "Request body must be a JSON object",
            None,
            None,
        )
    })?;
    let super::translate::model_allowlist::ResolvedModel {
        mut model,
        service_tier,
    } = super::selected_model(entry);

    let hosted_web_search = has_native_hosted_web_search(object);
    if hosted_web_search {
        model = full_lane_web_search_model(&model).to_string();
    }
    object.insert("model".to_string(), Value::String(model.clone()));
    if let Some(tier) = service_tier
        && !object.contains_key("service_tier")
    {
        object.insert(
            "service_tier".to_string(),
            json!(service_tier_for_model(&model, tier)),
        );
    }

    Ok(NativeResolved {
        use_responses_lite: entry.lane == crate::ModelLane::CodexResponsesLite
            && !hosted_web_search,
        model,
        stream: object
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn has_native_hosted_web_search(object: &Map<String, Value>) -> bool {
    object
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| {
            tools.iter().any(|tool| {
                matches!(
                    tool.get("type").and_then(Value::as_str),
                    Some("web_search" | "web_search_preview")
                )
            })
        })
}

fn local_codex_error(error: CodexError) -> Response {
    let status = match error.status {
        401 => StatusCode::UNAUTHORIZED,
        403 => StatusCode::FORBIDDEN,
        429 => StatusCode::TOO_MANY_REQUESTS,
        400..=599 => StatusCode::from_u16(error.status).unwrap_or(StatusCode::BAD_GATEWAY),
        _ => StatusCode::BAD_GATEWAY,
    };
    let kind = match status {
        StatusCode::UNAUTHORIZED => "authentication_error",
        StatusCode::FORBIDDEN => "permission_error",
        StatusCode::TOO_MANY_REQUESTS => "rate_limit_error",
        _ => "api_error",
    };
    let message = error.detail.as_deref().unwrap_or(&error.message);
    let response = openai_error(status, kind, message, None, None);
    if let Some(retry_after) = error.retry_after
        && let Ok(value) = http::HeaderValue::from_str(&retry_after)
    {
        let (mut parts, body) = response.into_parts();
        parts.headers.insert(http::header::RETRY_AFTER, value);
        return Response::from_parts(parts, body);
    }
    response
}

pub fn openai_error(
    status: StatusCode,
    kind: &str,
    message: impl Into<String>,
    param: Option<&str>,
    code: Option<&str>,
) -> Response {
    (
        status,
        axum::Json(json!({
            "error": {
                "message": message.into(),
                "type": kind,
                "param": param,
                "code": code,
            }
        })),
    )
        .into_response()
}

#[derive(Clone, Default)]
pub struct NativeResponseOutcome {
    failure: Arc<Mutex<Option<String>>>,
}

impl NativeResponseOutcome {
    pub fn failure(&self) -> Option<String> {
        self.failure.lock().ok().and_then(|failure| failure.clone())
    }

    pub(crate) fn fail(&self, message: String) {
        if let Ok(mut failure) = self.failure.lock()
            && failure.is_none()
        {
            *failure = Some(message);
        }
    }
}

fn passthrough_response(
    upstream: reqwest::Response,
    ctx: RequestContext,
    body_idle_timeout_ms: u64,
) -> Response {
    let status = upstream.status();
    let headers = passthrough_headers(upstream.headers());
    let is_sse = upstream
        .headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"));
    let outcome = NativeResponseOutcome::default();
    let observer = NativeResponseObserver::new(ctx, is_sse, outcome.clone());
    let state = Some(NativeBodyState {
        stream: Box::pin(upstream.bytes_stream()),
        observer,
        body_idle_timeout_ms,
    });
    let stream = futures_util::stream::unfold(state, |state| async move {
        let mut state = state?;
        match tokio::time::timeout(
            Duration::from_millis(state.body_idle_timeout_ms),
            state.stream.next(),
        )
        .await
        {
            Ok(Some(Ok(chunk))) => {
                state.observer.observe(&chunk);
                Some((Ok::<Bytes, io::Error>(chunk), Some(state)))
            }
            Ok(Some(Err(error))) => {
                let message = format!("Native Responses body read failed: {error}");
                state.observer.finish("read_error");
                Some((Err(io::Error::other(message)), None))
            }
            Ok(None) => {
                state.observer.finish("complete");
                None
            }
            Err(_) => {
                let message = format!(
                    "Timed out waiting {}ms for the next Codex response body chunk",
                    state.body_idle_timeout_ms
                );
                state.observer.finish("idle_timeout");
                Some((Err(io::Error::new(io::ErrorKind::TimedOut, message)), None))
            }
        }
    });

    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response.extensions_mut().insert(outcome);
    response
}

fn passthrough_headers(upstream: &HeaderMap) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in upstream {
        if native_response_header_allowed(name) {
            headers.append(name.clone(), value.clone());
        }
    }
    headers
}

fn native_response_header_allowed(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "content-type"
            | "cache-control"
            | "retry-after"
            | "x-request-id"
            | "openai-processing-ms"
            | "openai-version"
    ) || name.as_str().starts_with("x-ratelimit-")
}

type UpstreamByteStream =
    Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static>>;

struct NativeBodyState {
    stream: UpstreamByteStream,
    observer: NativeResponseObserver,
    body_idle_timeout_ms: u64,
}

struct NativeResponseObserver {
    ctx: RequestContext,
    is_sse: bool,
    generation_started: bool,
    raw: Vec<u8>,
    raw_truncated: u64,
    pending: Vec<u8>,
    pending_scan: usize,
    discarding_oversized_frame: bool,
    pending_truncated: bool,
    captured_events: Vec<Value>,
    captured_event_bytes: usize,
    captured_events_truncated: u64,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    outcome: NativeResponseOutcome,
    finished: bool,
}

impl NativeResponseObserver {
    fn new(ctx: RequestContext, is_sse: bool, outcome: NativeResponseOutcome) -> Self {
        Self {
            ctx,
            is_sse,
            generation_started: false,
            raw: Vec::with_capacity(64 * 1024),
            raw_truncated: 0,
            pending: Vec::new(),
            pending_scan: 0,
            discarding_oversized_frame: false,
            pending_truncated: false,
            captured_events: Vec::new(),
            captured_event_bytes: 0,
            captured_events_truncated: 0,
            input_tokens: None,
            output_tokens: None,
            outcome,
            finished: false,
        }
    }

    fn observe(&mut self, chunk: &[u8]) {
        if !chunk.is_empty() && !self.generation_started {
            if let Some(monitor) = self.ctx.monitor.as_ref() {
                monitor.generation_started(&self.ctx.req_id);
            }
            self.generation_started = true;
        }
        self.capture_raw(chunk);

        let events = if self.is_sse {
            self.pending.extend_from_slice(chunk);
            self.drain_sse_events()
        } else {
            0
        };
        if let Some(monitor) = self.ctx.monitor.as_ref() {
            monitor.stream_progress(
                &self.ctx.req_id,
                chunk.len() as u64,
                events,
                self.input_tokens,
                self.output_tokens,
            );
        }
    }

    fn capture_raw(&mut self, chunk: &[u8]) {
        let remaining = MAX_SSE_CAPTURE_BYTES.saturating_sub(self.raw.len());
        let captured = remaining.min(chunk.len());
        self.raw.extend_from_slice(&chunk[..captured]);
        if captured < chunk.len() {
            self.raw_truncated = self
                .raw_truncated
                .saturating_add((chunk.len() - captured) as u64);
        }
    }

    fn drain_sse_events(&mut self) -> u64 {
        if self.discarding_oversized_frame {
            let Some((end, separator_len)) = find_sse_boundary(&self.pending) else {
                retain_boundary_prefix(&mut self.pending);
                return 0;
            };
            self.pending.drain(..end + separator_len);
            self.discarding_oversized_frame = false;
            self.pending_scan = 0;
        }

        let mut consumed = 0;
        let mut parsed = Vec::new();
        while let Some((relative_end, separator_len)) =
            find_sse_boundary_from(&self.pending, self.pending_scan)
        {
            let end = relative_end + separator_len;
            parsed.extend(parse_sse_events(&self.pending[consumed..end]));
            consumed = end;
            self.pending_scan = consumed;
        }
        if consumed > 0 {
            self.pending.drain(..consumed);
            self.pending_scan = 0;
        } else {
            self.pending_scan = self.pending.len().saturating_sub(3);
        }

        let mut count = 0_u64;
        for event in parsed {
            count += 1;
            if event.data == "[DONE]" {
                continue;
            }
            match serde_json::from_str::<Value>(&event.data) {
                Ok(value) => self.record_event(event.event.as_deref(), value),
                Err(_) => self.capture_event(json!({
                    "event": event.event,
                    "unparseable": true,
                    "bytes": event.data.len(),
                })),
            }
        }

        if self.pending.len() > MAX_STREAM_CAPTURE_FRAME_BYTES {
            self.pending_truncated = true;
            self.discarding_oversized_frame = true;
            retain_boundary_prefix(&mut self.pending);
            self.pending_scan = 0;
        }
        count
    }

    fn record_event(&mut self, event: Option<&str>, value: Value) {
        self.update_usage(&value);
        self.update_outcome(&value);
        let mut captured = value;
        if let Some(event) = event
            && let Some(object) = captured.as_object_mut()
        {
            object
                .entry("_sse_event")
                .or_insert_with(|| Value::String(event.to_string()));
        }
        self.capture_event(captured);
    }

    fn capture_event(&mut self, value: Value) {
        if self.ctx.traffic.is_none() {
            return;
        }
        let bytes = serde_json::to_vec(&value).map_or(0, |value| value.len());
        if self.captured_events.len() < MAX_STREAM_CAPTURE_EVENTS
            && self.captured_event_bytes.saturating_add(bytes) <= MAX_STREAM_CAPTURE_EVENT_BYTES
        {
            self.captured_event_bytes += bytes;
            self.captured_events.push(value);
        } else {
            self.captured_events_truncated = self.captured_events_truncated.saturating_add(1);
        }
    }

    fn update_outcome(&self, value: &Value) {
        let event_type = value.get("type").and_then(Value::as_str);
        let has_error = value.get("error").is_some_and(|error| !error.is_null());
        let failed_status = value.get("status").and_then(Value::as_str) == Some("failed");
        if matches!(
            event_type,
            Some("response.failed" | "response.error" | "error")
        ) || has_error
            || failed_status
        {
            let message = value
                .pointer("/response/error/message")
                .or_else(|| value.pointer("/error/message"))
                .or_else(|| value.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("Native Responses stream failed");
            self.outcome.fail(message.to_string());
        }
    }

    fn update_usage(&mut self, value: &Value) {
        let usage = value
            .pointer("/response/usage")
            .or_else(|| value.get("usage"));
        if let Some(usage) = usage {
            self.input_tokens = usage
                .get("input_tokens")
                .and_then(Value::as_u64)
                .or(self.input_tokens);
            self.output_tokens = usage
                .get("output_tokens")
                .and_then(Value::as_u64)
                .or(self.output_tokens);
        }
    }

    fn finish(&mut self, outcome: &str) {
        if self.finished {
            return;
        }
        self.finished = true;
        if !self.is_sse
            && let Ok(value) = serde_json::from_slice::<Value>(&self.raw)
        {
            self.update_usage(&value);
            self.update_outcome(&value);
            self.capture_event(value);
            if let Some(monitor) = self.ctx.monitor.as_ref() {
                monitor.usage_updated(&self.ctx.req_id, self.input_tokens, self.output_tokens);
            }
        }
        self.write_capture(outcome);
    }

    fn write_capture(&self, outcome: &str) {
        let Some(traffic) = self.ctx.traffic.as_deref() else {
            return;
        };
        if !self.raw.is_empty() {
            traffic.write_bytes(
                if self.is_sse {
                    "032-upstream-response-body.sse"
                } else {
                    "032-upstream-response-body.json"
                },
                &self.raw,
            );
        }
        for event in &self.captured_events {
            traffic.write_json_event("040-upstream-event", event);
        }
        traffic.write_json(
            "033-native-response-capture",
            &json!({
                "outcome": outcome,
                "capturedBytes": self.raw.len(),
                "truncatedBytes": self.raw_truncated,
                "pendingFrameTruncated": self.pending_truncated,
                "capturedEvents": self.captured_events.len(),
                "capturedEventBytes": self.captured_event_bytes,
                "truncatedEvents": self.captured_events_truncated,
                "inputTokens": self.input_tokens,
                "outputTokens": self.output_tokens,
            }),
        );
    }
}

impl Drop for NativeResponseObserver {
    fn drop(&mut self) {
        if !self.finished {
            self.finish("downstream_cancelled");
        }
    }
}

fn find_sse_boundary(bytes: &[u8]) -> Option<(usize, usize)> {
    find_sse_boundary_from(bytes, 0)
}

fn find_sse_boundary_from(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    for index in start.min(bytes.len())..bytes.len() {
        if bytes[index..].starts_with(b"\r\n\r\n") {
            return Some((index, 4));
        }
        if bytes[index..].starts_with(b"\n\n") || bytes[index..].starts_with(b"\r\r") {
            return Some((index, 2));
        }
    }
    None
}

fn retain_boundary_prefix(bytes: &mut Vec<u8>) {
    let keep = bytes.len().min(3);
    if bytes.len() > keep {
        bytes.drain(..bytes.len() - keep);
    }
}
