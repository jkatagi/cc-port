use std::{convert::Infallible, time::Duration};

use axum::{
    body::Body,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use secrecy::ExposeSecret;
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    ModelEntry, ProxyError, SecretString, ServiceTier,
    compat::{
        errors::{ProviderFailure, SiwcFailure},
        request_checks::RequestChecks,
    },
};

pub(super) const RESPONSES_ENDPOINT: &str = "https://api.openai.com/v1/responses";
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SSE_FRAME_BYTES: usize = 1024 * 1024;
const MAX_RETRIES: usize = 2;

pub(crate) struct SiwcResponses {
    client: reqwest::Client,
    endpoint: String,
}

impl SiwcResponses {
    pub(crate) fn new() -> Result<Self, ProxyError> {
        Self::with_endpoint(RESPONSES_ENDPOINT)
    }

    #[cfg(test)]
    pub(crate) fn for_test(endpoint: &str) -> Result<Self, ProxyError> {
        Self::with_endpoint(endpoint)
    }

    fn with_endpoint(endpoint: &str) -> Result<Self, ProxyError> {
        let url = url::Url::parse(endpoint)
            .map_err(|_| ProxyError::InvalidConfiguration("invalid_responses_endpoint"))?;
        if url.scheme() != "https" && !cfg!(test) {
            return Err(ProxyError::InvalidConfiguration(
                "invalid_responses_endpoint",
            ));
        }
        if url.host_str().is_none() {
            return Err(ProxyError::InvalidConfiguration(
                "invalid_responses_endpoint",
            ));
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|_| ProxyError::InvalidConfiguration("responses_client"))?;
        Ok(Self {
            client,
            endpoint: url.to_string(),
        })
    }

    pub(crate) async fn handle(
        &self,
        path: &str,
        body: Value,
        model: &ModelEntry,
        access: Option<&SecretString>,
        _checks: RequestChecks,
    ) -> Response {
        let outbound = match build_request(&body, model) {
            Ok(request) => request,
            Err(failure) => return safe_error(failure),
        };
        if path == "/v1/messages/count_tokens" {
            let tokens = crate::compat::request_checks::estimate_json(&body);
            return (StatusCode::OK, axum::Json(json!({"input_tokens": tokens}))).into_response();
        }
        let Some(access) = access else {
            return safe_error(ProviderFailure::Authentication);
        };
        let wants_stream = outbound.want_stream;
        let wire = outbound.request;
        let mut last_failure = ProviderFailure::UpstreamTransport;
        for attempt in 0..=MAX_RETRIES {
            let result = self
                .client
                .post(&self.endpoint)
                .bearer_auth(access.expose_secret())
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "text/event-stream")
                .json(&wire)
                .send()
                .await;
            let response = match result {
                Ok(response) => response,
                Err(_) => {
                    last_failure = ProviderFailure::UpstreamTransport;
                    return safe_error(last_failure);
                }
            };
            if !response.status().is_success() {
                let status = response.status();
                let bytes = bounded_bytes(response, 64 * 1024).await.unwrap_or_default();
                last_failure = classify_upstream(status, &bytes);
                if retryable_preoutput(status, &bytes) && attempt < MAX_RETRIES {
                    tokio::time::sleep(Duration::from_millis(100 * (attempt as u64 + 1))).await;
                    continue;
                }
                return safe_http_error(last_failure, &bytes);
            }
            if response
                .headers()
                .get(header::CONTENT_TYPE)
                .is_some_and(|v| v.to_str().ok().is_none_or(|v| !is_event_stream(v)))
            {
                return safe_error(ProviderFailure::ProtocolViolation);
            }
            if wants_stream {
                return stream_response(response, model.public_id.to_string());
            }
            return aggregate_response(response, model.public_id.as_str()).await;
        }
        safe_error(last_failure)
    }
}

fn is_event_stream(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"))
}

#[derive(Debug, Serialize)]
struct ResponsesRequest {
    model: String,
    store: bool,
    stream: bool,
    input: Vec<InputItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<ToolChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<&'static str>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ToolChoice {
    Mode(ToolChoiceMode),
    Function { r#type: &'static str, name: String },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum ToolChoiceMode {
    Auto,
    None,
    Required,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
enum InputItem {
    #[serde(rename = "additional_tools")]
    AdditionalTools {
        role: &'static str,
        tools: Vec<FunctionTool>,
    },
    #[serde(rename = "message")]
    Message {
        #[serde(flatten)]
        message: MessageContent,
    },
    #[serde(rename = "function_call")]
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    #[serde(rename = "function_call_output")]
    FunctionCallOutput { call_id: String, output: ToolOutput },
}

#[derive(Debug, Serialize)]
#[serde(tag = "role", content = "content", rename_all = "snake_case")]
enum MessageContent {
    User(Vec<InputPart>),
    // The structured output_text form requires an upstream item ID, which Anthropic
    // history does not retain. Responses accepts an ID-less assistant string instead.
    Assistant(String),
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ToolOutput {
    Text(String),
    Parts(Vec<InputPart>),
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
enum InputPart {
    #[serde(rename = "input_text")]
    Text { text: String },
    #[serde(rename = "input_image")]
    Image {
        image_url: String,
        detail: &'static str,
    },
}

#[derive(Debug, Serialize)]
struct FunctionTool {
    #[serde(rename = "type")]
    kind: &'static str,
    name: String,
    description: String,
    parameters: Value,
    strict: bool,
}

#[derive(Debug)]
struct BuiltRequest {
    request: ResponsesRequest,
    want_stream: bool,
}

fn build_request(body: &Value, model: &ModelEntry) -> Result<BuiltRequest, ProviderFailure> {
    let obj = body.as_object().ok_or(ProviderFailure::InvalidRequest)?;
    if contains_unsupported_media(body) {
        return Err(ProviderFailure::UnsupportedCapability);
    }
    let want_stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let mut instructions = None;
    if let Some(system) = obj.get("system") {
        instructions = Some(content_text(system)?);
    }
    let mut input = Vec::new();
    for message in obj
        .get("messages")
        .and_then(Value::as_array)
        .ok_or(ProviderFailure::InvalidRequest)?
    {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .ok_or(ProviderFailure::InvalidRequest)?;
        let content = message
            .get("content")
            .ok_or(ProviderFailure::InvalidRequest)?;
        match role {
            "system" | "developer" => {
                let text = content_text(content)?;
                instructions = Some(match instructions.take() {
                    Some(prefix) if !prefix.is_empty() => format!("{prefix}\n\n{text}"),
                    _ => text,
                });
            }
            "user" | "assistant" => {
                let assistant = role == "assistant";
                let mut pending = if assistant {
                    MessageContent::Assistant(String::new())
                } else {
                    MessageContent::User(Vec::new())
                };
                if let Some(value) = content.as_str() {
                    pending.push_text(value);
                } else {
                    for block in content.as_array().ok_or(ProviderFailure::InvalidRequest)? {
                        match block.get("type").and_then(Value::as_str) {
                            Some("text") => pending.push_text(
                                block
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .ok_or(ProviderFailure::InvalidRequest)?,
                            ),
                            Some("image") if !assistant => pending.push_image(block)?,
                            Some("tool_result") if !assistant => {
                                pending.flush(&mut input);
                                input.push(InputItem::FunctionCallOutput {
                                    call_id: required(block, "tool_use_id")?.into(),
                                    output: tool_output(block)?,
                                });
                            }
                            Some("tool_use") if assistant => {
                                pending.flush(&mut input);
                                let id = required(block, "id")?;
                                let name = required(block, "name")?;
                                validate_name(name)?;
                                let args = block
                                    .get("input")
                                    .filter(|v| v.is_object())
                                    .ok_or(ProviderFailure::InvalidRequest)?;
                                input.push(InputItem::FunctionCall {
                                    call_id: id.into(),
                                    name: name.into(),
                                    arguments: args.to_string(),
                                });
                            }
                            // Reasoning cannot be replayed through SIWC.
                            Some("thinking" | "redacted_thinking" | "reasoning") if assistant => (),
                            _ => return Err(ProviderFailure::UnsupportedCapability),
                        }
                    }
                }
                pending.flush(&mut input);
            }
            _ => return Err(ProviderFailure::InvalidRequest),
        }
    }
    let mut tools = Vec::new();
    if let Some(values) = obj.get("tools") {
        for tool in values.as_array().ok_or(ProviderFailure::InvalidRequest)? {
            if tool.get("type").is_some()
                && tool.get("type").and_then(Value::as_str) != Some("custom")
            {
                return Err(ProviderFailure::UnsupportedCapability);
            }
            let name = required(tool, "name")?;
            validate_name(name)?;
            if let Some(callers) = tool.get("allowed_callers")
                && callers.as_array().is_none_or(|callers| {
                    callers
                        .iter()
                        .any(|caller| caller.as_str() != Some("direct"))
                })
            {
                return Err(ProviderFailure::UnsupportedCapability);
            }
            // Anthropic's defer_loading is a discovery hint, not part of the function schema.
            let mut parameters = tool
                .get("input_schema")
                .cloned()
                .unwrap_or_else(|| json!({"type":"object","properties":{}}));
            if !parameters.is_object() {
                return Err(ProviderFailure::InvalidRequest);
            }
            strip_schema_patterns(&mut parameters);
            tools.push(FunctionTool {
                kind: "function",
                name: name.into(),
                description: tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .into(),
                parameters,
                strict: false,
            });
        }
    }
    let tool_choice = obj
        .get("tool_choice")
        .map(|choice| adapt_tool_choice(choice, &tools))
        .transpose()?;
    if !tools.is_empty() {
        input.insert(
            0,
            InputItem::AdditionalTools {
                role: "developer",
                tools,
            },
        );
    }
    Ok(BuiltRequest {
        request: ResponsesRequest {
            model: model.upstream_id.clone(),
            store: false,
            stream: true,
            input,
            instructions: instructions.filter(|s| !s.is_empty()),
            tool_choice,
            service_tier: wire_service_tier(model.service_tier),
        },
        want_stream,
    })
}

/// The Responses API `service_tier` for a catalog entry. A standard entry omits the
/// field so the account default applies.
fn wire_service_tier(tier: Option<ServiceTier>) -> Option<&'static str> {
    match tier? {
        ServiceTier::Standard => None,
        ServiceTier::Priority => Some("priority"),
        ServiceTier::Ultrafast => Some("ultrafast"),
    }
}

fn required<'a>(value: &'a Value, field: &str) -> Result<&'a str, ProviderFailure> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or(ProviderFailure::InvalidRequest)
}

impl MessageContent {
    fn push_text(&mut self, text: &str) {
        match self {
            Self::User(parts) => parts.push(InputPart::Text { text: text.into() }),
            Self::Assistant(content) => {
                if !content.is_empty() {
                    content.push('\n');
                }
                content.push_str(text);
            }
        }
    }

    fn push_image(&mut self, block: &Value) -> Result<(), ProviderFailure> {
        let Self::User(parts) = self else {
            return Err(ProviderFailure::UnsupportedCapability);
        };
        parts.push(input_image(block)?);
        Ok(())
    }

    fn flush(&mut self, input: &mut Vec<InputItem>) {
        let message = match self {
            Self::User(parts) if !parts.is_empty() => Self::User(std::mem::take(parts)),
            Self::Assistant(text) if !text.is_empty() => Self::Assistant(std::mem::take(text)),
            _ => return,
        };
        input.push(InputItem::Message { message });
    }
}

fn adapt_tool_choice(
    choice: &Value,
    tools: &[FunctionTool],
) -> Result<ToolChoice, ProviderFailure> {
    match required(choice, "type")? {
        "auto" => Ok(ToolChoice::Mode(ToolChoiceMode::Auto)),
        "none" => Ok(ToolChoice::Mode(ToolChoiceMode::None)),
        "any" if !tools.is_empty() => Ok(ToolChoice::Mode(ToolChoiceMode::Required)),
        "tool" => {
            let name = required(choice, "name")?;
            validate_name(name)?;
            if !tools.iter().any(|tool| tool.name == name) {
                return Err(ProviderFailure::InvalidRequest);
            }
            Ok(ToolChoice::Function {
                r#type: "function",
                name: name.into(),
            })
        }
        _ => Err(ProviderFailure::InvalidRequest),
    }
}

fn strip_schema_patterns(schema: &mut Value) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    object.remove("pattern");
    for (key, child) in object {
        match key.as_str() {
            // These are maps keyed by a property name or a local schema reference.
            "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas"
            | "dependencies" => {
                if let Some(map) = child.as_object_mut() {
                    for schema in map.values_mut() {
                        strip_schema_patterns(schema);
                    }
                }
            }
            "allOf" | "anyOf" | "oneOf" | "prefixItems" | "items" => {
                if let Some(items) = child.as_array_mut() {
                    for schema in items {
                        strip_schema_patterns(schema);
                    }
                } else {
                    strip_schema_patterns(child);
                }
            }
            "not"
            | "if"
            | "then"
            | "else"
            | "additionalItems"
            | "additionalProperties"
            | "unevaluatedProperties"
            | "unevaluatedItems"
            | "contains"
            | "propertyNames"
            | "contentSchema" => strip_schema_patterns(child),
            _ => (),
        }
    }
}

fn validate_name(name: &str) -> Result<(), ProviderFailure> {
    let normalized = name.to_ascii_lowercase();
    if [
        "tool_search",
        "programmatic_tool_calling",
        "image_generation",
        "file_search",
        "code_interpreter",
        "computer_use",
    ]
    .iter()
    .any(|blocked| normalized == *blocked || normalized.starts_with(&format!("{blocked}_")))
    {
        return Err(ProviderFailure::UnsupportedCapability);
    }
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(ProviderFailure::InvalidRequest);
    }
    Ok(())
}

fn content_text(value: &Value) -> Result<String, ProviderFailure> {
    if let Some(text) = value.as_str() {
        return Ok(text.into());
    }
    let mut parts = Vec::new();
    for item in value.as_array().ok_or(ProviderFailure::InvalidRequest)? {
        if item.get("type").and_then(Value::as_str) != Some("text") {
            return Err(ProviderFailure::UnsupportedCapability);
        }
        parts.push(
            item.get("text")
                .and_then(Value::as_str)
                .ok_or(ProviderFailure::InvalidRequest)?
                .to_string(),
        );
    }
    parts.retain(|text| !text.starts_with("x-anthropic-billing-header:"));
    Ok(parts.join("\n"))
}

fn tool_output(block: &Value) -> Result<ToolOutput, ProviderFailure> {
    let is_error = block.get("is_error").and_then(Value::as_bool) == Some(true);
    let content = block.get("content").unwrap_or(&Value::Null);
    if let Some(items) = content.as_array()
        && items
            .iter()
            .any(|item| item.get("type").and_then(Value::as_str) == Some("image"))
    {
        let mut parts = Vec::new();
        if is_error {
            parts.push(InputPart::Text {
                text: "Tool error:".into(),
            });
        }
        for item in items {
            parts.push(match item.get("type").and_then(Value::as_str) {
                Some("text") => InputPart::Text {
                    text: item
                        .get("text")
                        .and_then(Value::as_str)
                        .ok_or(ProviderFailure::InvalidRequest)?
                        .into(),
                },
                Some("image") => input_image(item)?,
                _ => return Err(ProviderFailure::UnsupportedCapability),
            });
        }
        return Ok(ToolOutput::Parts(parts));
    }
    let mut text = if content.is_null() {
        String::new()
    } else {
        content_text(content)?
    };
    if is_error {
        text.insert_str(0, "Tool error: ");
    }
    Ok(ToolOutput::Text(text))
}

fn input_image(block: &Value) -> Result<InputPart, ProviderFailure> {
    let source = block
        .get("source")
        .ok_or(ProviderFailure::UnsupportedCapability)?;
    if source.get("type").and_then(Value::as_str) != Some("base64")
        || block.get("file_id").is_some()
        || source.get("file_id").is_some()
    {
        return Err(ProviderFailure::UnsupportedCapability);
    }
    let media_type = required(source, "media_type")?;
    if !matches!(
        media_type,
        "image/jpeg" | "image/png" | "image/webp" | "image/gif"
    ) {
        return Err(ProviderFailure::UnsupportedCapability);
    }
    let data = required(source, "data")?;
    Ok(InputPart::Image {
        image_url: format!("data:{media_type};base64,{data}"),
        detail: "auto",
    })
}

// Executed before Mixed history adaptation so unsupported content is not silently dropped.
pub(crate) fn contains_unsupported_media(body: &Value) -> bool {
    fn content(value: &Value) -> bool {
        match value {
            Value::Array(items) => items.iter().any(content),
            Value::Object(map) => {
                let kind = map.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(kind, "thinking" | "reasoning" | "redacted_thinking") {
                    return false;
                }
                matches!(
                    kind,
                    "input_audio"
                        | "audio"
                        | "video"
                        | "input_video"
                        | "input_file"
                        | "document"
                        | "server_tool_use"
                        | "web_search_tool_result"
                        | "mcp_tool_use"
                        | "mcp_tool_result"
                ) || map.contains_key("file_id")
                    || map.get("content").is_some_and(content)
            }
            _ => false,
        }
    }
    ["messages", "system", "input"]
        .into_iter()
        .any(|key| body.get(key).is_some_and(content))
}

async fn aggregate_response(response: reqwest::Response, model: &str) -> Response {
    let bytes = match bounded_bytes(response, MAX_RESPONSE_BYTES).await {
        Ok(bytes) => bytes,
        Err(failure) => return safe_error(failure),
    };
    match collect_sse(&bytes) {
        Ok(result) => message_response(result, model),
        Err(failure) => safe_error(failure),
    }
}

async fn bounded_bytes(
    response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, ProviderFailure> {
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| ProviderFailure::UpstreamTransport)?;
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err(ProviderFailure::ProtocolViolation);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[derive(Default)]
struct ResultData {
    text: String,
    calls: Vec<Call>,
    input_tokens: u64,
    output_tokens: u64,
    completed: bool,
}
#[derive(Clone)]
struct Call {
    id: String,
    name: String,
    args: String,
}

fn collect_sse(bytes: &[u8]) -> Result<ResultData, ProviderFailure> {
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err(ProviderFailure::ProtocolViolation);
    }
    let mut result = ResultData::default();
    let mut frame = Vec::new();
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        if frame.len().saturating_add(line.len()) > MAX_SSE_FRAME_BYTES {
            return Err(ProviderFailure::ProtocolViolation);
        }
        frame.extend_from_slice(line);
        if line == b"\n" || line == b"\r\n" {
            consume_frame(&frame, &mut result)?;
            frame.clear();
        }
    }
    if !frame.is_empty() {
        return Err(ProviderFailure::ProtocolViolation);
    }
    if !result.completed {
        return Err(ProviderFailure::ProtocolViolation);
    }
    Ok(result)
}

fn consume_frame(frame: &[u8], result: &mut ResultData) -> Result<(), ProviderFailure> {
    let mut event = "";
    let mut data = String::new();
    for line in frame.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(value) = line.strip_prefix(b"event:") {
            event = std::str::from_utf8(value).unwrap_or("").trim();
        }
        if let Some(value) = line.strip_prefix(b"data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(
                std::str::from_utf8(value)
                    .map_err(|_| ProviderFailure::ProtocolViolation)?
                    .trim_start(),
            );
        }
    }
    if data.is_empty() {
        return Ok(());
    }
    let value: Value =
        serde_json::from_str(&data).map_err(|_| ProviderFailure::ProtocolViolation)?;
    let kind = value.get("type").and_then(Value::as_str).unwrap_or(event);
    match kind {
        "response.output_text.delta" => result
            .text
            .push_str(value.get("delta").and_then(Value::as_str).unwrap_or("")),
        "response.output_item.done" => {
            let item = value.get("item").unwrap_or(&Value::Null);
            if item.get("type").and_then(Value::as_str) == Some("function_call") {
                let id =
                    required(item, "call_id").map_err(|_| ProviderFailure::ProtocolViolation)?;
                let name =
                    required(item, "name").map_err(|_| ProviderFailure::ProtocolViolation)?;
                let args =
                    required(item, "arguments").map_err(|_| ProviderFailure::ProtocolViolation)?;
                if validate_name(name).is_err()
                    || result.calls.iter().any(|call| call.id == id)
                    || !serde_json::from_str::<Value>(args).is_ok_and(|v| v.is_object())
                {
                    return Err(ProviderFailure::ProtocolViolation);
                }
                result.calls.push(Call {
                    id: id.into(),
                    name: name.into(),
                    args: args.into(),
                });
            }
        }
        "response.completed" => {
            if value
                .pointer("/response/status")
                .and_then(Value::as_str)
                .is_some_and(|status| status != "completed")
            {
                return Err(ProviderFailure::ProtocolViolation);
            }
            result.completed = true;
            if let Some(usage) = value.pointer("/response/usage") {
                result.input_tokens = usage
                    .get("input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                result.output_tokens = usage
                    .get("output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
            }
        }
        "response.failed" | "response.incomplete" | "error" => {
            return Err(classify_sse_failure(&value));
        }
        _ => {}
    }
    Ok(())
}

fn message_response(result: ResultData, model: &str) -> Response {
    let mut content = Vec::new();
    if !result.text.is_empty() {
        content.push(json!({"type":"text","text":result.text}));
    }
    for call in result.calls {
        let input = serde_json::from_str(&call.args).unwrap_or_else(|_| json!({}));
        content.push(json!({"type":"tool_use","id":call.id,"name":call.name,"input":input}));
    }
    let stop = if content.iter().any(|item| item["type"] == "tool_use") {
        "tool_use"
    } else {
        "end_turn"
    };
    (StatusCode::OK, axum::Json(json!({"id":format!("msg_{}",uuid::Uuid::new_v4().simple()),"type":"message","role":"assistant","model":model,"content":content,"stop_reason":stop,"stop_sequence":null,"usage":{"input_tokens":result.input_tokens,"output_tokens":result.output_tokens}}))).into_response()
}

fn stream_response(response: reqwest::Response, model: String) -> Response {
    let upstream = response.bytes_stream();
    let state = StreamState {
        upstream,
        pending: Vec::new(),
        result: ResultData::default(),
        queue: std::collections::VecDeque::new(),
        started: false,
        model,
        finished: false,
        bytes: 0,
    };
    let body = Body::from_stream(stream::unfold(state, |mut state| async move {
        loop {
            if let Some(chunk) = state.queue.pop_front() {
                return Some((Ok::<Bytes, Infallible>(Bytes::from(chunk)), state));
            }
            if state.finished {
                return None;
            }
            if !state.started {
                state.started = true;
                let id = format!("msg_{}", uuid::Uuid::new_v4().simple());
                state.queue.push_back(format!("event: message_start\ndata: {}\n\n", json!({"type":"message_start","message":{"id":id,"type":"message","role":"assistant","model":state.model,"content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":0,"output_tokens":0}}})).into_bytes());
                continue;
            }
            if let Some(end) = frame_end(&state.pending) {
                if end > MAX_SSE_FRAME_BYTES {
                    state
                        .queue
                        .push_back(ProviderFailure::ProtocolViolation.anthropic_error_sse());
                    state.finished = true;
                    continue;
                }
                let upstream_frame = state.pending.drain(..end).collect::<Vec<_>>();
                let previous = state.result.text.len();
                match consume_frame(&upstream_frame, &mut state.result) {
                    Ok(()) => {
                        if state.result.text.len() > previous {
                            if previous == 0 {
                                state.queue.push_back(frame(
                                    "content_block_start",
                                    json!({"index":0,"content_block":{"type":"text","text":""}}),
                                ));
                            }
                            let delta = &state.result.text[previous..];
                            state.queue.push_back(frame(
                                "content_block_delta",
                                json!({"index":0,"delta":{"type":"text_delta","text":delta}}),
                            ));
                        }
                        if state.result.completed {
                            stream_finish(&mut state);
                        }
                    }
                    Err(failure) => {
                        state.queue.push_back(failure.anthropic_error_sse());
                        state.finished = true;
                    }
                }
                continue;
            }
            match state.upstream.next().await {
                Some(Ok(chunk)) => {
                    state.bytes = state.bytes.saturating_add(chunk.len());
                    if state.bytes > MAX_RESPONSE_BYTES || state.pending.len() > MAX_SSE_FRAME_BYTES
                    {
                        state
                            .queue
                            .push_back(ProviderFailure::ProtocolViolation.anthropic_error_sse());
                        state.finished = true;
                    } else {
                        state.pending.extend_from_slice(&chunk);
                    }
                }
                Some(Err(_)) | None => {
                    state
                        .queue
                        .push_back(ProviderFailure::ProtocolViolation.anthropic_error_sse());
                    state.finished = true;
                }
            }
        }
    }));
    let mut response = Response::new(body);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

struct StreamState<S> {
    upstream: S,
    pending: Vec<u8>,
    result: ResultData,
    queue: std::collections::VecDeque<Vec<u8>>,
    started: bool,
    model: String,
    finished: bool,
    bytes: usize,
}
fn frame_end(bytes: &[u8]) -> Option<usize> {
    [
        bytes
            .windows(2)
            .position(|window| window == b"\n\n")
            .map(|offset| offset + 2),
        bytes
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|offset| offset + 4),
    ]
    .into_iter()
    .flatten()
    .min()
}

fn frame(kind: &str, mut object: Value) -> Vec<u8> {
    object["type"] = json!(kind);
    format!("event: {kind}\ndata: {object}\n\n").into_bytes()
}

fn stream_finish<S>(state: &mut StreamState<S>) {
    let has_text = !state.result.text.is_empty();
    if has_text {
        state
            .queue
            .push_back(frame("content_block_stop", json!({"index":0})));
    }
    for (offset, call) in state.result.calls.iter().enumerate() {
        let index = usize::from(has_text) + offset;
        state.queue.push_back(frame("content_block_start", json!({"index":index,"content_block":{"type":"tool_use","id":call.id,"name":call.name,"input":{}}})));
        state.queue.push_back(frame(
            "content_block_delta",
            json!({"index":index,"delta":{"type":"input_json_delta","partial_json":call.args}}),
        ));
        state
            .queue
            .push_back(frame("content_block_stop", json!({"index":index})));
    }
    let reason = if state.result.calls.is_empty() {
        "end_turn"
    } else {
        "tool_use"
    };
    state.queue.push_back(format!("event: message_delta\ndata: {}\n\nevent: message_stop\ndata: {}\n\n", json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_sequence":null},"usage":{"input_tokens":state.result.input_tokens,"output_tokens":state.result.output_tokens}}), json!({"type":"message_stop"})).into_bytes());
    state.finished = true;
}

fn classify_sse_failure(value: &Value) -> ProviderFailure {
    let code = value
        .pointer("/response/error/code")
        .or_else(|| value.pointer("/error/code"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if code == "context_length_exceeded" {
        return ProviderFailure::ContextOverflow;
    }
    SiwcFailure::from_code(code).map_or(ProviderFailure::ProtocolViolation, ProviderFailure::Siwc)
}

fn classify_upstream(status: StatusCode, bytes: &[u8]) -> ProviderFailure {
    let value: Value = serde_json::from_slice(bytes).unwrap_or(Value::Null);
    if status == StatusCode::BAD_REQUEST
        && value.pointer("/error/code").and_then(Value::as_str) == Some("context_length_exceeded")
    {
        return ProviderFailure::ContextOverflow;
    }
    value
        .pointer("/error/code")
        .and_then(Value::as_str)
        .and_then(SiwcFailure::from_code)
        .filter(|issue| issue.mapping().status == status.as_u16())
        .map_or_else(
            || crate::compat::errors::classify_http_status(status.as_u16()),
            ProviderFailure::Siwc,
        )
}

fn retryable_preoutput(status: StatusCode, bytes: &[u8]) -> bool {
    if status != StatusCode::SERVICE_UNAVAILABLE {
        return false;
    }
    let value: Value = serde_json::from_slice(bytes).unwrap_or(Value::Null);
    matches!(
        value.pointer("/error/code").and_then(Value::as_str),
        Some("subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable")
    )
}

fn safe_http_error(failure: ProviderFailure, body: &[u8]) -> Response {
    let param = if failure == ProviderFailure::Siwc(SiwcFailure::UnsupportedCapability) {
        const SAFE: &[&str] = &[
            "tools",
            "tool_choice",
            "input",
            "text",
            "reasoning",
            "parallel_tool_calls",
            "model",
            "instructions",
        ];
        serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|value| {
                let param = value.pointer("/error/param")?.as_str()?;
                SAFE.iter().copied().find(|name| *name == param)
            })
    } else {
        None
    };
    let mut response = safe_error(failure.clone());
    if let Some(param) = param {
        let mut payload = failure.anthropic_error();
        payload["error"]["param"] = json!(param);
        *response.body_mut() = axum::Json(payload).into_response().into_body();
    }
    response
}

fn safe_error(failure: ProviderFailure) -> Response {
    let no_retry = failure == ProviderFailure::Siwc(SiwcFailure::UsageLimit);
    let mut response = crate::gateway::failure_response(failure);
    if no_retry {
        response
            .headers_mut()
            .insert("x-should-retry", HeaderValue::from_static("false"));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outgoing_request_is_fixed_and_uses_developer_instructions() {
        let mut entry = test_model();
        entry.upstream_id = "fixture-model".into();
        let request = build_request(&json!({"model":"ignored","stream":false,"max_tokens":123,"thinking":{"type":"enabled"},"output_config":{"effort":"high"},"system":"be useful","messages":[{"role":"user","content":"hello"}],"tools":[{"name":"Read","input_schema":{"type":"object"}}]}), &entry).unwrap();
        let wire = serde_json::to_value(request.request).unwrap();
        assert_eq!(wire["model"], "fixture-model");
        assert_eq!(wire["store"], false);
        assert_eq!(wire["stream"], true);
        assert_eq!(wire["instructions"], "be useful");
        assert!(wire.get("max_output_tokens").is_none());
        assert!(wire.get("thinking").is_none());
        assert!(wire.get("service_tier").is_none());
        assert_eq!(wire["input"][0]["tools"][0]["type"], "function");
    }

    #[test]
    fn fast_entry_requests_priority_tier_for_the_same_upstream_model() {
        let mut entry = test_model();
        entry.public_id = crate::PublicModelId::new("openai:fixture-fast").unwrap();
        entry.service_tier = Some(ServiceTier::Priority);
        let body = json!({"messages":[{"role":"user","content":"hello"}]});
        let wire = serde_json::to_value(build_request(&body, &entry).unwrap().request).unwrap();
        assert_eq!(wire["model"], "fixture");
        assert_eq!(wire["service_tier"], "priority");
        entry.service_tier = Some(ServiceTier::Standard);
        let wire = serde_json::to_value(build_request(&body, &entry).unwrap().request).unwrap();
        assert!(wire.get("service_tier").is_none());
    }

    #[test]
    fn assistant_history_uses_id_less_text_and_user_history_uses_input_parts() {
        let body = json!({"messages":[
            {"role":"user","content":"Original question"},
            {"role":"assistant","content":"Earlier answer"},
            {"role":"user","content":[{"type":"text","text":"Follow-up"}]},
            {"role":"assistant","content":[{"type":"text","text":"First part"},{"type":"text","text":"Second part"}]}
        ]});
        let wire =
            serde_json::to_value(build_request(&body, &test_model()).unwrap().request).unwrap();
        assert_eq!(
            wire["input"],
            json!([
                {"type":"message","role":"user","content":[{"type":"input_text","text":"Original question"}]},
                {"type":"message","role":"assistant","content":"Earlier answer"},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"Follow-up"}]},
                {"type":"message","role":"assistant","content":"First part\nSecond part"}
            ])
        );
    }

    #[test]
    fn translates_tool_choice_and_strips_only_schema_patterns() {
        let original = json!({"messages":[{"role":"user","content":"Read a file"}], "tools":[{
            "name":"Read", "defer_loading":true, "allowed_callers":["direct"],
            "input_schema":{"type":"object","properties":{
                "pattern":{"type":"string","pattern":"unneeded"},
                "files":{"type":"array","items":{"anyOf":[{"type":"string","pattern":"unneeded"}]}},
                "metadata":{"type":"object","default":{"pattern":"literal value"}}
            },"required":["pattern"]}
        }]});
        let entry = test_model();
        let mut body = original;
        for (choice, expected) in [
            (json!({"type":"auto"}), json!("auto")),
            (json!({"type":"none"}), json!("none")),
            (json!({"type":"any"}), json!("required")),
            (
                json!({"type":"tool","name":"Read"}),
                json!({"type":"function","name":"Read"}),
            ),
        ] {
            body["tool_choice"] = choice;
            let wire = serde_json::to_value(build_request(&body, &entry).unwrap().request).unwrap();
            assert_eq!(wire["tool_choice"], expected);
            assert!(wire.get("tools").is_none());
            assert_eq!(wire["input"][0]["type"], "additional_tools");
            let tool = &wire["input"][0]["tools"][0];
            assert_eq!(tool["name"], "Read");
            assert!(tool.get("defer_loading").is_none());
            assert!(tool.get("allowed_callers").is_none());
            assert_eq!(
                tool["parameters"],
                json!({"type":"object","properties":{
                "pattern":{"type":"string"},
                "files":{"type":"array","items":{"anyOf":[{"type":"string"}]}},
                "metadata":{"type":"object","default":{"pattern":"literal value"}}
            },"required":["pattern"]})
            );
        }
        body["tool_choice"]["name"] = json!("NotDeclared");
        assert_eq!(
            build_request(&body, &entry).unwrap_err(),
            ProviderFailure::InvalidRequest
        );
    }

    #[test]
    fn image_tool_output_preserves_parts_and_call_id() {
        let body = json!({"messages":[
            {"role":"assistant","content":[{"type":"tool_use","id":"c1","name":"Read","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"c1","is_error":true,"content":[
                {"type":"text","text":"Image preview"},
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}},
                {"type":"text","text":"End of preview"}
            ]}]}
        ]});
        let wire =
            serde_json::to_value(build_request(&body, &test_model()).unwrap().request).unwrap();
        assert_eq!(
            wire["input"][1],
            json!({"type":"function_call_output","call_id":"c1","output":[
                {"type":"input_text","text":"Tool error:"},
                {"type":"input_text","text":"Image preview"},
                {"type":"input_image","image_url":"data:image/png;base64,AAAA","detail":"auto"},
                {"type":"input_text","text":"End of preview"}
            ]})
        );
    }

    #[test]
    fn event_stream_mime_is_case_insensitive_and_ignores_parameters() {
        for mime in [
            "text/event-stream",
            "TeXt/EvEnT-StReAm ; charset=UTF-8",
            " text/event-stream\t",
        ] {
            assert!(is_event_stream(mime));
        }
        for mime in [
            "",
            "text/event-streamx",
            "text/event-stream, application/json",
            "application/json",
        ] {
            assert!(!is_event_stream(mime));
        }
    }

    #[test]
    fn sse_completion_required_and_tool_exchange_retained() {
        let fixture = b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\nevent: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"Read\",\"arguments\":\"{}\"}}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":2,\"output_tokens\":3}}}\n\n";
        let result = collect_sse(fixture).unwrap();
        assert_eq!(result.text, "hi");
        assert_eq!(result.calls[0].id, "c1");
        assert_eq!(result.input_tokens, 2);
        assert!(
            collect_sse(
                b"event: response.incomplete\ndata: {\"type\":\"response.incomplete\"}\n\n"
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_hosted_tools_and_unverified_files() {
        let entry = test_model();
        let messages = json!([{"role":"user","content":"x"}]);
        let mut rejected = Vec::new();
        for kind in [
            "mcp",
            "code_interpreter",
            "file_search",
            "image_generation",
            "computer_use",
            "programmatic_tool_calling",
            "tool_search",
        ] {
            rejected
                .push(json!({"messages":messages,"tools":[{"type":kind,"name":"Unsupported"}]}));
        }
        rejected.push(json!({"messages":messages,"tools":[{"name":"Read","defer_loading":true,"allowed_callers":["code_execution_20250825"]}]}));
        for part in [
            json!({"type":"document","source":{"type":"file","file_id":"f"}}),
            json!({"type":"image","source":{"type":"file","file_id":"f"}}),
            json!({"type":"image","source":{"type":"base64","media_type":"audio/mpeg","data":"AAAA"}}),
            json!({"type":"audio"}),
            json!({"type":"video"}),
        ] {
            rejected.push(json!({"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"fixture","content":[part]}]}]}));
        }
        for body in rejected {
            assert_eq!(
                build_request(&body, &entry).unwrap_err(),
                ProviderFailure::UnsupportedCapability
            );
        }
    }

    #[tokio::test]
    async fn responses_uses_bearer_retries_only_plan_unavailability_and_finishes_valid_stream() {
        use axum::{Router, body::to_bytes, http::HeaderMap, routing::post};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let requests = Arc::new(AtomicUsize::new(0));
        let hits = requests.clone();
        let app = Router::new().route("/v1/responses", post(move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| {
            let hits = hits.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer fixture-access");
                assert_eq!(headers["accept"], "text/event-stream");
                assert_eq!(body["stream"], true);
                assert_eq!(body["store"], false);
                let asked = body["input"].as_array().unwrap().last().unwrap()["content"][0]["text"].as_str().unwrap();
                let count = hits.fetch_add(1, Ordering::Relaxed);
                if asked == "limit" {
                    return (StatusCode::TOO_MANY_REQUESTS, axum::Json(json!({"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"private-fixture"}}))).into_response();
                }
                if asked == "transient" && count == 1 {
                    return (StatusCode::SERVICE_UNAVAILABLE, axum::Json(json!({"error":{"code":"subscription_sharing_user_unavailable"}}))).into_response();
                }
                let stop = if asked == "incomplete" { "response.incomplete" } else { "response.completed" };
                let raw = [json!({"type":"response.output_text.delta","delta":"hello"}),
                    json!({"type":"response.output_text.delta","delta":" there"}),
                    json!({"type":"response.output_item.done","item":{"type":"function_call","call_id":"c1","name":"Read","arguments":"{}"}}),
                    json!({"type":stop,"response":{"usage":{"input_tokens":6,"output_tokens":4}}})].iter().map(|value| format!("data: {value}\r\n\r\n")).collect::<String>();
                ([(header::CONTENT_TYPE, "TeXt/EvEnT-StReAm ; charset=UTF-8")], raw).into_response()
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1/responses", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = SiwcResponses::for_test(&base).unwrap();
        let access = SecretString::from("fixture-access");
        let model = test_model();
        let body = |mode| json!({"stream":true,"messages":[{"role":"user","content":mode}],"tools":[{"name":"Read","input_schema":{"type":"object"}}]});
        let response = client
            .handle(
                "/v1/messages",
                body("limit"),
                &model,
                Some(&access),
                RequestChecks::default(),
            )
            .await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()["x-should-retry"], "false");
        let message = to_bytes(response.into_body(), 4096).await.unwrap();
        let message = std::str::from_utf8(&message).unwrap();
        assert!(message.contains("https://chatgpt.com/settings/usage"));
        assert!(!message.contains("private-fixture"));
        assert_eq!(requests.load(Ordering::Relaxed), 1);

        let response = client
            .handle(
                "/v1/messages",
                body("transient"),
                &model,
                Some(&access),
                RequestChecks::default(),
            )
            .await;
        let stream = to_bytes(response.into_body(), 16384).await.unwrap();
        let events = crate::anthropic::parse_sse_events(&stream);
        let values: Vec<Value> = events
            .iter()
            .map(|event| serde_json::from_str(&event.data).unwrap())
            .collect();
        assert_eq!(
            values
                .iter()
                .filter(|v| v["type"] == "content_block_start" && v["index"] == 0)
                .count(),
            1
        );
        assert_eq!(
            values
                .iter()
                .filter(|v| v["type"] == "content_block_delta" && v["index"] == 0)
                .count(),
            2
        );
        assert!(values.iter().any(|v| v["type"] == "content_block_start"
            && v["index"] == 1
            && v["content_block"]["id"] == "c1"));
        assert_eq!(values.last().unwrap()["type"], "message_stop");
        assert_eq!(requests.load(Ordering::Relaxed), 3);

        let response = client
            .handle(
                "/v1/messages",
                body("incomplete"),
                &model,
                Some(&access),
                RequestChecks::default(),
            )
            .await;
        let stream = to_bytes(response.into_body(), 16384).await.unwrap();
        let wire = std::str::from_utf8(&stream).unwrap();
        assert!(wire.contains("event: error"));
        assert!(!wire.contains("event: message_stop"));
        assert_eq!(requests.load(Ordering::Relaxed), 4);
        task.abort();
    }

    #[test]
    fn tool_outputs_keep_call_ids_and_user_content_order() {
        let entry = test_model();
        let body = json!({"messages":[
            {"role":"assistant","content":[{"type":"text","text":"Checking"},{"type":"tool_use","id":"c1","name":"Read","input":{"file_id":"ordinary tool argument"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"c1","content":"result text"},{"type":"text","text":"Continue"}]}
        ]});
        assert!(!contains_unsupported_media(&body));
        let request = build_request(&body, &entry).unwrap();
        let wire = serde_json::to_value(request.request).unwrap();
        let input = wire["input"].as_array().unwrap();
        assert_eq!(input[0]["type"], "message");
        assert_eq!(input[1]["type"], "function_call");
        assert_eq!(input[2]["type"], "function_call_output");
        assert_eq!(input[2]["call_id"], input[1]["call_id"]);
        assert_eq!(input[3]["content"][0]["text"], "Continue");
    }

    #[tokio::test]
    async fn missing_content_type_sse_is_accepted_while_non_sse_is_rejected() {
        use axum::{Router, body::Body, routing::post};
        use http_body_util::BodyExt;

        let app = Router::new().route(
            "/v1/responses",
            post(|axum::Json(payload): axum::Json<Value>| async move {
                let text = payload["input"][0]["content"][0]["text"]
                    .as_str()
                    .unwrap_or("");
                if text == "json-mime" {
                    return Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"ok":true}"#))
                        .unwrap();
                }
                let sse = concat!(
                    "event: response.output_text.delta\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                    "event: response.completed\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
                );
                Response::builder()
                    .status(StatusCode::OK)
                    .body(Body::from(sse))
                    .unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = SiwcResponses::for_test(&format!("http://{addr}/v1/responses")).unwrap();
        let model = test_model();
        let access = SecretString::from("fixture-access".to_owned());

        let ok = client
            .handle(
                "/v1/messages",
                json!({"stream": false, "messages": [{"role": "user", "content": "no-mime"}]}),
                &model,
                Some(&access),
                RequestChecks::default(),
            )
            .await;
        assert_eq!(ok.status(), StatusCode::OK);
        let ok_body = ok.into_body().collect().await.unwrap().to_bytes();
        let ok_json: Value = serde_json::from_slice(&ok_body).unwrap();
        assert_eq!(ok_json["content"][0]["text"], "ok");

        let bad = client
            .handle(
                "/v1/messages",
                json!({"stream": false, "messages": [{"role": "user", "content": "json-mime"}]}),
                &model,
                Some(&access),
                RequestChecks::default(),
            )
            .await;
        assert_eq!(bad.status(), StatusCode::BAD_GATEWAY);
        task.abort();
    }

    fn test_model() -> ModelEntry {
        use crate::{
            CredentialProfileId, ModelAvailability, ModelCapabilities, ModelLane, ModelSource,
            ModelVisibility, ProviderId, PublicModelId,
        };
        ModelEntry {
            public_id: PublicModelId::new("openai:fixture").unwrap(),
            provider: ProviderId::OpenAi,
            upstream_id: "fixture".into(),
            credential_profile: CredentialProfileId::new("fixture").unwrap(),
            lane: ModelLane::OpenAiResponses,
            service_tier: None,
            capabilities: ModelCapabilities::default(),
            availability: ModelAvailability::Ready,
            source: ModelSource::OpenAiCache,
            freshness: crate::Freshness::BuiltIn,
            visibility: ModelVisibility::Listed,
        }
    }
}
