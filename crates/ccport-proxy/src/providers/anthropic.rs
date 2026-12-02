use axum::{body::Body, http::StatusCode, response::Response};
use bytes::Bytes;
use http::{HeaderMap, HeaderName};
use reqwest::redirect::Policy;
use serde_json::Value;
use std::{collections::HashSet, time::Duration};

pub(crate) const CLAUDE_ENDPOINT: &str = "https://api.anthropic.com";

const REQUEST_HEADERS: &[&str] = &[
    "anthropic-version",
    "anthropic-beta",
    "content-type",
    "accept",
    "user-agent",
    "x-app",
];
const RESPONSE_HEADERS: &[&str] = &[
    "content-type",
    "request-id",
    "retry-after",
    "anthropic-ratelimit-requests-limit",
    "anthropic-ratelimit-requests-remaining",
    "anthropic-ratelimit-requests-reset",
    "anthropic-ratelimit-tokens-limit",
    "anthropic-ratelimit-tokens-remaining",
    "anthropic-ratelimit-tokens-reset",
];

pub(crate) struct ClaudeRelay {
    endpoint: String,
    client: reqwest::Client,
}

impl ClaudeRelay {
    pub(crate) fn new(endpoint: String) -> Result<Self, crate::ProxyError> {
        let parsed = url::Url::parse(&endpoint)
            .map_err(|_| crate::ProxyError::InvalidConfiguration("Invalid Claude endpoint"))?;
        let valid_production = parsed.scheme() == "https"
            && parsed.host_str() == Some("api.anthropic.com")
            && parsed.port().is_none()
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.path() == "/"
            && parsed.query().is_none()
            && parsed.fragment().is_none();
        #[cfg(test)]
        let valid_test = parsed.scheme() == "http"
            && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost"))
            && parsed.port().is_some()
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.path() == "/"
            && parsed.query().is_none()
            && parsed.fragment().is_none();
        #[cfg(not(test))]
        let valid_test = false;

        if !(valid_production || valid_test) {
            return Err(crate::ProxyError::InvalidConfiguration(
                "Claude endpoint must use the fixed HTTPS origin",
            ));
        }

        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(300))
            .build()
            .map_err(|_| {
                crate::ProxyError::InvalidConfiguration("Failed to create Claude HTTP client")
            })?;
        Ok(Self {
            endpoint: endpoint.trim_end_matches('/').to_owned(),
            client,
        })
    }

    pub(crate) async fn handle(
        &self,
        path: &str,
        query: Option<&str>,
        headers: &HeaderMap,
        body: Bytes,
        parsed: &Value,
    ) -> Response {
        if !matches!(path, "/v1/messages" | "/v1/messages/count_tokens") {
            return local_error(StatusCode::NOT_FOUND, "Claude route is not allowed");
        }
        if !valid_query(query) {
            return local_error(StatusCode::BAD_REQUEST, "Query parameters are not allowed");
        }
        if let Err(status) = validate_request(headers, parsed) {
            return local_error(status, "Claude relay request cannot be forwarded safely");
        }

        let mut url = format!("{}{path}", self.endpoint);
        if let Some(query) = query.filter(|query| !query.is_empty()) {
            url.push('?');
            url.push_str(query);
        }
        let mut request = self
            .client
            .post(url)
            .header("accept-encoding", "identity")
            .body(body);
        let excluded = connection_exclusions(headers);
        for name in REQUEST_HEADERS {
            if !excluded.contains(*name) {
                for value in headers.get_all(*name) {
                    request = request.header(*name, value.clone());
                }
            }
        }
        for name in ["authorization", "x-api-key"] {
            if let Some(value) = headers.get(name) {
                let mut value = value.clone();
                value.set_sensitive(true);
                request = request.header(name, value);
            }
        }

        let upstream = match request.send().await {
            Ok(response) => response,
            Err(_) => {
                return local_error(
                    StatusCode::BAD_GATEWAY,
                    "Failed to connect to Claude upstream",
                );
            }
        };
        let status = upstream.status();
        let upstream_headers = upstream.headers();
        if upstream_headers
            .get_all(http::header::CONTENT_ENCODING)
            .iter()
            .any(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
        {
            return local_error(
                StatusCode::BAD_GATEWAY,
                "Claude upstream returned a non-identity encoding",
            );
        }
        let excluded = connection_exclusions(upstream_headers);
        let mut response = Response::builder().status(status);
        if let Some(response_headers) = response.headers_mut() {
            for name in RESPONSE_HEADERS {
                if excluded.contains(*name) {
                    continue;
                }
                let name = HeaderName::from_static(name);
                for value in upstream_headers.get_all(&name) {
                    response_headers.append(name.clone(), value.clone());
                }
            }
        }
        // Stream SSE without buffering it to completion; preserve the status and raw frame bytes.
        response
            .body(Body::from_stream(upstream.bytes_stream()))
            .unwrap_or_else(|_| {
                local_error(StatusCode::BAD_GATEWAY, "Failed to build Claude response")
            })
    }
}

fn valid_query(query: Option<&str>) -> bool {
    let Some(query) = query else { return true };
    if query.is_empty() {
        return true;
    }
    query.split('&').all(|part| {
        let (key, _) = part.split_once('=').unwrap_or((part, ""));
        key == "beta" && !part.contains('#')
    })
}

fn validate_request(headers: &HeaderMap, parsed: &Value) -> Result<(), StatusCode> {
    let authorization = headers.get_all("authorization").iter().count();
    let api_key = headers.get_all("x-api-key").iter().count();
    if authorization + api_key == 0 {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if authorization + api_key != 1 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let one_secret = |value: &str| {
        !value.is_empty()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b',')
    };
    if authorization == 1
        && headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|value| value.split_once(' '))
            .is_none_or(|(scheme, value)| {
                !scheme.eq_ignore_ascii_case("bearer") || !one_secret(value)
            })
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    if api_key == 1
        && headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .is_none_or(|value| !one_secret(value))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let content_types: Vec<_> = headers.get_all("content-type").iter().collect();
    if content_types.len() != 1
        || !content_types[0].to_str().ok().is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        })
    {
        return Err(StatusCode::BAD_REQUEST);
    }

    let mut connection_tokens = HashSet::new();
    for value in headers.get_all(http::header::CONNECTION) {
        let value = value.to_str().map_err(|_| StatusCode::BAD_REQUEST)?;
        for token in value.split(',') {
            let token = token.trim();
            if token.is_empty()
                || !token
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            {
                return Err(StatusCode::BAD_REQUEST);
            }
            connection_tokens.insert(token.to_ascii_lowercase());
        }
    }
    if connection_tokens.contains("authorization")
        || connection_tokens.contains("x-api-key")
        || connection_tokens.contains("content-type")
    {
        return Err(StatusCode::BAD_REQUEST);
    }

    if inspect_foreign_state(parsed) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}

fn connection_exclusions(headers: &HeaderMap) -> HashSet<String> {
    headers
        .get_all(http::header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| {
            value
                .split(',')
                .map(|token| token.trim().to_ascii_lowercase())
                .collect::<Vec<_>>()
        })
        .collect()
}

fn inspect_foreign_state(value: &Value) -> bool {
    if ["encrypted_content", "previous_response_id"]
        .iter()
        .any(|field| value.get(field).is_some())
    {
        return true;
    }
    value
        .get("system")
        .is_some_and(|content| inspect_content(content, false))
        || value
            .get("messages")
            .and_then(Value::as_array)
            .is_some_and(|messages| {
                messages.iter().any(|message| {
                    let assistant =
                        message.get("role").and_then(Value::as_str) == Some("assistant");
                    message
                        .get("content")
                        .is_some_and(|content| inspect_content(content, assistant))
                })
            })
}

fn inspect_content(content: &Value, assistant: bool) -> bool {
    match content {
        Value::Array(blocks) => blocks.iter().any(|block| inspect_content(block, assistant)),
        Value::Object(_) if content.get("encrypted_content").is_some() => true,
        Value::Object(_) => {
            match content.get("type").and_then(Value::as_str) {
                Some("thinking") => {
                    !assistant
                        || content.get("signature").and_then(Value::as_str).is_none_or(
                            |signature| signature.is_empty() || signature.starts_with("ccp:"),
                        )
                }
                Some("redacted_thinking") => {
                    !assistant
                        || content
                            .get("data")
                            .and_then(Value::as_str)
                            .is_none_or(|data| data.is_empty() || data.starts_with("ccp:"))
                }
                Some(
                    "encrypted_content" | "opaque" | "reasoning" | "codex_reasoning"
                    | "compaction_trigger",
                ) => true,
                Some("tool_result") => content
                    .get("content")
                    .is_some_and(|nested| inspect_content(nested, false)),
                _ => false,
            }
        }
        _ => false,
    }
}

fn local_error(status: StatusCode, message: &str) -> Response {
    let kind = match status {
        StatusCode::UNAUTHORIZED => "authentication_error",
        StatusCode::BAD_REQUEST => "invalid_request_error",
        StatusCode::NOT_FOUND => "not_found_error",
        _ => "api_error",
    };
    crate::anthropic::json_error(status, kind, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;
    use http_body_util::BodyExt;
    use std::net::SocketAddr;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    async fn mock_server(reply: &'static [u8]) -> (String, tokio::task::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address: SocketAddr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                let read = stream.read(&mut buffer).await.unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let headers_end = request
                        .windows(4)
                        .position(|window| window == b"\r\n\r\n")
                        .unwrap()
                        + 4;
                    let head = String::from_utf8_lossy(&request[..headers_end]);
                    let content_length = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if request.len() >= headers_end + content_length {
                        break;
                    }
                }
            }
            stream.write_all(reply).await.unwrap();
            request
        });
        (format!("http://{address}"), task)
    }

    #[tokio::test]
    async fn relays_raw_body_auth_query_and_safe_headers() {
        let response_body = br#"{"id":"ok"}"#;
        let reply = Box::leak(format!("HTTP/1.1 201 Created\r\ncontent-type: application/json\r\nrequest-id: req-test\r\nset-cookie: secret=discard\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", response_body.len(), String::from_utf8_lossy(response_body)).into_bytes().into_boxed_slice());
        let (endpoint, server) = mock_server(reply).await;
        let relay = ClaudeRelay::new(endpoint).unwrap();
        let raw = Bytes::from_static(br#"{ "model":"claude-test", "messages": [] }"#);
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer test-placeholder"),
        );
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        headers.insert("x-ccport-key", HeaderValue::from_static("must-not-forward"));
        let parsed = serde_json::from_slice(&raw).unwrap();
        let response = relay
            .handle(
                "/v1/messages",
                Some("beta=one%2Ftwo"),
                &headers,
                raw.clone(),
                &parsed,
            )
            .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(response.headers()["request-id"], "req-test");
        assert!(!response.headers().contains_key("set-cookie"));
        assert_eq!(
            response
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .as_ref(),
            response_body
        );
        let request = server.await.unwrap();
        let request_text = String::from_utf8_lossy(&request);
        assert!(request_text.starts_with("POST /v1/messages?beta=one%2Ftwo HTTP/1.1"));
        assert!(
            request_text
                .to_ascii_lowercase()
                .contains("authorization: bearer test-placeholder")
        );
        assert!(
            request_text
                .to_ascii_lowercase()
                .contains("accept-encoding: identity")
        );
        assert!(!request_text.to_ascii_lowercase().contains("x-ccport-key"));
        assert!(request.ends_with(&raw));
    }

    #[tokio::test]
    async fn rejects_foreign_state_bad_auth_and_connection_before_sending() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let relay = ClaudeRelay::new(endpoint).unwrap();
        let body = Bytes::from_static(br#"{"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"private","signature":"ccp:codex:v1:foreign"}]}]}"#);
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer placeholder"),
        );
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        assert_eq!(
            relay
                .handle("/v1/messages", None, &headers, body, &parsed)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );

        let body = Bytes::from_static(br#"{"messages":[]}"#);
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        headers.insert("x-api-key", HeaderValue::from_static("placeholder"));
        assert_eq!(
            relay
                .handle("/v1/messages", None, &headers, body.clone(), &parsed)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        headers.remove("x-api-key");
        headers.insert("connection", HeaderValue::from_static("content-type"));
        assert_eq!(
            relay
                .handle("/v1/messages", None, &headers, body.clone(), &parsed)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        headers.remove("connection");
        assert_eq!(
            relay
                .handle(
                    "/v1/messages",
                    Some("token=secret"),
                    &headers,
                    body,
                    &parsed
                )
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn redirect_is_returned_not_followed_and_native_thinking_survives_gate() {
        let reply = b"HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1/other\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        let (endpoint, server) = mock_server(reply).await;
        let relay = ClaudeRelay::new(endpoint).unwrap();
        let body = Bytes::from_static(br#"{"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"native","signature":"native-signature"},{"type":"redacted_thinking","data":"native-redaction"}]}]}"#);
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_static("placeholder"));
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        let response = relay
            .handle("/v1/messages", None, &headers, body, &parsed)
            .await;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert!(!response.headers().contains_key("location"));
        server.await.unwrap();
    }

    #[test]
    fn production_endpoint_cannot_be_overridden() {
        assert!(ClaudeRelay::new("http://example.invalid".to_owned()).is_err());
        assert_eq!(CLAUDE_ENDPOINT, "https://api.anthropic.com");
    }
}
