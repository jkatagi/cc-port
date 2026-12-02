use axum::{Json, Router, body::Bytes, routing::post};
use http::StatusCode;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::tests::seed_openai;
use super::*;
use crate::{
    ImagePruning, IngressKey, OwnedBackend, ReasoningPortability, SecretString, StatePaths,
};

fn runtime(temp: &tempfile::TempDir, mode: RoutingMode) -> (ProxyRuntime, ProfileRoutingPolicy) {
    let mut config = RuntimeConfig::new(StatePaths {
        state_dir: temp.path().join("state"),
        diagnostics_dir: temp.path().join("errors"),
    });
    let allowed: BTreeSet<_> = match mode {
        RoutingMode::Mixed => [ProviderId::Claude, ProviderId::OpenAi, ProviderId::Glm].into(),
        RoutingMode::Single(provider) => [provider].into(),
    };
    for &provider in &allowed {
        let profile = CredentialProfileId::new(format!("fixture-{provider}")).unwrap();
        let source = match provider {
            ProviderId::Claude => CredentialSource::ClaudeClient,
            ProviderId::OpenAi => CredentialSource::Owned {
                backend: OwnedBackend::File,
            },
            ProviderId::Glm => CredentialSource::EphemeralGlm {
                key: Some(SecretString::from("fixture-glm-key")),
            },
        };
        config.credentials.push(CredentialBinding {
            profile,
            provider,
            source,
        });
    }
    let policy = ProfileRoutingPolicy {
        name: ProfileName::new("fixture").unwrap(),
        mode,
        allowed,
        bindings: config
            .credentials
            .iter()
            .map(|entry| (entry.provider, entry.profile.clone()))
            .collect(),
        aliases: BTreeMap::new(),
        reasoning: if mode == RoutingMode::Mixed {
            ReasoningPortability::VerifiedProviderSummary
        } else {
            ReasoningPortability::Off
        },
        images: ImagePruning::Off,
    };
    let runtime = ProxyRuntime::new(config).unwrap();
    (runtime, policy)
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

async fn mock(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(crate::DEFAULT_LISTEN_ADDR).await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, task)
}

async fn send(
    proxy: &ProxyHandle,
    key: &IngressKey,
    path: &str,
    body: &Value,
) -> reqwest::Response {
    http()
        .post(format!("http://{}{path}", proxy.addr()))
        .header(crate::INGRESS_HEADER, key.expose_secret())
        .header(
            crate::request_identity::CLAUDE_SESSION_HEADER,
            "fixture-session",
        )
        .header("authorization", "Bearer fixture-claude-key")
        .json(body)
        .send()
        .await
        .unwrap()
}

fn sse(items: &[Value]) -> String {
    items
        .iter()
        .map(|item| format!("data: {item}\n\n"))
        .collect()
}

fn response_events() -> Vec<Value> {
    vec![
        json!({"type":"response.created","response":{"id":"fixture-response","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"fixture-reason"}}),
        json!({"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"fixture verified summary"}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"fixture-reason","encrypted_content":"fixture-encrypted"}}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"type":"message","id":"fixture-msg","role":"assistant","content":[]}}),
        json!({"type":"response.output_text.delta","item_id":"fixture-msg","output_index":1,"content_index":0,"delta":"fixture reply"}),
        json!({"type":"response.output_item.done","output_index":1,"item":{"type":"message","id":"fixture-msg","role":"assistant","content":[{"type":"output_text","text":"fixture reply"}]}}),
        json!({"type":"response.completed","response":{"id":"fixture-response","status":"completed","usage":{"input_tokens":12,"output_tokens":2}}}),
    ]
}

fn message(model: &str, messages: Value) -> Value {
    json!({"model":model,"max_tokens":128,"messages":messages})
}

#[tokio::test]
async fn shared_breaker_counts_transient_upstream_failures_but_not_request_errors() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let temp = tempfile::tempdir().unwrap();
    let (runtime, policy) = runtime(&temp, RoutingMode::Single(ProviderId::Glm));
    let received = Arc::new(AtomicUsize::new(0));
    let observer = received.clone();
    let app = Router::new().route(
        "/api/anthropic/v1/messages",
        post(move || {
            let observer = observer.clone();
            async move {
                let status = if observer.fetch_add(1, Ordering::SeqCst) < 3 {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                };
                (status, "fixture raw upstream error")
            }
        }),
    );
    let (base, task) = mock(app).await;
    let a = IngressKey::generate().unwrap();
    let b = IngressKey::generate().unwrap();
    let mut first = runtime
        .start_with_endpoint(
            ProxyConfig::new(policy.clone(), a.clone()),
            Some(format!("{base}/api/anthropic")),
        )
        .await
        .unwrap();
    let mut second = runtime
        .start_with_endpoint(
            ProxyConfig::new(policy, b.clone()),
            Some(format!("{base}/api/anthropic")),
        )
        .await
        .unwrap();
    let body = message("glm:glm-5.4", json!([{"role":"user","content":"fixture"}]));
    for _ in 0..3 {
        let rejected = send(&first, &a, "/v1/messages", &body).await;
        assert_eq!(rejected.status(), 400);
        assert!(
            !rejected
                .text()
                .await
                .unwrap()
                .contains("fixture raw upstream error")
        );
    }
    for _ in 0..3 {
        let unavailable = send(&first, &a, "/v1/messages", &body).await;
        assert_eq!(unavailable.status(), 503);
        assert!(
            !unavailable
                .text()
                .await
                .unwrap()
                .contains("fixture raw upstream error")
        );
    }
    let rejected = send(&second, &b, "/v1/messages", &body).await;
    assert_eq!(rejected.status().as_u16(), 529);
    assert!(rejected.headers().contains_key(http::header::RETRY_AFTER));
    assert_eq!(received.load(Ordering::SeqCst), 6);
    first.shutdown(Duration::from_secs(1)).await.unwrap();
    second.shutdown(Duration::from_secs(1)).await.unwrap();
    task.abort();
}

#[tokio::test]
async fn single_glm_rejects_foreign_state_before_sending_a_request() {
    let temp = tempfile::tempdir().unwrap();
    let (runtime, policy) = runtime(&temp, RoutingMode::Single(ProviderId::Glm));
    let (sent, mut seen) = mpsc::unbounded_channel::<Value>();
    let app = Router::new().route(
        "/api/anthropic/v1/messages",
        post(move |body: Bytes| {
            sent.send(serde_json::from_slice(&body).unwrap()).unwrap();
            std::future::ready(Json(json!({
                "type":"message", "role":"assistant",
                "content":[{"type":"text","text":"fixture reply"}], "stop_reason":"end_turn"
            })))
        }),
    );
    let (base, task) = mock(app).await;
    let key = IngressKey::generate().unwrap();
    let mut proxy = runtime
        .start_with_endpoint(
            ProxyConfig::new(policy, key.clone()),
            Some(format!("{base}/api/anthropic")),
        )
        .await
        .unwrap();
    let model = "glm:glm-5.4";
    let base_request = message(model, json!([{"role":"user","content":"fixture"}]));
    for (field, value) in [
        (
            "mcp_servers",
            json!([{"type":"url","name":"fixture","url":"https://example.invalid/sse","authorization_token":"unit-test-placeholder"}]),
        ),
        (
            "mcp_toolsets",
            json!([{"type":"mcp_toolset","mcp_server_name":"fixture"}]),
        ),
        ("encrypted_content", json!("fixture-opaque")),
        ("previous_response_id", json!("fixture-response")),
        ("container", json!("fixture-container")),
        ("thread", json!({"type":"continue","id":"fixture-thread"})),
        ("provider_state", json!({"fixture":"state"})),
        ("provider_options", json!({"fixture":"options"})),
    ] {
        let mut body = base_request.clone();
        body[field] = value;
        let rejected = send(&proxy, &key, "/v1/messages", &body).await;
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST, "{field}");
        assert_eq!(
            rejected.json::<Value>().await.unwrap()["error"]["code"],
            "unsupported_capability",
            "{field}"
        );
    }
    let mut file_request = base_request.clone();
    file_request["messages"][0]["content"] = json!([{
        "type":"document", "source":{"type":"file", "file_id":"fixture-file"}
    }]);
    let rejected = send(&proxy, &key, "/v1/messages", &file_request).await;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        rejected.json::<Value>().await.unwrap()["error"]["code"],
        "unsupported_capability"
    );

    let with_tool_result = |part: Value| {
        message(
            model,
            json!([
                {"role":"user","content":"fixture"},
                {"role":"assistant","content":[{"type":"tool_use","id":"fixture-call","name":"FixtureTool","input":{"signature":"ordinary tool input"}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"fixture-call","content":[part]}]}
            ]),
        )
    };
    for part in [
        json!({"type":"thinking", "thinking":"private fixture", "signature":"fixture-native-signature"}),
        json!({"type":"redacted_thinking", "data":"fixture-redacted"}),
        json!({"type":"opaque", "encrypted_content":"fixture-encrypted"}),
        json!({"type":"nested", "content":[{"type":"fixture-opaque", "signature":"fixture-native-signature"}]}),
    ] {
        let body = with_tool_result(part);
        assert_eq!(
            send(&proxy, &key, "/v1/messages", &body).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert!(seen.try_recv().is_err());

    let allowed = with_tool_result(json!({"type":"text", "text":"ordinary tool output"}));
    assert_eq!(
        send(&proxy, &key, "/v1/messages", &allowed).await.status(),
        StatusCode::OK
    );
    let forwarded = seen.try_recv().unwrap();
    assert_eq!(
        forwarded
            .pointer("/messages/1/content/0/input/signature")
            .unwrap(),
        "ordinary tool input"
    );
    assert_eq!(
        forwarded
            .pointer("/messages/2/content/0/content/0/text")
            .unwrap(),
        "ordinary tool output"
    );
    proxy.shutdown(Duration::from_secs(1)).await.unwrap();
    task.abort();
}

#[tokio::test]
async fn mixed_anthropic_envelope_is_preserved_only_for_claude() {
    let temp = tempfile::tempdir().unwrap();
    let (runtime, policy) = runtime(&temp, RoutingMode::Mixed);
    seed_openai(&runtime, &policy, true).await;
    let (sent, mut seen) = mpsc::unbounded_channel();
    let claude = sent.clone();
    let openai = sent.clone();
    let messages_reply = || {
        Json(json!({
            "type":"message", "role":"assistant",
            "content":[{"type":"text","text":"fixture reply"}], "stop_reason":"end_turn"
        }))
    };
    let app = Router::new()
        .route(
            "/v1/messages",
            post(move |uri: http::Uri, body: Bytes| {
                assert_eq!(uri.query(), Some("beta=true"));
                claude.send((ProviderId::Claude, body)).unwrap();
                std::future::ready((
                    [("anthropic-ratelimit-unified-status", "allowed")],
                    messages_reply(),
                ))
            }),
        )
        .route(
            "/responses",
            post(move |body: Bytes| {
                openai.send((ProviderId::OpenAi, body)).unwrap();
                std::future::ready((
                    [(http::header::CONTENT_TYPE, "text/event-stream")],
                    sse(&response_events()),
                ))
            }),
        )
        .route(
            "/api/anthropic/v1/messages",
            post(move |body: Bytes| {
                sent.send((ProviderId::Glm, body)).unwrap();
                std::future::ready(messages_reply())
            }),
        );
    let (base, task) = mock(app).await;
    let endpoints = [
        (ProviderId::Claude, base.clone()),
        (ProviderId::OpenAi, format!("{base}/responses")),
        (ProviderId::Glm, format!("{base}/api/anthropic")),
    ]
    .into();
    let key = IngressKey::generate().unwrap();
    let mut proxy = runtime
        .start_with_endpoints(
            ProxyConfig::for_managed_launch(policy, key.clone()),
            endpoints,
        )
        .await
        .unwrap();

    // Use noncanonical whitespace and key order to detect reserialization.
    let raw = br#"{
       "model": "claude-opus-5-5", "max_tokens": 128,
       "metadata": { "user_id": "fixture-user" },
       "messages": [{"role":"user","content":"fixture"}],
       "context_management": { "edits": [{"type":"clear_tool_uses_20250919"}] },
       "mcp_servers": [{"type":"url","name":"fixture","url":"https://example.invalid/sse"}],
       "mcp_toolsets": [{"type":"mcp_toolset","mcp_server_name":"fixture"}]
    }"#;
    let response = http()
        .post(format!("http://{}/v1/messages?beta=true", proxy.addr()))
        .header(crate::INGRESS_HEADER, key.expose_secret())
        .header(
            crate::request_identity::CLAUDE_SESSION_HEADER,
            "fixture-session",
        )
        .header("authorization", "Bearer fixture-claude-key")
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(raw.as_slice())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key("x-ccport-history-adapted"));
    assert_eq!(
        response.headers()["anthropic-ratelimit-unified-status"],
        "allowed"
    );
    response.bytes().await.unwrap();
    let (provider, original) = seen.try_recv().unwrap();
    assert_eq!(provider, ProviderId::Claude);
    assert_eq!(&original[..], raw);

    let mut native: Value = serde_json::from_slice(raw).unwrap();
    native.as_object_mut().unwrap().remove("mcp_servers");
    native.as_object_mut().unwrap().remove("mcp_toolsets");
    for (provider, model) in [
        (ProviderId::OpenAi, "openai:gpt-fixture-z"),
        (ProviderId::Glm, "glm:glm-5.4"),
    ] {
        native["model"] = json!(model);
        let response = send(&proxy, &key, "/v1/messages", &native).await;
        assert_eq!(response.status(), StatusCode::OK, "{model}");
        assert_eq!(response.headers()["x-ccport-history-adapted"], "1");
        response.bytes().await.unwrap();
        let (destination, wire) = seen.try_recv().unwrap();
        assert_eq!(destination, provider);
        let wire: Value = serde_json::from_slice(&wire).unwrap();
        assert!(wire.get("context_management").is_none(), "{model}");
        assert!(wire.get("metadata").is_none(), "{model}");
    }

    for model in ["claude-opus-5-5", "openai:gpt-fixture-z", "glm:glm-5.4"] {
        native["model"] = json!(model);
        let mut forbidden = vec![
            "encrypted_content",
            "previous_response_id",
            "container",
            "thread",
            "provider_state",
            "provider_options",
        ];
        if model != "claude-opus-5-5" {
            forbidden.extend(["mcp_servers", "mcp_toolsets"]);
        }
        for field in forbidden {
            let mut body = native.clone();
            body[field] = json!({"fixture":"provider-specific state"});
            let response = send(&proxy, &key, "/v1/messages", &body).await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "{model}: {field}"
            );
            assert_eq!(
                response.json::<Value>().await.unwrap()["error"]["code"],
                "unsupported_capability"
            );
        }
        let mut body = native.clone();
        body["messages"][0]["content"] = json!([{
            "type":"document", "source":{"type":"file","file_id":"fixture-unverified-file"}
        }]);
        let response = send(&proxy, &key, "/v1/messages", &body).await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "{model}: file_id"
        );
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["code"],
            "unsupported_capability"
        );
    }
    assert!(seen.try_recv().is_err());
    proxy.shutdown(Duration::from_secs(1)).await.unwrap();
    task.abort();
}

#[tokio::test]
async fn mixed_routes_preserve_only_proven_native_history() {
    let temp = tempfile::tempdir().unwrap();
    let (runtime, policy) = runtime(&temp, RoutingMode::Mixed);
    seed_openai(&runtime, &policy, true).await;
    let native_thinking = json!({"type":"thinking","thinking":"fixture Claude native","signature":"fixture-Claude-signature"});
    let empty = json!({"type":"text","text":"fixture reply"});
    let (claude_tx, mut claude_rx) = mpsc::unbounded_channel::<Value>();
    let native = native_thinking.clone();
    let ordinary = empty.clone();
    let (claude_base,claude_task) = mock(Router::new().route("/v1/messages",post(move |body:Bytes| {
        claude_tx.send(serde_json::from_slice(&body).unwrap()).unwrap();
        std::future::ready(Json(json!({"type":"message","role":"assistant","content":[native,ordinary],"stop_reason":"end_turn"})))
    }))).await;
    let (openai_tx, mut openai_rx) = mpsc::unbounded_channel::<Value>();
    let (openai_base, openai_task) = mock(Router::new().route(
        "/responses",
        post(move |body: Bytes| {
            openai_tx
                .send(serde_json::from_slice(&body).unwrap())
                .unwrap();
            std::future::ready((
                [(http::header::CONTENT_TYPE, "text/event-stream")],
                sse(&response_events()),
            ))
        }),
    ))
    .await;
    let (glm_tx, mut glm_rx) = mpsc::unbounded_channel::<Value>();
    let (glm_base,glm_task) = mock(Router::new().route("/api/anthropic/v1/messages",post(move |body:Bytes| {
        glm_tx.send(serde_json::from_slice(&body).unwrap()).unwrap();
        std::future::ready(Json(json!({"type":"message","role":"assistant","content":[{"type":"text","text":"fixture GLM reply"}],"stop_reason":"end_turn"})))
    }))).await;
    let key = IngressKey::generate().unwrap();
    let endpoints = [
        (ProviderId::Claude, claude_base),
        (ProviderId::OpenAi, format!("{openai_base}/responses")),
        (ProviderId::Glm, format!("{glm_base}/api/anthropic")),
    ]
    .into();
    let mut proxy = runtime
        .start_with_endpoints(
            ProxyConfig::for_managed_launch(policy, key.clone()),
            endpoints,
        )
        .await
        .unwrap();
    let claude = "claude-opus-5-5";
    let user = json!({"role":"user","content":"fixture user"});
    let first = send(
        &proxy,
        &key,
        "/v1/messages",
        &message(claude, json!([user])),
    )
    .await;
    assert!(first.status().is_success());
    let _: Value = first.json().await.unwrap();
    claude_rx.recv().await.unwrap();
    let history = json!([user,{"role":"assistant","content":[native_thinking,empty,{"type":"redacted_thinking","data":"fixture-redacted"},{"type":"reasoning","encrypted_content":"fixture-opaque"}]},{"role":"user","content":"switch"}]);
    let second = send(
        &proxy,
        &key,
        "/v1/messages",
        &message("openai:gpt-fixture-z", history),
    )
    .await;
    assert!(second.status().is_success());
    let openai_reply: Value = second.json().await.unwrap();
    let upstream_openai = openai_rx.recv().await.unwrap().to_string();
    for marker in [
        "fixture Claude native",
        "fixture-redacted",
        "fixture-opaque",
    ] {
        assert!(!upstream_openai.contains(marker));
    }
    assert!(
        !openai_reply
            .to_string()
            .contains("fixture verified summary")
    );
    let history = json!([user,{"role":"assistant","content":[empty,{"type":"thinking","thinking":"fixture forged","signature":"ccp:foreign"}]},{"role":"user","content":"switch"}]);
    let third = send(
        &proxy,
        &key,
        "/v1/messages",
        &message("glm:glm-5.4", history.clone()),
    )
    .await;
    assert!(third.status().is_success());
    let _ = third.bytes().await.unwrap();
    let upstream = glm_rx.recv().await.unwrap();
    let upstream = upstream.to_string();
    for marker in ["ccp:foreign", "fixture forged", "fixture-encrypted"] {
        assert!(!upstream.contains(marker));
    }
    let mut restored = history;
    restored[1]["content"]
        .as_array_mut()
        .unwrap()
        .push(native_thinking);
    let fourth = send(&proxy, &key, "/v1/messages", &message(claude, restored)).await;
    assert!(fourth.status().is_success());
    let _ = fourth.bytes().await.unwrap();
    let upstream = claude_rx.recv().await.unwrap().to_string();
    assert!(upstream.contains("fixture-Claude-signature"));
    assert!(!upstream.contains("ccp:foreign"));

    let oversized = message(
        "glm:glm-5-turbo",
        json!([{"role":"user","content":" letter".repeat(205000)}]),
    );
    let failure = send(&proxy, &key, "/v1/messages", &oversized).await;
    assert_eq!(failure.status(), StatusCode::BAD_REQUEST);
    assert!(failure.text().await.unwrap().contains("prompt is too long"));
    assert!(glm_rx.try_recv().is_err());
    proxy.shutdown(Duration::from_secs(2)).await.unwrap();
    for task in [claude_task, openai_task, glm_task] {
        task.abort();
    }
}
