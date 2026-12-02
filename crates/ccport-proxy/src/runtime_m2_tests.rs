use std::{convert::Infallible, time::Duration};

use axum::{
    Router,
    body::{Body, Bytes},
    response::IntoResponse,
    routing::post,
};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::*;
use crate::{
    AuthEvent, ImagePruning, IngressKey, OwnedBackend, ReasoningPortability, SecretString,
    StatePaths,
};

const DUMMY: &str = "unit-test-placeholder";

fn fixture(
    temp: &tempfile::TempDir,
    provider: ProviderId,
    source: CredentialSource,
) -> (RuntimeConfig, ProfileRoutingPolicy, CredentialProfileId) {
    let profile = CredentialProfileId::new(format!("fixture-{provider}")).unwrap();
    let mut cfg = RuntimeConfig::new(StatePaths {
        state_dir: temp.path().join("state"),
        diagnostics_dir: temp.path().join("errors"),
        codex_models_cache: None,
    });
    cfg.credentials.push(CredentialBinding {
        profile: profile.clone(),
        provider,
        source,
    });
    let policy = ProfileRoutingPolicy {
        name: ProfileName::new(provider.as_str()).unwrap(),
        mode: RoutingMode::Single(provider),
        allowed: [provider].into(),
        bindings: [(provider, profile.clone())].into(),
        aliases: BTreeMap::new(),
        reasoning: ReasoningPortability::Off,
        images: ImagePruning::Off,
        openai_surface: false,
    };
    (cfg, policy, profile)
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap()
}

fn models(
    client: &reqwest::Client,
    proxy: &ProxyHandle,
    key: &IngressKey,
    query: &str,
) -> reqwest::RequestBuilder {
    client
        .get(format!("http://{}/v1/models{query}", proxy.addr()))
        .header(crate::INGRESS_HEADER, key.expose_secret())
}

fn request(
    client: &reqwest::Client,
    proxy: &ProxyHandle,
    key: &IngressKey,
    path: &str,
) -> reqwest::RequestBuilder {
    client
        .post(format!("http://{}{path}", proxy.addr()))
        .header(crate::INGRESS_HEADER, key.expose_secret())
}

async fn run_mock(app: Router, prefix: &str) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(crate::DEFAULT_LISTEN_ADDR).await.unwrap();
    let endpoint = format!("http://{}{prefix}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (endpoint, task)
}

#[tokio::test]
async fn codex_local_list_count_and_generate_share_selection_and_generation() {
    let temp = tempfile::tempdir().unwrap();
    let (mut config, policy, _) = fixture(
        &temp,
        ProviderId::Codex,
        CredentialSource::Owned {
            backend: OwnedBackend::File,
        },
    );
    let cache_path = temp.path().join("models_cache.json");
    config.paths.codex_models_cache = Some(cache_path.clone());
    std::fs::write(&cache_path, serde_json::to_vec(&json!({"models":[
        {"slug":"gpt-fixture-new", "supported_in_api":true, "visibility":"list", "use_responses_lite": true},
        {"slug":"gpt-fixture-hidden", "supported_in_api":true, "visibility":"hide"},
        {"slug":"gpt-fixture-user-only", "supported_in_api":false, "visibility":"list"}
    ]})).unwrap()).unwrap();
    let runtime = ProxyRuntime::new(config).unwrap();
    let client = http();
    let key = IngressKey::generate().unwrap();
    let snapshot = runtime
        .catalog(&ResolveOptions {
            routing: policy.clone(),
        })
        .await
        .unwrap();
    let new = snapshot.resolve("gpt-fixture-new").unwrap();
    assert_eq!(new.source, crate::ModelSource::CodexLocal);
    assert_eq!(new.lane, crate::ModelLane::CodexResponsesLite);
    assert_eq!(new.availability, ModelAvailability::NeedsCredential);
    assert!(snapshot.resolve("codex:gpt-fixture-hidden").is_err());
    assert!(snapshot.resolve("codex:gpt-fixture-user-only").is_err());
    let mut proxy = runtime
        .start(ProxyConfig::new(policy.clone(), key.clone()))
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&snapshot, &proxy.catalog()));
    let list: Value = models(&client, &proxy, &key, "?limit=1000")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["generation"], snapshot.generation());
    let entries = list["data"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|entry| entry["id"] == "codex:gpt-fixture-new")
    );
    assert!(
        !entries
            .iter()
            .any(|entry| entry["id"] == "codex:gpt-fixture-hidden")
    );
    let first = list["first_id"].as_str().unwrap();
    let next: Value = models(&client, &proxy, &key, &format!("?after_id={first}&limit=1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let next_id = next["first_id"].as_str().unwrap();
    assert_eq!(next["data"].as_array().unwrap().len(), 1);
    assert_ne!(next_id, first);
    let prev: Value = models(
        &client,
        &proxy,
        &key,
        &format!("?before_id={next_id}&limit=1"),
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(prev["first_id"], first);
    for query in [
        "?after_id=codex:gpt-fixture-hidden",
        "?limit=0",
        "?limit=1001",
        "?limit=2&limit=1",
        "?before_id=a&after_id=b",
    ] {
        assert_eq!(
            models(&client, &proxy, &key, query)
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
    }
    let body =
        json!({"model":"codex:gpt-fixture-new", "messages":[{"role":"user","content":"sample"}]});
    let count = request(&client, &proxy, &key, "/v1/messages/count_tokens")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(count.status(), 200);
    // Dispatch uses the same entry. Without credentials, it returns 401 before any network request.
    let generation = request(&client, &proxy, &key, "/v1/messages")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(generation.status(), 401);
    for id in ["codex:gpt-fixture-hidden", "glm:glm-5.4", "claude-opus-5-5"] {
        for path in ["/v1/messages", "/v1/messages/count_tokens"] {
            assert_eq!(
                request(&client, &proxy, &key, path)
                    .json(&json!({"model":id,"messages":[]}))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                404
            );
        }
    }
    let mut collision = policy;
    collision.aliases.insert(
        "gpt-5.5".into(),
        PublicModelId::new("codex:gpt-5.4").unwrap(),
    );
    assert!(
        runtime
            .catalog(&ResolveOptions { routing: collision })
            .await
            .is_err()
    );
    proxy.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn claude_relay_can_deliver_first_event_and_never_rewrites_request_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let (cfg, policy, _) = fixture(&temp, ProviderId::Claude, CredentialSource::ClaudeClient);
    let runtime = ProxyRuntime::new(cfg)
        .unwrap()
        .with_claude_models([PublicModelId::new("claude-opus-fixture").unwrap()])
        .unwrap();
    let (seen_tx, mut seen) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/v1/messages",
        post(
            move |uri: http::Uri, headers: http::HeaderMap, bytes: Bytes| {
                let seen_tx = seen_tx.clone();
                async move {
                    seen_tx.send((uri, headers, bytes)).unwrap();
                    let lead = Bytes::from_static(b"event: ping\ndata: {\"type\":\"ping\"}\n\n");
                    let body = Body::from_stream(
                        stream::once(async move { Ok::<_, Infallible>(lead) })
                            .chain(stream::pending::<Result<Bytes, Infallible>>()),
                    );
                    ([(http::header::CONTENT_TYPE, "text/event-stream")], body).into_response()
                }
            },
        ),
    );
    let (endpoint, upstream) = run_mock(app, "").await;
    let key = IngressKey::generate().unwrap();
    let mut proxy = runtime
        .start_with_endpoint(ProxyConfig::new(policy, key.clone()), Some(endpoint))
        .await
        .unwrap();
    let client = http();
    assert_eq!(
        proxy.catalog().resolve("@claude/main").unwrap().upstream_id,
        "claude-opus-fixture"
    );
    let raw = br#"{"stream":true, "messages": [{"role":"user", "content":"hello"}], "model": "claude-opus-fixture"}"#;
    let mut reply = request(&client, &proxy, &key, "/v1/messages?beta=a%2Fb")
        .header("authorization", format!("Bearer {DUMMY}"))
        .header("content-type", "application/json")
        .header("anthropic-beta", "fixture-beta")
        .header("cookie", "fixture-cookie")
        .body(raw.as_slice())
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 200);
    assert!(
        reply
            .chunk()
            .await
            .unwrap()
            .unwrap()
            .as_ref()
            .starts_with(b"event: ping")
    );
    let (uri, headers, body) = seen.recv().await.unwrap();
    assert_eq!(uri.query(), Some("beta=a%2Fb"));
    assert_eq!(body.as_ref(), raw);
    assert_eq!(headers["anthropic-beta"], "fixture-beta");
    assert!(!headers.contains_key(crate::INGRESS_HEADER));
    assert!(!headers.contains_key("cookie"));
    let wrong = request(&client, &proxy, &key, "/v1/messages")
        .header("authorization", format!("Bearer {DUMMY}"))
        .body("{\"model\":\"claude-unlisted\",\"model\":\"claude-opus-fixture\"}")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 400);
    assert!(seen.try_recv().is_err());
    assert!(proxy.shutdown(Duration::ZERO).await.unwrap().forced);
    upstream.abort();
}

#[tokio::test]
async fn glm_gateway_keeps_auth_separate_and_normalizes_stream_error() {
    let temp = tempfile::tempdir().unwrap();
    let (cfg, policy, _) = fixture(
        &temp,
        ProviderId::Glm,
        CredentialSource::EphemeralGlm {
            key: Some(SecretString::from(DUMMY)),
        },
    );
    let runtime = ProxyRuntime::new(cfg).unwrap();
    let spec = runtime
        .prepare_glm_direct(&policy, "@glm/main")
        .await
        .unwrap();
    assert_eq!(spec.model.upstream_id, "glm-5.4");
    assert!(spec.expose_bearer() == DUMMY);
    assert!(!format!("{spec:?}").contains(DUMMY));
    assert_eq!(spec.endpoint, GLM_ENDPOINT);
    assert!(
        spec.system_prompt_append
            .unwrap()
            .contains("select:<ToolName>")
    );
    assert!(spec.disabled_tools.contains(&"Artifact"));
    let report = runtime.diagnose(&policy).await.unwrap();
    assert_eq!(report.glm_capability_table_version, Some(1));
    assert!(!format!("{report:?}").contains(DUMMY));
    assert!(
        report
            .issues
            .iter()
            .any(|entry| entry.code == "glm_coding_plan_terms_unverified")
    );

    let (seen_tx, mut seen) = mpsc::unbounded_channel();
    let app = Router::new().route("/api/anthropic/v1/messages",post(move |headers:http::HeaderMap, bytes:Bytes| {
        let seen_tx = seen_tx.clone();
        async move {
            seen_tx.send((headers,serde_json::from_slice::<Value>(&bytes).unwrap())).unwrap();
            let pieces = [Bytes::from_static(b"event: ping\r\n"), Bytes::from_static(b"data: {\"type\":\"ping\"}\r\n\r\n"),
                Bytes::from_static(b"event: error\ndata: {\"type\":\"error\",\"message\":\"fixture-upstream-private\"}\n\n")];
            let body = Body::from_stream(stream::iter(pieces.map(Ok::<_,Infallible>)));
            ([(http::header::CONTENT_TYPE,"text/event-stream")],body).into_response()
        }
    }));
    let (endpoint, upstream) = run_mock(app, "/api/anthropic").await;
    let key = IngressKey::generate().unwrap();
    let mut proxy = runtime
        .start_with_endpoint(ProxyConfig::new(policy, key.clone()), Some(endpoint))
        .await
        .unwrap();
    let client = http();
    let req = json!({"model":"glm:glm-5.4", "stream":true, "messages":[{"role":"user","content":"test"}],
        "tools":[{"name":"ToolSearch"},{"name":"FixtureTool","defer_loading":true},{"name":"Artifact"}],"output_config":{"effort":"high"}});
    let estimate = request(&client, &proxy, &key, "/v1/messages/count_tokens")
        .json(&req)
        .send()
        .await
        .unwrap();
    assert_eq!(estimate.headers()["x-ccport-token-count"], "estimated");
    assert!(seen.try_recv().is_err());
    let mut bad = req.clone();
    bad["output_config"]["effort"] = json!("xhigh");
    assert_eq!(
        request(&client, &proxy, &key, "/v1/messages")
            .json(&bad)
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert!(seen.try_recv().is_err());
    let result = request(&client, &proxy, &key, "/v1/messages")
        .header("authorization", "Bearer fixture-claude")
        .header("x-api-key", "fixture-other")
        .header("anthropic-beta", "fixture-context")
        .header("cookie", "fixture-cookie")
        .json(&req)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(result.contains("event: ping"));
    assert!(result.contains("event: error"));
    assert!(!result.contains("fixture-upstream-private"));
    let (headers, payload) = seen.recv().await.unwrap();
    assert!(headers["authorization"].as_bytes() == format!("Bearer {DUMMY}").as_bytes());
    for header in [
        "x-api-key",
        "anthropic-beta",
        "cookie",
        crate::INGRESS_HEADER,
    ] {
        assert!(!headers.contains_key(header));
    }
    assert_eq!(payload["model"], "glm-5.4");
    assert!(
        !payload["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == "Artifact")
    );
    assert!(payload["system"].to_string().contains("select:<ToolName>"));
    proxy.shutdown(Duration::from_secs(1)).await.unwrap();
    upstream.abort();
}

struct NoEvents;
impl AuthObserver for NoEvents {
    fn on_event(&self, _: AuthEvent) {
        panic!("Local GLM registration must not emit authentication events");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn both_external_credential_formats_stay_byte_identical() {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let temp = tempfile::tempdir().unwrap();
    let codex_file = temp.path().join("fixture-codex.json");
    let glm_file = temp.path().join("fixture-opencode.json");
    let codex_bytes = br#"{"tokens": {"access_token": "fixture-access", "refresh_token": "fixture-unused", "expires_at": 4000000000}}"#;
    let glm_bytes = br#"{"zai-coding-plan": {"type": "api", "key": "unit-test-placeholder"}}"#;
    for (path, bytes) in [
        (&codex_file, codex_bytes.as_slice()),
        (&glm_file, glm_bytes.as_slice()),
    ] {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }
    let (mut cfg, codex_policy, codex_profile) = fixture(
        &temp,
        ProviderId::Codex,
        CredentialSource::CodexCliReadOnly {
            auth_file: codex_file.clone(),
        },
    );
    let (glm_cfg, glm_policy, glm_profile) = fixture(
        &temp,
        ProviderId::Glm,
        CredentialSource::OpenCodeGlmReadOnly {
            auth_file: glm_file.clone(),
        },
    );
    cfg.credentials.extend(glm_cfg.credentials);
    let runtime = ProxyRuntime::new(cfg).unwrap();
    assert_eq!(
        runtime.auth_status(&codex_profile).await.unwrap().state,
        CredentialState::Usable
    );
    assert_eq!(
        runtime.auth_status(&glm_profile).await.unwrap().state,
        CredentialState::Usable
    );
    for profile in [&codex_profile, &glm_profile] {
        assert_eq!(
            runtime.auth_logout(profile).await.unwrap_err().kind(),
            crate::ProxyErrorKind::ReadOnly
        );
    }
    assert_eq!(
        runtime
            .auth_login(
                &codex_profile,
                AuthAction::CodexDevice,
                Arc::new(NoEvents),
                ShutdownSignal::new()
            )
            .await
            .unwrap_err()
            .kind(),
        crate::ProxyErrorKind::ReadOnly
    );
    assert_eq!(
        runtime
            .auth_login(
                &glm_profile,
                AuthAction::GlmApiKey(SecretString::from(DUMMY)),
                Arc::new(NoEvents),
                ShutdownSignal::new()
            )
            .await
            .unwrap_err()
            .kind(),
        crate::ProxyErrorKind::ReadOnly
    );
    assert!(
        runtime
            .prepare_glm_direct(&glm_policy, "@glm/main")
            .await
            .is_ok()
    );
    assert!(runtime.diagnose(&codex_policy).await.is_ok());
    assert_eq!(std::fs::read(codex_file).unwrap(), codex_bytes.as_slice());
    assert_eq!(std::fs::read(glm_file).unwrap(), glm_bytes.as_slice());
    assert!(!temp.path().join("state").exists());
}

#[tokio::test]
async fn owned_glm_auth_round_trips_without_exposing_secrets_and_direct_rejects_mixed() {
    let temp = tempfile::tempdir().unwrap();
    let (mut cfg, mut policy, profile) = fixture(
        &temp,
        ProviderId::Glm,
        CredentialSource::Owned {
            backend: OwnedBackend::File,
        },
    );
    let other = CredentialProfileId::new("fixture-claude").unwrap();
    cfg.credentials.push(CredentialBinding {
        profile: other.clone(),
        provider: ProviderId::Claude,
        source: CredentialSource::ClaudeClient,
    });
    let runtime = ProxyRuntime::new(cfg).unwrap();
    let status = runtime
        .auth_login(
            &profile,
            AuthAction::GlmApiKey(SecretString::from(DUMMY)),
            Arc::new(NoEvents),
            ShutdownSignal::new(),
        )
        .await
        .unwrap();
    assert_eq!(status.state, CredentialState::Usable);
    assert!(!format!("{status:?}").contains(DUMMY));
    let preview = runtime
        .catalog(&ResolveOptions {
            routing: policy.clone(),
        })
        .await
        .unwrap();
    assert!(preview.resolve("glm:glm-5.2-highspeed").is_err());
    policy.aliases.insert(
        "glm-plan-highspeed".into(),
        PublicModelId::new("glm:glm-5.2-highspeed").unwrap(),
    );
    assert!(
        runtime
            .catalog(&ResolveOptions {
                routing: policy.clone()
            })
            .await
            .unwrap()
            .resolve("glm:glm-5.2-highspeed")
            .is_ok()
    );
    assert_eq!(
        runtime.auth_logout(&profile).await.unwrap().state,
        CredentialState::Missing
    );
    assert!(
        runtime
            .prepare_glm_direct(&policy, "@glm/main")
            .await
            .is_err()
    );
    policy.mode = RoutingMode::Mixed;
    policy.allowed.insert(ProviderId::Claude);
    policy.bindings.insert(ProviderId::Claude, other);
    assert!(
        runtime
            .catalog(&ResolveOptions {
                routing: policy.clone()
            })
            .await
            .is_ok()
    );
    assert_eq!(
        runtime
            .prepare_glm_direct(&policy, "@glm/main")
            .await
            .unwrap_err()
            .kind(),
        crate::ProxyErrorKind::InvalidConfiguration
    );
    let mut handle = runtime
        .start(ProxyConfig::new(policy, IngressKey::generate().unwrap()))
        .await
        .unwrap();
    handle.shutdown(Duration::from_secs(1)).await.unwrap();
}
