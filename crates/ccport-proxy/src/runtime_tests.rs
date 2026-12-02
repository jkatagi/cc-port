use std::{
    convert::Infallible,
    sync::atomic::{AtomicBool, Ordering},
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::State,
    response::IntoResponse,
    routing::{any, post},
};
use futures_util::{SinkExt, StreamExt, stream};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::{accept_async, tungstenite::Message};

use super::*;
use crate::{
    CodexTransport, CredentialRevision, CredentialStore, ImagePruning, IngressKey, OwnedBackend,
    ProfileName, ReasoningPortability, SecretString, StatePaths, StoredCredential,
};

const ACCESS: &str = "fixture-codex-access";
const REFRESH: &str = "fixture-codex-refresh";

pub(super) struct MemoryStore(Mutex<Option<StoredCredential>>);

impl MemoryStore {
    pub(super) fn valid() -> Self {
        Self(Mutex::new(Some(StoredCredential {
            revision: CredentialRevision(1),
            value: test_credential(ACCESS, REFRESH),
        })))
    }
}

impl CredentialStore for MemoryStore {
    fn load(&self, _: &CredentialProfileId) -> Result<Option<StoredCredential>, StoreError> {
        Ok(self.0.lock().unwrap().clone())
    }

    fn compare_and_swap(
        &self,
        _: &CredentialProfileId,
        expected: Option<CredentialRevision>,
        next: Option<CredentialValue>,
    ) -> Result<CredentialRevision, StoreError> {
        let mut current = self.0.lock().unwrap();
        if current.as_ref().map(|stored| stored.revision.clone()) != expected {
            return Err(StoreError::Conflict);
        }
        let revision = CredentialRevision(expected.map_or(1, |id| id.0 + 1));
        *current = next.map(|value| StoredCredential {
            revision: revision.clone(),
            value,
        });
        Ok(revision)
    }
}

fn test_credential(access: &str, refresh: &str) -> CredentialValue {
    CredentialValue::Codex {
        access: SecretString::from(access),
        refresh: SecretString::from(refresh),
        account_id: Some("fixture-account".into()),
        expires_at: SystemTime::now() + Duration::from_secs(3600),
    }
}

fn fixture(
    limit: usize,
    features: CodexFeatures,
    store: Arc<MemoryStore>,
) -> (ProxyRuntime, ProfileRoutingPolicy, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let mut config = RuntimeConfig::new(StatePaths {
        state_dir: temp.path().join("state"),
        diagnostics_dir: temp.path().join("errors"),
        codex_models_cache: None,
    });
    config.codex.max_concurrent = limit;
    let profile = CredentialProfileId::new("codex-owned").unwrap();
    config.credentials.push(CredentialBinding {
        profile: profile.clone(),
        provider: ProviderId::Codex,
        source: CredentialSource::Owned {
            backend: OwnedBackend::File,
        },
    });
    let runtime = ProxyRuntime::new(config)
        .unwrap()
        .with_codex_features(features);
    runtime.stores.lock().unwrap().insert(
        profile.clone(),
        Arc::new(
            CredentialCache::new(store, profile.clone())
                .with_process_lock(temp.path().join("credentials"), "codex"),
        ),
    );
    let policy = ProfileRoutingPolicy {
        name: ProfileName::new("codex").unwrap(),
        mode: RoutingMode::Single(ProviderId::Codex),
        allowed: [ProviderId::Codex].into(),
        bindings: [(ProviderId::Codex, profile)].into(),
        aliases: BTreeMap::new(),
        reasoning: ReasoningPortability::Off,
        images: ImagePruning::Off,
        openai_surface: true,
    };
    (runtime, policy, temp)
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(4))
        .build()
        .unwrap()
}

fn message(model: &str, streaming: bool) -> Value {
    json!({"model":model,"max_tokens":128,"stream":streaming,"messages":[{"role":"user","content":"a fixture"}]})
}

fn text_events(text: &str) -> Vec<Value> {
    vec![
        json!({"type":"response.created","response":{"id":"resp_fixture","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"m1","role":"assistant","content":[]}}),
        json!({"type":"response.output_text.delta","item_id":"m1","output_index":0,"content_index":0,"delta":text}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"m1","role":"assistant","content":[{"type":"output_text","text":text}]}}),
        json!({"type":"response.completed","response":{"id":"resp_fixture","status":"completed","usage":{"input_tokens":7,"output_tokens":2}}}),
    ]
}

fn sse(events: &[Value]) -> Bytes {
    Bytes::from(
        events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>(),
    )
}

#[derive(Clone)]
struct MockHttp {
    events: mpsc::UnboundedSender<(http::HeaderMap, Value)>,
    reject_upgrade: bool,
    hold: Arc<AtomicBool>,
}

async fn response_mock(
    State(state): State<MockHttp>,
    headers: http::HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    if headers.contains_key("upgrade") && state.reject_upgrade {
        return http::StatusCode::UPGRADE_REQUIRED.into_response();
    }
    let value: Value = serde_json::from_slice(&body).unwrap();
    let compact = value["input"].as_array().is_some_and(|items| {
        items
            .iter()
            .any(|item| item["type"] == "compaction_trigger")
    });
    state.events.send((headers, value)).unwrap();
    let events = if compact {
        vec![
            json!({"type":"response.output_item.done","item":{"type":"compaction","encrypted_content":"fixture-opaque"}}),
            json!({"type":"response.completed","response":{"id":"fixture-compact"}}),
        ]
    } else {
        text_events("fixture ok")
    };
    let body = if state.hold.swap(false, Ordering::SeqCst) {
        let first = stream::once(async move { Ok::<_, Infallible>(sse(&events[..3])) });
        Body::from_stream(first.chain(stream::pending::<Result<Bytes, Infallible>>()))
    } else {
        Body::from(sse(&events))
    };
    ([(http::header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

struct HttpFixture {
    endpoint: String,
    seen: mpsc::UnboundedReceiver<(http::HeaderMap, Value)>,
    hold: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for HttpFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn mock_http(reject_upgrade: bool) -> HttpFixture {
    let (events, seen) = mpsc::unbounded_channel();
    let hold = Arc::new(AtomicBool::new(false));
    let listener = TcpListener::bind(crate::DEFAULT_LISTEN_ADDR).await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/responses", any(response_mock))
        .with_state(MockHttp {
            events,
            reject_upgrade,
            hold: hold.clone(),
        });
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    HttpFixture {
        endpoint,
        seen,
        hold,
        task,
    }
}

async fn post_json(
    addr: SocketAddr,
    path: &str,
    key: &IngressKey,
    body: &Value,
) -> reqwest::Response {
    http()
        .post(format!("http://{addr}{path}"))
        .header(crate::INGRESS_HEADER, key.expose_secret())
        .json(body)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn messages_http_count_tokens_and_cross_surface_shared_permit() {
    let features = CodexFeatures {
        transport: CodexTransport::Http,
        ..CodexFeatures::default()
    };
    let (runtime, policy, _temp) = fixture(1, features, Arc::new(MemoryStore::valid()));
    let mut upstream = mock_http(false).await;
    let key = IngressKey::generate().unwrap();
    let mut proxy = runtime
        .start_codex(
            ProxyConfig::new(policy, key.clone()),
            upstream.endpoint.clone(),
        )
        .await
        .unwrap();
    let addr = proxy.addr();
    let cat = proxy.catalog();
    assert_eq!(
        cat.resolve("@codex/default").unwrap().public_id.as_str(),
        "codex:gpt-6.2-sol"
    );
    assert_eq!(
        cat.resolve("@codex/fast").unwrap().public_id.as_str(),
        "codex:gpt-6-luna"
    );
    let list: Value = http()
        .get(format!("http://{addr}/v1/models"))
        .header(crate::INGRESS_HEADER, key.expose_secret())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["data"].as_array().unwrap().len(), cat.entries().len());
    let body = message("codex:gpt-6.2-sol", false);
    let counted: Value = post_json(addr, "/v1/messages/count_tokens", &key, &body)
        .await
        .json()
        .await
        .unwrap();
    assert!(counted["input_tokens"].as_u64().unwrap() > 0);
    assert!(upstream.seen.try_recv().is_err());
    let buffered = post_json(addr, "/v1/messages", &key, &body).await;
    assert!(buffered.status().is_success());
    let result: Value = buffered.json().await.unwrap();
    assert_eq!(result["content"][0]["text"], "fixture ok");
    let (headers, request) = upstream.seen.recv().await.unwrap();
    assert!(!headers.contains_key(crate::INGRESS_HEADER));
    assert!(
        headers
            .get("authorization")
            .is_some_and(|h| h.as_bytes() == format!("Bearer {ACCESS}").as_bytes())
    );
    assert_eq!(request["model"], "gpt-6.2-sol");

    upstream.hold.store(true, Ordering::SeqCst);
    let pending = post_json(
        addr,
        "/v1/messages",
        &key,
        &message("codex:gpt-6.2-sol", true),
    )
    .await;
    assert!(pending.status().is_success());
    upstream.seen.recv().await.unwrap();
    let second_key = key.clone();
    let mut native = tokio::spawn(async move {
        post_json(
            addr,
            "/v1/responses",
            &second_key,
            &json!({"model":"codex:gpt-6.2-sol","input":"next", "stream":true}),
        )
        .await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(60), &mut native)
            .await
            .is_err()
    );
    assert!(upstream.seen.try_recv().is_err());
    drop(pending);
    let native = native.await.unwrap();
    assert!(native.status().is_success());
    assert!(native.text().await.unwrap().contains("fixture ok"));
    upstream.seen.recv().await.unwrap();

    let chat = post_json(
        addr,
        "/v1/chat/completions",
        &key,
        &json!({"model":"codex:gpt-6.2-sol","messages":[{"role":"user","content":"chat"}]}),
    )
    .await;
    assert!(chat.status().is_success());
    assert!(chat.text().await.unwrap().contains("fixture ok"));
    assert!(!proxy.shutdown(Duration::from_secs(1)).await.unwrap().forced);
}

#[tokio::test]
async fn auto_falls_back_only_on_ws_handshake_and_sse_terminates() {
    let (runtime, policy, _temp) =
        fixture(0, CodexFeatures::default(), Arc::new(MemoryStore::valid()));
    let mut upstream = mock_http(true).await;
    let key = IngressKey::generate().unwrap();
    let mut proxy = runtime
        .start_codex(
            ProxyConfig::new(policy, key.clone()),
            upstream.endpoint.clone(),
        )
        .await
        .unwrap();
    let body = post_json(
        proxy.addr(),
        "/v1/messages",
        &key,
        &message("codex:gpt-6-luna", true),
    )
    .await
    .text()
    .await
    .unwrap();
    assert!(body.contains("fixture ok"), "{body}");
    assert!(body.contains("message_stop"));
    assert_eq!(upstream.seen.recv().await.unwrap().1["model"], "gpt-6-luna");
    proxy.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn websocket_translates_frames_and_releases_permit_on_termination() {
    let features = CodexFeatures {
        transport: CodexTransport::WebSocket,
        ..CodexFeatures::default()
    };
    let (runtime, policy, _temp) = fixture(1, features, Arc::new(MemoryStore::valid()));
    let listener = TcpListener::bind(crate::DEFAULT_LISTEN_ADDR).await.unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let ws = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut remote = accept_async(socket).await.unwrap();
        let open = remote.next().await.unwrap().unwrap();
        let frame: Value = serde_json::from_str(open.to_text().unwrap()).unwrap();
        assert_eq!(frame["type"], "response.create");
        for event in text_events("from websocket") {
            remote.send(Message::Text(event.to_string())).await.unwrap();
        }
    });
    let key = IngressKey::generate().unwrap();
    let mut proxy = runtime
        .start_codex(ProxyConfig::new(policy, key.clone()), endpoint)
        .await
        .unwrap();
    let received = post_json(
        proxy.addr(),
        "/v1/messages",
        &key,
        &message("codex:gpt-6.2-sol", true),
    )
    .await
    .text()
    .await
    .unwrap();
    assert!(received.contains("from websocket"), "{received}");
    assert!(received.contains("message_stop"));
    ws.await.unwrap();
    let token = tokio_util::sync::CancellationToken::new();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), runtime.budget.acquire(&token))
            .await
            .unwrap()
            .is_ok()
    );
    proxy.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn full_lane_tools_and_opt_in_native_compact_share_one_slot() {
    let features = CodexFeatures {
        transport: CodexTransport::Http,
        full_lane: true,
        server_compaction: true,
        ..CodexFeatures::default()
    };
    let (runtime, policy, _temp) = fixture(1, features, Arc::new(MemoryStore::valid()));
    let mut upstream = mock_http(false).await;
    let key = IngressKey::generate().unwrap();
    let mut proxy = runtime
        .start_codex(
            ProxyConfig::new(policy, key.clone()),
            upstream.endpoint.clone(),
        )
        .await
        .unwrap();
    let request = json!({
        "model":"codex:gpt-6.2-sol", "max_tokens": 128,
        "tools": [{"name":"FixtureTool", "input_schema":{"type":"object", "properties":{"name":{"type":"string", "pattern":r"\p{L}+"}}}}],
        "messages":[
            {"role":"user","content":"use the fixture"},
            {"role":"assistant","content":[{"type":"tool_use","id":"fixture-call","name":"FixtureTool","input":{"name":"input"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"fixture-call","content":"fixture result"}]}
        ]
    });
    let response = post_json(proxy.addr(), "/v1/messages", &key, &request).await;
    assert!(response.status().is_success());
    let (_, upstream_request) = upstream.seen.recv().await.unwrap();
    assert!(upstream_request["tools"].is_array());
    assert!(
        upstream_request
            .pointer("/tools/0/parameters/properties/name/pattern")
            .is_none()
    );
    let items = upstream_request["input"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|item| item["type"] == "function_call" && item["call_id"] == "fixture-call")
    );
    assert!(items.iter().any(|item| item["type"] == "function_call_output" && item["call_id"] == "fixture-call"));

    let mut compact = message("codex:gpt-6.2-sol", false);
    compact["messages"] = json!([
        {"role":"user", "content":"before compact"},
        {"role":"assistant", "content":"previous answer"},
        {"role":"user", "content":"CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.\nYour task is to create a detailed summary of the conversation so far"},
        {"role":"system", "content":"Hook success"}
    ]);
    let response = http()
        .post(format!("http://{}/v1/messages", proxy.addr()))
        .header(crate::INGRESS_HEADER, key.expose_secret())
        .header(
            crate::request_identity::CLAUDE_SESSION_HEADER,
            "fixture-session",
        )
        .json(&compact)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let (_, first) = upstream.seen.recv().await.unwrap();
    let (_, second) = upstream.seen.recv().await.unwrap();
    assert!(
        first["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "compaction_trigger")
    );
    assert!(
        !second["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "compaction_trigger")
    );
    proxy.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn forced_shutdown_stops_upstream_stream_and_restores_capacity() {
    let features = CodexFeatures {
        transport: CodexTransport::Http,
        ..CodexFeatures::default()
    };
    let (runtime, policy, _temp) = fixture(1, features, Arc::new(MemoryStore::valid()));
    let mut upstream = mock_http(false).await;
    let listener = TcpListener::bind(crate::DEFAULT_LISTEN_ADDR).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let key = IngressKey::generate().unwrap();
    let mut config = ProxyConfig::new(policy, key.clone());
    config.bind = ListenSpec::Listener(listener);
    let mut proxy = runtime
        .start_codex(config, upstream.endpoint.clone())
        .await
        .unwrap();
    assert_eq!(proxy.addr(), addr);
    upstream.hold.store(true, Ordering::SeqCst);
    let pending = post_json(
        addr,
        "/v1/messages",
        &key,
        &message("codex:gpt-6.2-sol", true),
    )
    .await;
    assert!(pending.status().is_success());
    upstream.seen.recv().await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), proxy.shutdown(Duration::ZERO))
            .await
            .unwrap()
            .unwrap()
            .forced
    );
    assert!(proxy.wait().await.unwrap().forced);
    let token = tokio_util::sync::CancellationToken::new();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), runtime.budget.acquire(&token))
            .await
            .unwrap()
            .is_ok()
    );
    drop(pending);
}

#[tokio::test]
async fn credential_replacement_cannot_reuse_a_previous_account() {
    let store = Arc::new(MemoryStore::valid());
    let profile = CredentialProfileId::new("fixture").unwrap();
    let cache = Arc::new(CredentialCache::new(store.clone(), profile.clone()));
    let manager = CodexAuthManager::new(cache.clone(), true).unwrap();
    let (_, identity) = manager.dispatch_scope().await.unwrap();
    let rejected = manager.get_auth_for(Some(identity)).await.unwrap();
    let mut credential = test_credential("fixture-alternate-access", "");
    if let CredentialValue::Codex { account_id, .. } = &mut credential {
        *account_id = Some("fixture-alternate-account".into());
    }
    store
        .compare_and_swap(&profile, Some(CredentialRevision(1)), Some(credential))
        .unwrap();
    assert!(manager.force_refresh(&rejected).await.is_err());
    assert!(manager.get_auth_for(Some(identity)).await.is_err());
    assert!(manager.get_auth_for(None).await.is_ok());
}

#[tokio::test]
async fn rejected_token_reloads_then_refreshes_once_and_updates_cache() {
    let store = Arc::new(MemoryStore::valid());
    let listener = TcpListener::bind(crate::DEFAULT_LISTEN_ADDR).await.unwrap();
    let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
    let (tx, mut events) = mpsc::unbounded_channel();
    let app = Router::new().route("/token",post(move |body: Bytes| {
        let tx = tx.clone();
        async move {
            let encoded = std::str::from_utf8(&body).unwrap();
            assert!(encoded.contains("grant_type=refresh_token"));
            assert!(encoded.contains(REFRESH));
            tx.send(()).unwrap();
            Json(json!({"access_token":"fixture-new-access", "refresh_token":"fixture-new-refresh", "expires_in":3600}))
        }
    }));
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let temp = tempfile::tempdir().unwrap();
    let profile = CredentialProfileId::new("fixture").unwrap();
    let managers = [store.clone(), store].map(|store| {
        let cache = CredentialCache::new(store, profile.clone())
            .with_process_lock(temp.path().join("credentials"), "codex");
        CodexAuthManager::new(Arc::new(cache), false)
            .unwrap()
            .test_endpoint(endpoint.clone())
    });
    let rejected = managers[0].get_auth().await.unwrap();
    let other_rejected = managers[1].get_auth().await.unwrap();
    assert!(rejected.access() == ACCESS);
    let (first, second) = tokio::join!(
        managers[0].force_refresh(&rejected),
        managers[1].force_refresh(&other_rejected)
    );
    assert!(first.unwrap().access() == "fixture-new-access");
    assert!(second.unwrap().access() == "fixture-new-access");
    assert!(managers[0].get_auth().await.unwrap().access() == "fixture-new-access");
    assert!(events.try_recv().is_ok());
    assert!(events.try_recv().is_err());
    task.abort();
}
