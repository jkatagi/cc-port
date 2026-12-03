use axum::{
    Json, Router,
    extract::Form,
    routing::{get, post},
};
use http::{HeaderMap, StatusCode};
use serde_json::{Value, json};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::SystemTime,
};

use super::*;
use crate::providers::openai::storage::{CachedModel, PersistedModels, Registration};
use crate::{
    ImagePruning, IngressKey, OwnedBackend, ReasoningPortability, SecretString, SiwcCredential,
    StatePaths,
};

fn config(temp: &tempfile::TempDir) -> (RuntimeConfig, ProfileRoutingPolicy) {
    let mut config = RuntimeConfig::new(StatePaths {
        state_dir: temp.path().join("state"),
        diagnostics_dir: temp.path().join("diagnostics"),
    });
    let profile = CredentialProfileId::new("fixture-openai").unwrap();
    config.credentials.push(CredentialBinding {
        profile: profile.clone(),
        provider: ProviderId::OpenAi,
        source: CredentialSource::Owned {
            backend: OwnedBackend::File,
        },
    });
    let routing = ProfileRoutingPolicy {
        name: ProfileName::new("fixture").unwrap(),
        mode: RoutingMode::Single(ProviderId::OpenAi),
        allowed: [ProviderId::OpenAi].into(),
        bindings: [(ProviderId::OpenAi, profile)].into(),
        aliases: BTreeMap::new(),
        reasoning: ReasoningPortability::Off,
        images: ImagePruning::Off,
    };
    (config, routing)
}

pub(super) async fn seed_openai(
    runtime: &ProxyRuntime,
    policy: &ProfileRoutingPolicy,
    direct: bool,
) {
    seed(runtime, policy, "https://auth.openai.com", direct, false).await;
}

async fn seed(
    runtime: &ProxyRuntime,
    policy: &ProfileRoutingPolicy,
    issuer: &str,
    direct: bool,
    expired: bool,
) {
    let profile = &policy.bindings[&ProviderId::OpenAi];
    let store = SiwcStore::new(&runtime.config.paths.state_dir, profile, OwnedBackend::File);
    let lock = store.lock().await.unwrap();
    let at = SystemTime::now();
    let client_id = "oaiapp_fixture".to_owned();
    let sub_digest = "e".repeat(64);
    let expires_at = if expired {
        at - Duration::from_secs(60)
    } else {
        at + Duration::from_secs(3600)
    };
    let scopes = if direct {
        ["chatgpt.tokens.use.direct", "resource.invoke"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    } else {
        ["profile".to_owned()].into()
    };
    let enrollment = Registration::new(client_id.clone(), Some(sub_digest.clone()));
    store
        .save_registration(&lock, Some(enrollment.clone()))
        .await
        .unwrap();
    store
        .save_session(
            &lock,
            None,
            Some(SiwcCredential {
                issuer: issuer.into(),
                client_id: client_id.clone(),
                sub_digest: sub_digest.clone(),
                access: SecretString::from("fixture-access"),
                refresh: Some(SecretString::from("fixture-refresh")),
                expires_at,
                observed_at: at,
                granted_scopes: Some(scopes),
                revision: 1,
            }),
        )
        .await
        .unwrap();
    store
        .save_models(
            &lock,
            Some(PersistedModels {
                client_id,
                sub_digest,
                registration_generation: enrollment.generation,
                observed_at: at,
                models: vec![
                    CachedModel {
                        slug: "gpt-fixture-z".into(),
                        display_name: "Preferred fixture".into(),
                    },
                    CachedModel {
                        slug: "gpt-fixture-a".into(),
                        display_name: "Second fixture".into(),
                    },
                ],
            }),
        )
        .await
        .unwrap();
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

async fn mock(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(crate::DEFAULT_LISTEN_ADDR).await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, task)
}

#[tokio::test]
async fn managed_launch_lists_models_in_server_order_and_rejects_old_ingress_routes() {
    let temp = tempfile::tempdir().unwrap();
    let (config, policy) = config(&temp);
    let runtime = ProxyRuntime::new(config).unwrap();
    let profile = &policy.bindings[&ProviderId::OpenAi];
    assert_eq!(
        runtime.auth_status(profile).await.unwrap().state,
        CredentialState::Missing
    );
    assert!(!temp.path().join("state").exists());
    seed_openai(&runtime, &policy, true).await;
    let expected = runtime
        .openai_registration_binding(profile)
        .await
        .unwrap()
        .unwrap();
    let runtime = runtime
        .with_openai_registration_binding(profile.clone(), expected)
        .unwrap();
    let ingress = IngressKey::generate().unwrap();
    let mut proxy = runtime
        .start(ProxyConfig::for_managed_launch(policy, ingress.clone()))
        .await
        .unwrap();
    let snapshot = proxy.catalog();
    assert_eq!(
        snapshot.entries()[0].public_id.as_str(),
        "openai:gpt-fixture-z"
    );
    assert_eq!(
        snapshot.display_name(&snapshot.entries()[0].public_id),
        Some("Preferred fixture")
    );
    let fast = snapshot.resolve("openai:gpt-fixture-z-fast").unwrap();
    assert_eq!(fast.upstream_id, "gpt-fixture-z");
    assert_eq!(fast.service_tier, Some(crate::ServiceTier::Priority));
    assert_eq!(
        snapshot.display_name(&fast.public_id),
        Some("Preferred fixture (fast)")
    );
    assert_eq!(snapshot.entries()[0].service_tier, None);
    let client = http();
    let url = format!("http://{}", proxy.addr());
    for (query, model) in [
        ("?limit=1", "openai:gpt-fixture-z"),
        (
            "?after_id=openai%3Agpt-fixture-z&limit=1",
            "openai:gpt-fixture-a",
        ),
    ] {
        let value: Value = client
            .get(format!("{url}/v1/models{query}"))
            .header(crate::INGRESS_HEADER, ingress.expose_secret())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(value["data"][0]["id"], model);
    }
    for endpoint in ["responses", "chat/completions"] {
        let response = client
            .post(format!("{url}/v1/{endpoint}"))
            .header(crate::INGRESS_HEADER, ingress.expose_secret())
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    proxy.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn missing_direct_scope_makes_zero_models_and_responses_requests() {
    let temp = tempfile::tempdir().unwrap();
    let (config, policy) = config(&temp);
    let activity = Arc::new(AtomicUsize::new(0));
    let hits = activity.clone();
    let (base, task) = mock(Router::new().fallback(move || {
        let hits = hits.clone();
        async move {
            hits.fetch_add(1, Ordering::Relaxed);
            StatusCode::NOT_FOUND
        }
    }))
    .await;
    let runtime = ProxyRuntime::new(config).unwrap();
    let profile = &policy.bindings[&ProviderId::OpenAi];
    seed(&runtime, &policy, &base, false, false).await;
    let store = SiwcStore::new(&runtime.config.paths.state_dir, profile, OwnedBackend::File);
    runtime.openai.lock().unwrap().insert(
        profile.clone(),
        Arc::new(SiwcManager::for_test(store, &base, &format!("{base}/v1/models")).unwrap()),
    );
    let status = runtime.auth_status(profile).await.unwrap();
    assert_eq!(status.chatgpt_tokens_use_direct, Some(false));
    assert_eq!(status.code, Some("siwc_scope_not_granted"));
    let options = ResolveOptions {
        routing: policy.clone(),
    };
    assert_eq!(
        runtime.refresh_catalog(&options).await.unwrap_err().code(),
        "siwc_scope_not_granted"
    );
    assert_eq!(
        runtime
            .probe(ProbeRequest {
                routing: policy.clone(),
                model: None,
                timeout: Duration::from_secs(1),
                explicitly_authorized: true,
                provider: ProviderId::OpenAi
            })
            .await
            .unwrap()
            .outcome,
        ProbeOutcome::AuthenticationRequired
    );
    let ingress = IngressKey::generate().unwrap();
    let mut proxy = runtime
        .start_with_endpoint(
            ProxyConfig::for_managed_launch(policy, ingress.clone()),
            Some(format!("{base}/v1/responses")),
        )
        .await
        .unwrap();
    let response = http().post(format!("http://{}/v1/messages", proxy.addr())).header(crate::INGRESS_HEADER, ingress.expose_secret()).json(&json!({"model":"openai:gpt-fixture-z","messages":[{"role":"user","content":"fixture"}]})).send().await.unwrap();
    assert!(!response.status().is_success());
    assert_eq!(activity.load(Ordering::Relaxed), 0);
    proxy.shutdown(Duration::from_secs(1)).await.unwrap();
    task.abort();
}

#[tokio::test]
async fn refresh_is_single_flight_across_runtimes_and_logout_invalidates_enrollment() {
    let temp = tempfile::tempdir().unwrap();
    let (config, policy) = config(&temp);
    let profile = &policy.bindings[&ProviderId::OpenAi];
    let refreshes = Arc::new(AtomicUsize::new(0));
    let calls = refreshes.clone();
    let models_read = Arc::new(AtomicUsize::new(0));
    let model_calls = models_read.clone();
    let revocations = Arc::new(AtomicUsize::new(0));
    let revoke_calls = revocations.clone();
    let issuer = Arc::new(std::sync::OnceLock::<String>::new());
    let for_discovery = issuer.clone();
    let (base, task) = mock(Router::new()
        .route("/api/accounts/oauth/token", post(move |Form(body): Form<BTreeMap<String, String>>| { let calls = calls.clone(); async move {
            assert_eq!(body["grant_type"], "refresh_token");
            assert_eq!(body["refresh_token"], "fixture-refresh");
            assert!(!body.contains_key("scope"));
            calls.fetch_add(1, Ordering::Relaxed);
            Json(json!({"access_token":"fixture-rotated","refresh_token":"fixture-new-refresh","expires_in":3600,"token_type":"Bearer"}))
        }}))
        .route("/.well-known/openid-configuration", get(move || { let issuer = for_discovery.get().unwrap().clone(); async move {
            Json(json!({"issuer":issuer,"jwks_uri":format!("{issuer}/jwks"), "revocation_endpoint":format!("{issuer}/revoke")}))
        }}))
        .route("/revoke", post(move |Form(body): Form<BTreeMap<String, String>>| {
            let revoke_calls = revoke_calls.clone();
            async move {
                revoke_calls.fetch_add(1, Ordering::Relaxed);
                match body["token"].as_str() {
                    "fixture-new-refresh" => StatusCode::OK,
                    "fixture-refresh" => StatusCode::SERVICE_UNAVAILABLE,
                    _ => StatusCode::BAD_REQUEST,
                }
            }
        }))
        .route("/v1/models", get(move |headers: HeaderMap| { let model_calls = model_calls.clone(); async move {
            assert_eq!(headers["authorization"], "Bearer fixture-rotated");
            model_calls.fetch_add(1, Ordering::Relaxed);
            Json(json!({"models":[{"visibility":"list","slug":"gpt-fixture-z","display_name":"Server first"},{"visibility":"hide","slug":"hidden"},{"visibility":"list","slug":"gpt-fixture-a","display_name":"Server second"}]}))
        }}))).await;
    issuer.set(base.clone()).unwrap();
    let make = || {
        let runtime = ProxyRuntime::new(config.clone()).unwrap();
        let store = SiwcStore::new(&config.paths.state_dir, profile, OwnedBackend::File);
        runtime.openai.lock().unwrap().insert(
            profile.clone(),
            Arc::new(SiwcManager::for_test(store, &base, &format!("{base}/v1/models")).unwrap()),
        );
        runtime
    };
    let a = make();
    let b = make();
    seed(&a, &policy, &base, true, true).await;
    let binding = a
        .openai_registration_binding(profile)
        .await
        .unwrap()
        .unwrap();
    let options = ResolveOptions {
        routing: policy.clone(),
    };
    let before = a.catalog(&options).await.unwrap();
    assert_eq!(
        before.display_name(&before.entries()[0].public_id),
        Some("Preferred fixture")
    );
    assert_eq!(models_read.load(Ordering::Relaxed), 0);
    let (first, second) = tokio::join!(a.refresh_catalog(&options), b.refresh_catalog(&options));
    for result in [first, second] {
        let catalog = result.unwrap();
        let ids: Vec<_> = catalog
            .entries()
            .iter()
            .map(|entry| entry.public_id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                "openai:gpt-fixture-z",
                "openai:gpt-fixture-a",
                "openai:gpt-fixture-z-fast",
                "openai:gpt-fixture-a-fast",
            ]
        );
        assert_eq!(
            catalog.display_name(&catalog.entries()[0].public_id),
            Some("Server first")
        );
    }
    assert_eq!(refreshes.load(Ordering::Relaxed), 1);
    assert_eq!(models_read.load(Ordering::Relaxed), 2);
    assert_eq!(
        a.openai_registration_binding(profile).await.unwrap(),
        Some(binding.clone())
    );
    let outcome = a
        .auth_logout(profile, LogoutOptions::default())
        .await
        .unwrap();
    assert!(
        outcome.local_session_cleared && outcome.remote_revoked && !outcome.registration_forgotten
    );
    assert_eq!(b.openai_registration_binding(profile).await.unwrap(), None);
    assert!(
        b.auth_status(profile)
            .await
            .unwrap()
            .client_registered
            .unwrap()
    );
    assert!(b.catalog(&options).await.unwrap().entries().is_empty());
    let outcome = b
        .auth_logout(
            profile,
            LogoutOptions {
                forget_registration: true,
            },
        )
        .await
        .unwrap();
    assert!(outcome.already_signed_out && outcome.registration_forgotten);
    assert!(
        !a.auth_status(profile)
            .await
            .unwrap()
            .client_registered
            .unwrap()
    );
    seed(&a, &options.routing, &base, true, false).await;
    let rebound = a
        .openai_registration_binding(profile)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(rebound, binding);
    let pinned = a
        .clone()
        .with_openai_registration_binding(profile.clone(), binding)
        .unwrap();
    let error = pinned
        .start(ProxyConfig::for_managed_launch(
            options.routing,
            IngressKey::generate().unwrap(),
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "siwc_registration_changed");
    let outcome = a
        .auth_logout(profile, LogoutOptions::default())
        .await
        .unwrap();
    assert!(outcome.local_session_cleared && !outcome.remote_revoked);
    assert_eq!(revocations.load(Ordering::Relaxed), 4);
    assert!(
        a.auth_status(profile)
            .await
            .unwrap()
            .client_registered
            .unwrap()
    );
    task.abort();
}
