use std::{collections::BTreeSet, time::Duration};

use axum::{
    body::{Body, Bytes},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use bytes::BytesMut;
use futures_util::{StreamExt, stream};
use secrecy::ExposeSecret;
use serde_json::{Value, json};

mod capabilities;

pub(crate) const GLM_ENDPOINT: &str = "https://api.z.ai/api/anthropic";
pub(crate) const TOOL_SEARCH_HINT: &str = "Deferred tools are available through ToolSearch. Load a deferred tool only when needed by using its exact select:<ToolName> identifier; this hint does not grant permission or execute tools.";
pub(crate) const DISABLED_TOOLS: &[&str] = &[
    "Artifact",
    "ArtifactComments",
    "ArtifactData",
    "ArtifactCheck",
];
pub(super) const TABLE_JSON: &str = include_str!("coding-plan-v1.json");

const MAX_UPSTREAM_BODY: usize = 16 * 1024 * 1024;
const MAX_SSE_FRAME: usize = 2 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) fn table_version() -> u32 {
    capabilities::version().expect("bundled GLM capability table is validated")
}

pub(crate) fn catalog_entries(
    profile: &crate::CredentialProfileId,
    availability: crate::ModelAvailability,
    allow_highspeed: bool,
) -> Result<Vec<crate::ModelEntry>, crate::ProxyError> {
    capabilities::entries(profile, availability, allow_highspeed)
}

pub(crate) struct GlmAdapter {
    endpoint: String,
    client: reqwest::Client,
}

impl GlmAdapter {
    pub(crate) fn new(endpoint: String) -> Result<Self, crate::ProxyError> {
        if endpoint != GLM_ENDPOINT && !test_endpoint(&endpoint) {
            return Err(crate::ProxyError::InvalidConfiguration(
                "invalid_glm_endpoint",
            ));
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(READ_TIMEOUT)
            .build()
            .map_err(|_| crate::ProxyError::InvalidConfiguration("glm_http_client"))?;
        Ok(Self { endpoint, client })
    }

    #[cfg(test)]
    pub(crate) async fn handle(
        &self,
        path: &str,
        model: &crate::ModelEntry,
        parsed: Value,
        credential: Option<&crate::SecretString>,
    ) -> Response {
        self.handle_checked(
            path,
            model,
            parsed,
            credential,
            crate::compat::request_checks::RequestChecks::default(),
        )
        .await
    }

    pub(crate) async fn handle_checked(
        &self,
        path: &str,
        model: &crate::ModelEntry,
        mut parsed: Value,
        credential: Option<&crate::SecretString>,
        checks: crate::compat::request_checks::RequestChecks,
    ) -> Response {
        use crate::compat::{errors::ProviderFailure, request_checks::estimate_json};
        use crate::gateway::{failure_response, has_unsupported_server_state};
        if !matches!(path, "/v1/messages" | "/v1/messages/count_tokens") {
            return client_error(StatusCode::NOT_FOUND, "unsupported_path");
        }
        if model.provider != crate::ProviderId::Glm
            || model.public_id.provider() != crate::ProviderId::Glm
            || !model.upstream_id.starts_with("glm-")
        {
            return client_error(StatusCode::BAD_REQUEST, "invalid_model");
        }
        if has_unsupported_server_state(&parsed, crate::ProviderId::Glm) {
            return failure_response(ProviderFailure::UnsupportedCapability, false);
        }
        let contains_document = |block: &Value| {
            block
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|blocks| {
                    blocks.iter().any(|part| {
                        part.get("type").and_then(Value::as_str) == Some("document")
                            || part
                                .get("content")
                                .and_then(Value::as_array)
                                .is_some_and(|sub| {
                                    sub.iter().any(|item| {
                                        item.get("type").and_then(Value::as_str) == Some("document")
                                    })
                                })
                    })
                })
        };
        if parsed
            .get("messages")
            .and_then(Value::as_array)
            .is_some_and(|messages| messages.iter().any(contains_document))
        {
            return failure_response(ProviderFailure::UnsupportedCapability, false);
        }
        if let Err(code) = prepare_message(&mut parsed, model) {
            return client_error(StatusCode::BAD_REQUEST, code);
        }
        if let Err(failure) = checks.fit_serialized(&mut parsed, MAX_UPSTREAM_BODY) {
            return failure_response(failure, false);
        }
        if checks.needs_context()
            && let Err(failure) = checks.context(
                estimate_json(&parsed),
                parsed.get("max_tokens").and_then(Value::as_u64),
            )
        {
            return failure_response(failure, false);
        }
        if path == "/v1/messages/count_tokens" {
            return local_count_tokens(parsed).await;
        }
        let Some(credential) = credential.filter(|value| !value.expose_secret().is_empty()) else {
            return client_error(StatusCode::UNAUTHORIZED, "missing_credential");
        };
        if crate::auth::validate_glm_key(credential).is_err() {
            return client_error(StatusCode::UNAUTHORIZED, "invalid_credential");
        }
        let body = match serde_json::to_vec(&parsed) {
            Ok(body) if body.len() <= MAX_UPSTREAM_BODY => body,
            Ok(_) => return client_error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large"),
            Err(_) => return client_error(StatusCode::BAD_REQUEST, "invalid_request"),
        };
        let target = format!("{}/v1/messages", self.endpoint);
        let mut bearer = HeaderValue::from_str(&format!("Bearer {}", credential.expose_secret()))
            .expect("A validated GLM key must be a valid header value");
        bearer.set_sensitive(true);
        let request = self
            .client
            .post(target)
            .header(header::AUTHORIZATION, bearer)
            .header("anthropic-version", "2023-06-01")
            .header(header::ACCEPT_ENCODING, "identity")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .body(body);
        let upstream = match request.send().await {
            Ok(response) => response,
            Err(_) => return client_error(StatusCode::BAD_GATEWAY, "upstream_unavailable"),
        };
        let status = upstream.status();
        if !status.is_success() {
            return normalize_http_failure(upstream).await;
        }
        if upstream
            .headers()
            .get_all(header::CONTENT_ENCODING)
            .iter()
            .any(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
        {
            return client_error(StatusCode::BAD_GATEWAY, "upstream_content_encoding");
        }
        let media = upstream
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(str::trim);
        match media {
            Some("text/event-stream") => {
                let mut stream = Box::pin(sse_stream(upstream));
                let head = stream.next().await;
                if head
                    .as_ref()
                    .is_none_or(|head| head.as_ref().is_ok_and(|bytes| *bytes == sse_error()))
                {
                    return client_error(
                        StatusCode::BAD_GATEWAY,
                        "upstream_stream_failed_before_output",
                    );
                }
                let mut response =
                    (status, Body::from_stream(stream::iter(head).chain(stream))).into_response();
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/event-stream"),
                );
                response
            }
            Some("application/json") => json_response(upstream, status).await,
            _ => client_error(StatusCode::BAD_GATEWAY, "upstream_content_type"),
        }
    }
}

fn test_endpoint(endpoint: &str) -> bool {
    #[cfg(test)]
    {
        url::Url::parse(endpoint).ok().is_some_and(|url| {
            url.scheme() == "http"
                && url.host_str() == Some("127.0.0.1")
                && url.port().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && matches!(url.path(), "/" | "/api/anthropic")
        })
    }
    #[cfg(not(test))]
    {
        let _ = endpoint;
        false
    }
}

async fn normalize_http_failure(mut upstream: reqwest::Response) -> Response {
    use crate::compat::errors::{ProviderFailure, classify_anthropic_error, classify_http_status};

    let mut failure = classify_http_status(upstream.status().as_u16());
    let retry = upstream
        .headers()
        .get(header::RETRY_AFTER)
        .filter(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .is_some()
        })
        .cloned();
    let mut captured = BytesMut::new();
    // Classify the error without exposing upstream messages or credentials.
    let whole = loop {
        match upstream.chunk().await {
            Ok(Some(chunk)) if captured.len().saturating_add(chunk.len()) <= 32 * 1024 => {
                captured.extend_from_slice(&chunk)
            }
            Ok(None) => break true,
            _ => break false,
        }
    };
    if whole && let Ok(value) = serde_json::from_slice::<Value>(&captured) {
        let error = value.get("error").unwrap_or(&value);
        let text = |name: &str| error.get(name).and_then(Value::as_str);
        let kind = classify_anthropic_error(text("type"), text("code"), text("message"));
        if kind != ProviderFailure::UpstreamUnavailable {
            failure = kind;
        }
    }
    let mapping = failure.http_mapping();
    let status = StatusCode::from_u16(mapping.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut response = (status, axum::Json(failure.anthropic_error())).into_response();
    if let Some(retry) = retry {
        response.headers_mut().insert(header::RETRY_AFTER, retry);
    }
    response
}

async fn json_response(mut upstream: reqwest::Response, status: StatusCode) -> Response {
    let mut body = BytesMut::new();
    loop {
        match upstream.chunk().await {
            Ok(Some(chunk)) if body.len().saturating_add(chunk.len()) <= MAX_UPSTREAM_BODY => {
                body.extend_from_slice(&chunk)
            }
            Ok(None) => break,
            _ => {
                return client_error(
                    StatusCode::BAD_GATEWAY,
                    "upstream_response_too_large_or_incomplete",
                );
            }
        }
    }
    let Ok(value) = serde_json::from_slice::<Value>(&body) else {
        return client_error(StatusCode::BAD_GATEWAY, "upstream_invalid_json");
    };
    if value.get("type").and_then(Value::as_str) == Some("error")
        || value
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|blocks| blocks.iter().any(disallowed_tool_block))
    {
        return client_error(StatusCode::BAD_GATEWAY, "upstream_invalid_message");
    }
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        Body::from(body.freeze()),
    )
        .into_response()
}

fn sse_stream(
    upstream: reqwest::Response,
) -> impl futures_util::Stream<Item = Result<Bytes, std::convert::Infallible>> {
    let state = (upstream, BytesMut::new(), 0usize, false);
    stream::unfold(Some(state), |state| async move {
        let (mut upstream, mut pending, mut scanned, mut stopped) = state?;
        loop {
            if let Some(end) = find_frame_end(&pending, scanned) {
                if end > MAX_SSE_FRAME {
                    return Some((Ok(sse_error()), None));
                }
                let frame = pending.split_to(end).freeze();
                let mut events = crate::anthropic::parse_sse_events(&frame);
                for event in events.drain(..) {
                    let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
                        return Some((Ok(sse_error()), None));
                    };
                    if event.event.as_deref() == Some("error")
                        || value.get("type").and_then(Value::as_str) == Some("error")
                        || value
                            .get("content_block")
                            .is_some_and(disallowed_tool_block)
                    {
                        return Some((Ok(sse_error()), None));
                    }
                    if value.get("type").and_then(Value::as_str) == Some("message_stop") {
                        stopped = true;
                    }
                }
                let remainder = (!stopped).then_some((upstream, pending, 0, stopped));
                return Some((Ok(frame), remainder));
            }
            if pending.len() >= MAX_SSE_FRAME {
                return Some((Ok(sse_error()), None));
            }
            scanned = pending.len().saturating_sub(4);
            let Ok(Some(chunk)) = upstream.chunk().await else {
                return Some((Ok(sse_error()), None));
            };
            if pending.len().saturating_add(chunk.len()) > MAX_UPSTREAM_BODY {
                return Some((Ok(sse_error()), None));
            }
            pending.extend_from_slice(&chunk);
        }
    })
}

fn find_frame_end(bytes: &[u8], start: usize) -> Option<usize> {
    for n in start..bytes.len() {
        if bytes[n] != b'\n' {
            continue;
        }
        for ending in [b"\n\n".as_slice(), b"\n\r\n".as_slice()] {
            if bytes[n..].starts_with(ending) {
                return Some(n + ending.len());
            }
        }
    }
    None
}

fn sse_error() -> Bytes {
    Bytes::from_static(b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"GLM stream failed\"}}\n\n")
}

fn disallowed_tool_block(block: &Value) -> bool {
    block.get("type").and_then(Value::as_str) == Some("tool_use")
        && block
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| DISABLED_TOOLS.contains(&name))
}

fn prepare_message(parsed: &mut Value, model: &crate::ModelEntry) -> Result<(), &'static str> {
    let object = parsed.as_object_mut().ok_or("invalid_request")?;
    object.insert("model".to_owned(), Value::String(model.upstream_id.clone()));
    sanitize_history(object)?;
    validate_effort(object, &model.capabilities.effort)?;
    validate_tool_pairing(object)?;
    filter_unsupported_tools(object)?;
    add_tool_search_hint(object)?;
    Ok(())
}

fn validate_effort(
    request: &serde_json::Map<String, Value>,
    allowed: &crate::EffortCapabilities,
) -> Result<(), &'static str> {
    let Some(config) = request.get("output_config") else {
        return Ok(());
    };
    let Some(config) = config.as_object() else {
        return Err("invalid_output_config");
    };
    let Some(effort) = config.get("effort") else {
        return Ok(());
    };
    let Some(name) = effort.as_str() else {
        return Err("invalid_effort");
    };
    if matches!(allowed, crate::EffortCapabilities::Levels { supported, .. } if supported.iter().any(|level| level.id.as_str() == name))
    {
        Ok(())
    } else {
        Err("unsupported_effort")
    }
}

fn filter_unsupported_tools(
    request: &mut serde_json::Map<String, Value>,
) -> Result<(), &'static str> {
    let unavailable: BTreeSet<&str> = DISABLED_TOOLS.iter().copied().collect();
    if request
        .get("tool_choice")
        .and_then(|choice| choice.get("name"))
        .and_then(Value::as_str)
        .is_some_and(|name| unavailable.contains(name))
    {
        return Err("unsupported_tool_choice");
    }
    let Some(tools) = request.get_mut("tools") else {
        return Ok(());
    };
    let Some(tools) = tools.as_array_mut() else {
        return Err("invalid_tools");
    };
    tools.retain(|tool| {
        !tool
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| unavailable.contains(name))
    });
    Ok(())
}

fn add_tool_search_hint(request: &mut serde_json::Map<String, Value>) -> Result<(), &'static str> {
    let deferred_tools = request
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| {
            tools
                .iter()
                .any(|tool| tool.get("defer_loading").and_then(Value::as_bool) == Some(true))
                && tools.iter().any(|tool| {
                    tool.get("name").and_then(Value::as_str) == Some("ToolSearch")
                        || tool
                            .get("type")
                            .and_then(Value::as_str)
                            .is_some_and(|kind| kind.starts_with("tool_search_tool_"))
                })
        });
    if !deferred_tools {
        return Ok(());
    }
    let system = request
        .entry("system")
        .or_insert_with(|| Value::Array(Vec::new()));
    match system {
        Value::String(text) => {
            if !text.contains(TOOL_SEARCH_HINT) {
                text.push_str("\n\n");
                text.push_str(TOOL_SEARCH_HINT);
            }
        }
        Value::Array(blocks) => {
            if !blocks.iter().any(|block| {
                block
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| text.contains(TOOL_SEARCH_HINT))
            }) {
                blocks.push(json!({"type":"text", "text":TOOL_SEARCH_HINT}));
            }
        }
        _ => return Err("invalid_system"),
    }
    Ok(())
}

fn validate_tool_pairing(request: &serde_json::Map<String, Value>) -> Result<(), &'static str> {
    let Some(messages) = request.get("messages").and_then(Value::as_array) else {
        return Err("invalid_messages");
    };
    let mut pending = BTreeSet::new();
    for message in messages {
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("tool_use") => {
                    let Some(id) = block.get("id").and_then(Value::as_str) else {
                        return Err("invalid_tool_pairing");
                    };
                    if !pending.insert(id.to_owned()) {
                        return Err("invalid_tool_pairing");
                    }
                }
                Some("tool_result") => {
                    let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else {
                        return Err("invalid_tool_pairing");
                    };
                    if !pending.remove(id) {
                        return Err("invalid_tool_pairing");
                    }
                }
                _ => {}
            }
        }
    }
    if pending.is_empty() {
        Ok(())
    } else {
        Err("invalid_tool_pairing")
    }
}

fn sanitize_history(request: &mut serde_json::Map<String, Value>) -> Result<(), &'static str> {
    // Use the GLM effort catalog rather than forwarding Claude's thinking settings.
    request.remove("thinking");
    if request
        .get("system")
        .is_some_and(|value| foreign_content(value, false))
    {
        return Err("unsupported_provider_state");
    }
    let messages = request
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .ok_or("invalid_messages")?;
    for message in messages {
        let assistant = match message.get("role").and_then(Value::as_str) {
            Some("assistant") => true,
            Some("user") => false,
            _ => return Err("invalid_message_role"),
        };
        let content = message
            .get_mut("content")
            .ok_or("invalid_message_content")?;
        match content {
            Value::Array(blocks) => {
                if blocks.iter().any(|block| foreign_content(block, assistant)) {
                    return Err("unsupported_provider_state");
                }
                if assistant {
                    blocks.retain(|block| !is_thinking_block(block));
                    if blocks.is_empty() {
                        blocks.push(json!({"type":"text", "text":"[ccport: reasoning omitted]"}));
                    }
                }
            }
            Value::String(_) => (),
            _ => return Err("invalid_message_content"),
        }
    }
    Ok(())
}

fn is_thinking_block(value: &Value) -> bool {
    matches!(
        value.get("type").and_then(Value::as_str),
        Some("thinking" | "redacted_thinking")
    )
}

// Only top-level assistant thinking may reach the removal step. Do not inspect
// ordinary text or tool inputs; recurse through structured content instead.
fn foreign_content(value: &Value, allow_assistant_thinking: bool) -> bool {
    match value {
        Value::Array(blocks) => blocks.iter().any(|block| foreign_content(block, false)),
        Value::Object(block) => {
            let removable_thinking = allow_assistant_thinking && is_thinking_block(value);
            [
                "encrypted_content",
                "provider_state",
                "provider_options",
                "opaque_data",
                "file_id",
                "authorization_token",
                "mcp_servers",
                "mcp_toolsets",
            ]
            .iter()
            .any(|field| block.contains_key(*field))
                || block
                    .get("source")
                    .is_some_and(|source| source.get("file_id").is_some())
                || (!removable_thinking
                    && (is_thinking_block(value)
                        || ["signature", "thinking", "redacted_thinking"]
                            .iter()
                            .any(|field| block.contains_key(*field))))
                || ["signature", "data"].iter().any(|key| {
                    block
                        .get(*key)
                        .and_then(Value::as_str)
                        .is_some_and(|value| value.starts_with("ccp:"))
                })
                || matches!(
                    block.get("type").and_then(Value::as_str),
                    Some("reasoning" | "opaque" | "compaction" | "compaction_trigger")
                )
                || block
                    .get("content")
                    .is_some_and(|nested| foreign_content(nested, false))
        }
        _ => false,
    }
}

async fn local_count_tokens(request: Value) -> Response {
    let Ok(encoded) = serde_json::to_string(&request) else {
        return client_error(StatusCode::BAD_REQUEST, "invalid_request");
    };
    if encoded.len() > MAX_UPSTREAM_BODY {
        return client_error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large");
    }
    // Estimate tokens locally for structured Unicode input; this is not the GLM tokenizer.
    let Ok(estimate) = tokio::task::spawn_blocking(move || {
        tiktoken_rs::o200k_base_singleton()
            .encode_ordinary(&encoded)
            .len()
            .max(1)
    })
    .await
    else {
        return client_error(StatusCode::INTERNAL_SERVER_ERROR, "token_count_failed");
    };
    let mut response = (
        StatusCode::OK,
        axum::Json(json!({"input_tokens": estimate})),
    )
        .into_response();
    response.headers_mut().insert(
        "x-ccport-token-count",
        HeaderValue::from_static("estimated"),
    );
    response
}

fn client_error(status: StatusCode, code: &'static str) -> Response {
    let kind = match status.as_u16() {
        400 | 422 => "invalid_request_error",
        401 => "authentication_error",
        402 => "billing_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        529 => "overloaded_error",
        _ => "api_error",
    };
    crate::anthropic::json_error(status, kind, code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CredentialProfileId, EffortCapabilities, ModelAvailability};

    fn model(id: &str) -> crate::ModelEntry {
        catalog_entries(
            &CredentialProfileId::new("glm-test").unwrap(),
            ModelAvailability::Ready,
            false,
        )
        .unwrap()
        .into_iter()
        .find(|entry| entry.upstream_id == id)
        .unwrap()
    }

    #[test]
    fn endpoint_and_table_are_fixed_and_versioned() {
        assert_eq!(GLM_ENDPOINT, "https://api.z.ai/api/anthropic");
        assert_eq!(table_version(), 1);
        assert!(GlmAdapter::new("https://example.test/api/anthropic".to_owned()).is_err());
        assert!(GlmAdapter::new(GLM_ENDPOINT.to_owned()).is_ok());
    }

    #[tokio::test]
    async fn count_tokens_is_local_without_credentials() {
        let adapter = GlmAdapter::new(GLM_ENDPOINT.to_owned()).unwrap();
        let response = adapter
            .handle(
                "/v1/messages/count_tokens",
                &model("glm-5.2"),
                json!({"model":"glm:glm-5.2", "messages":[{"role":"user", "content":"hello"}]}),
                None,
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-ccport-token-count"], "estimated");
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert!(std::str::from_utf8(&body).unwrap().contains("input_tokens"));
    }

    #[tokio::test]
    async fn message_request_rejects_unsupported_effort_without_network() {
        let adapter = GlmAdapter::new(GLM_ENDPOINT.to_owned()).unwrap();
        let response = adapter
            .handle(
                "/v1/messages",
                &model("glm-5.2"),
                json!({"model":"glm:glm-5.2", "messages":[], "output_config":{"effort":"xhigh"}}),
                Some(&crate::SecretString::from("unit-test-placeholder")),
            )
            .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert!(
            std::str::from_utf8(&body)
                .unwrap()
                .contains("unsupported_effort")
        );
    }

    #[test]
    fn deferred_hint_is_idempotent_and_artifact_tools_are_filtered() {
        let mut request = json!({
            "messages":[],
            "tools":[
                {"name":"ToolSearch", "defer_loading":true},
                {"name":"Artifact", "input_schema":{"type":"object"}},
                {"name":"ReadFile", "defer_loading":true}
            ]
        });
        prepare_message(&mut request, &model("glm-5.2")).unwrap();
        prepare_message(&mut request, &model("glm-5.2")).unwrap();
        let system = request["system"].as_array().unwrap();
        assert_eq!(system.len(), 1);
        assert_eq!(request["tools"].as_array().unwrap().len(), 2);
        assert_eq!(request["tools"][0]["name"], "ToolSearch");
    }

    #[test]
    fn tool_choice_and_foreign_thinking_fail_closed() {
        let mut choice = json!({"messages":[], "tools":[{"name":"Artifact"}], "tool_choice":{"type":"tool", "name":"Artifact"}});
        assert_eq!(
            prepare_message(&mut choice, &model("glm-5.2")),
            Err("unsupported_tool_choice")
        );
        let mut thinking = json!({"messages":[{"role":"assistant", "content":[{"type":"thinking", "thinking":"opaque", "signature":"ccp:codex:v1:fixture"}]}]});
        assert_eq!(
            prepare_message(&mut thinking, &model("glm-5.2")),
            Err("unsupported_provider_state")
        );
    }

    #[tokio::test]
    async fn mock_upstream_receives_glm_bearer_and_success_body_is_preserved() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mock = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
            }
            let headers = String::from_utf8_lossy(&request).to_ascii_lowercase();
            let content_length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or_default();
            let mut body = vec![0u8; content_length];
            socket.read_exact(&mut body).await.unwrap();
            let response_body = br#"{"id":"msg_mock","type":"message","content":[]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                response_body.len(),
                std::str::from_utf8(response_body).unwrap()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            (headers, String::from_utf8(body).unwrap())
        });
        let adapter = GlmAdapter::new(format!("http://{address}/api/anthropic")).unwrap();
        let credential = crate::SecretString::from("unit-test-placeholder");
        let response = adapter
            .handle(
                "/v1/messages",
                &model("glm-5.2"),
                json!({"model":"glm:glm-5.2", "messages":[{"role":"user", "content":"hello"}]}),
                Some(&credential),
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let response_body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(
            response_body.as_ref(),
            br#"{"id":"msg_mock","type":"message","content":[]}"#
        );
        let (headers, request_body) = mock.await.unwrap();
        assert!(headers.contains("authorization: bearer unit-test-placeholder"));
        assert!(!headers.contains("x-api-key:"));
        assert!(!headers.contains("anthropic-beta:"));
        let request: Value = serde_json::from_str(&request_body).unwrap();
        assert_eq!(request["model"], "glm-5.2");
    }

    #[test]
    fn unsupported_effort_is_not_advertised_for_unverified_rows() {
        let row = model("glm-4.7");
        assert_eq!(row.capabilities.effort, EffortCapabilities::Unsupported);
    }
}
