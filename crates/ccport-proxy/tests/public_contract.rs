use std::{collections::BTreeMap, sync::Arc, time::Duration};

use ccport_proxy::{
    AuthAction, AuthEvent, AuthObserver, CatalogSnapshot, CredentialBinding, CredentialMode,
    CredentialProfileId, CredentialSource, CredentialState, CredentialValue, DEFAULT_LISTEN_ADDR,
    EffortId, Freshness, ImagePruning, IngressKey, ListenSpec, LogoutOptions, ModelAvailability,
    ModelCapabilities, ModelEntry, ModelLane, ModelResolver, ModelSource, ModelVisibility,
    ProbeRequest, ProfileName, ProfileRoutingPolicy, ProviderId, ProxyConfig, ProxyErrorKind,
    ProxyRuntime, PublicModelId, ReasoningPortability, ResolveError, ResolveOptions, RoutingMode,
    RuntimeConfig, SecretString, ShutdownSignal, StatePaths,
};

fn credential(value: &str) -> CredentialProfileId {
    CredentialProfileId::new(value).unwrap()
}

fn binding(provider: ProviderId) -> CredentialBinding {
    let (profile, source) = match provider {
        ProviderId::Claude => ("claude-client", CredentialSource::ClaudeClient),
        ProviderId::OpenAi => (
            "openai-owned",
            CredentialSource::Owned {
                backend: ccport_proxy::OwnedBackend::File,
            },
        ),
        ProviderId::Glm => ("glm-env", CredentialSource::EphemeralGlm { key: None }),
        _ => panic!("unknown test provider"),
    };
    CredentialBinding {
        profile: credential(profile),
        provider,
        source,
    }
}

fn policy(provider: ProviderId) -> ProfileRoutingPolicy {
    ProfileRoutingPolicy {
        name: ProfileName::new(provider.as_str()).unwrap(),
        mode: RoutingMode::Single(provider),
        allowed: [provider].into(),
        bindings: [(provider, binding(provider).profile)].into(),
        aliases: BTreeMap::new(),
        reasoning: ReasoningPortability::Off,
        images: ImagePruning::Off,
    }
}

fn runtime_config(credentials: Vec<CredentialBinding>) -> RuntimeConfig {
    let root = std::env::temp_dir().join("ccport-m0-api-fixture");
    let mut config = RuntimeConfig::new(StatePaths {
        state_dir: root.join("state"),
        diagnostics_dir: root.join("diagnostics"),
    });
    config.credentials = credentials;
    config
}

fn model(id: &str, upstream_id: &str, visibility: ModelVisibility) -> ModelEntry {
    let public_id = PublicModelId::new(id).unwrap();
    let provider = public_id.provider();
    ModelEntry {
        public_id,
        provider,
        upstream_id: upstream_id.into(),
        credential_profile: binding(provider).profile,
        lane: ModelLane::Native,
        service_tier: None,
        capabilities: ModelCapabilities::default(),
        availability: ModelAvailability::Ready,
        source: ModelSource::BuiltIn,
        freshness: Freshness::BuiltIn,
        visibility,
    }
}

#[test]
fn validates_names_and_model_namespaces() {
    assert!(ProfileName::new("mixed").is_ok());
    assert!(ProfileName::new("openai-alt_1").is_ok());
    for bad in [
        "",
        "serve",
        "A",
        "1test",
        "../../other",
        "日本語",
        &"a".repeat(33),
    ] {
        assert!(ProfileName::new(bad).is_err());
    }
    assert!(CredentialProfileId::new("../cred").is_err());
    assert!(EffortId::new("ultra").is_ok());
    assert!(EffortId::new("ultracode").is_err());
    assert!(PublicModelId::new("gpt-unqualified").is_err());
    assert!(PublicModelId::new("openai:gpt-5.5.fast").is_ok());
    assert!(PublicModelId::new("codex:gpt-5.5.fast").is_err());
    assert!(PublicModelId::new("openai:../escape").is_err());
    assert!(PublicModelId::new("unknown:gpt-5.5").is_err());
}

#[test]
fn policy_rejects_unbound_and_cross_provider_aliases() {
    let mut route = policy(ProviderId::OpenAi);
    assert!(route.validate().is_ok());
    route.aliases.insert(
        "gpt-compat".into(),
        PublicModelId::new("glm:glm-5").unwrap(),
    );
    assert!(route.validate().is_err());
    route.aliases.clear();
    route.allowed.insert(ProviderId::Glm);
    assert!(route.validate().is_err());
    route.mode = RoutingMode::Mixed;
    assert!(route.validate().is_err());
    route
        .bindings
        .insert(ProviderId::Glm, credential("glm-env"));
    assert!(route.validate().is_ok());
}

#[test]
fn catalog_has_stable_routes_and_does_not_invent_ids() {
    let listed = model("openai:gpt-listed", "gpt-listed", ModelVisibility::Listed);
    let hidden = model("glm:glm-hidden", "glm-hidden", ModelVisibility::Hidden);
    let snapshot = CatalogSnapshot::new(
        9,
        vec![hidden, listed.clone()],
        [("gpt-listed".into(), listed.public_id.clone())].into(),
    )
    .unwrap();
    let resolver: &dyn ModelResolver = &snapshot;
    assert_eq!(resolver.generation(), 9);
    assert_eq!(resolver.entries()[0], listed);
    assert_eq!(resolver.resolve("gpt-listed").unwrap(), &listed);
    assert_eq!(resolver.resolve("openai:gpt-listed").unwrap(), &listed);
    assert_eq!(
        resolver.resolve("glm:glm-hidden"),
        Err(ResolveError::UnknownModel)
    );
    assert_eq!(
        resolver.resolve("claude-unknown"),
        Err(ResolveError::UnknownModel)
    );
    assert!(CatalogSnapshot::new(10, vec![listed.clone(), listed], BTreeMap::new()).is_err());
    assert!(
        CatalogSnapshot::new(
            10,
            vec![model("claude-test", "claude-alt", ModelVisibility::Listed)],
            BTreeMap::new(),
        )
        .is_err()
    );
}

#[test]
fn ingress_and_credential_debug_never_print_secrets() {
    let first = IngressKey::generate().unwrap();
    let second = IngressKey::generate().unwrap();
    assert_eq!(first.expose_secret().len(), 43);
    assert!(
        first
            .expose_secret()
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    );
    assert!(first.expose_secret() != second.expose_secret());
    assert!(first.expose_secret() == first.clone().expose_secret());
    assert_eq!(format!("{first:?}"), "<redacted>");

    let mut glm = binding(ProviderId::Glm);
    let dummy = "fixture-testing-bearer";
    glm.source = CredentialSource::EphemeralGlm {
        key: Some(SecretString::from(dummy)),
    };
    for rendered in [
        format!(
            "{:?}",
            ProxyRuntime::new(runtime_config(vec![glm])).unwrap()
        ),
        format!("{:?}", AuthAction::GlmApiKey(SecretString::from(dummy))),
        format!("{:?}", CredentialValue::Glm(SecretString::from(dummy))),
        format!(
            "{:?}",
            AuthEvent::Browser {
                url: SecretString::from(dummy)
            }
        ),
    ] {
        assert!(rendered.contains("<redacted>"));
        assert!(!rendered.contains(dummy));
    }
}

#[test]
fn rejects_duplicate_bindings_and_wrong_provider_credential_sources() {
    let openai = binding(ProviderId::OpenAi);
    assert!(ProxyRuntime::new(runtime_config(vec![openai.clone(), openai])).is_err());
    let mut glm = binding(ProviderId::Glm);
    glm.provider = ProviderId::OpenAi;
    assert!(ProxyRuntime::new(runtime_config(vec![glm])).is_err());

    let mut glm = binding(ProviderId::Glm);
    let bad = "fixture\nnot-a-header";
    glm.source = CredentialSource::EphemeralGlm {
        key: Some(SecretString::from(bad)),
    };
    let error = ProxyRuntime::new(runtime_config(vec![glm])).unwrap_err();
    assert_eq!(error.kind(), ProxyErrorKind::InvalidConfiguration);
    assert!(!error.to_string().contains(bad));
}

struct NoAuthEvents;

impl AuthObserver for NoAuthEvents {
    fn on_event(&self, _event: AuthEvent) {
        panic!("M0 does not perform authentication");
    }
}

#[tokio::test]
async fn providers_keep_credential_management_separate() {
    let runtime = ProxyRuntime::new(runtime_config(vec![
        binding(ProviderId::OpenAi),
        binding(ProviderId::Glm),
        binding(ProviderId::Claude),
    ]))
    .unwrap();
    let openai = policy(ProviderId::OpenAi);
    let glm = policy(ProviderId::Glm);

    let config = ProxyConfig::new(openai.clone(), IngressKey::generate().unwrap());
    assert!(matches!(config.bind, ListenSpec::Address(addr) if addr == DEFAULT_LISTEN_ADDR));
    assert_eq!(
        runtime.start(config).await.unwrap_err().code(),
        "siwc_standalone_serve_forbidden"
    );
    let config = ProxyConfig::for_managed_launch(openai.clone(), IngressKey::generate().unwrap());
    let mut handle = runtime.start(config).await.unwrap();
    assert_eq!(handle.addr().ip(), DEFAULT_LISTEN_ADDR.ip());
    assert_ne!(handle.addr().port(), 0);
    assert!(handle.catalog().entries().is_empty());
    assert!(
        runtime
            .catalog(&ResolveOptions {
                routing: openai.clone()
            })
            .await
            .unwrap()
            .entries()
            .is_empty()
    );
    assert!(
        !handle
            .shutdown(Duration::from_secs(1))
            .await
            .unwrap()
            .forced
    );
    let config = ProxyConfig::new(glm.clone(), IngressKey::generate().unwrap());
    let mut handle = runtime.start(config).await.unwrap();
    assert_eq!(
        handle.catalog().resolve("@glm/main").unwrap().provider,
        ProviderId::Glm
    );
    handle.shutdown(Duration::from_secs(1)).await.unwrap();
    assert_eq!(
        runtime
            .prepare_glm_direct(&openai, "glm:glm-5.4")
            .await
            .unwrap_err()
            .kind(),
        ProxyErrorKind::InvalidConfiguration
    );
    assert_eq!(
        runtime
            .prepare_glm_direct(&glm, "@glm/main")
            .await
            .unwrap_err()
            .kind(),
        ProxyErrorKind::MissingCredential
    );

    let openai_probe = ProbeRequest {
        routing: openai,
        provider: ProviderId::OpenAi,
        model: None,
        explicitly_authorized: false,
        timeout: Duration::from_secs(1),
    };
    assert_eq!(
        runtime.probe(openai_probe).await.unwrap_err().kind(),
        ProxyErrorKind::InvalidConfiguration
    );
    let status = runtime.auth_status(&credential("glm-env")).await.unwrap();
    assert_eq!(status.mode, CredentialMode::EphemeralGlm);
    assert_eq!(status.state, CredentialState::Missing);
    assert_eq!(
        runtime
            .auth_status(&credential("claude-client"))
            .await
            .unwrap()
            .state,
        CredentialState::ClientManaged
    );
    assert_eq!(
        runtime
            .auth_logout(&credential("glm-env"), LogoutOptions::default())
            .await
            .unwrap_err()
            .kind(),
        ProxyErrorKind::ReadOnly
    );
    assert_eq!(
        runtime
            .auth_login(
                &credential("claude-client"),
                AuthAction::OpenAiSiwcBrowser,
                Arc::new(NoAuthEvents),
                ShutdownSignal::new()
            )
            .await
            .unwrap_err()
            .kind(),
        ProxyErrorKind::ClientManaged
    );
}

#[tokio::test]
async fn validates_owned_loopback_listener_and_cancellation() {
    let mut bound = ListenSpec::Address("0.0.0.0:0".parse().unwrap());
    assert!(bound.validate().is_err());
    bound = ListenSpec::Address("[::1]:0".parse().unwrap());
    assert!(bound.validate().is_err());
    bound = ListenSpec::Listener(
        tokio::net::TcpListener::bind(DEFAULT_LISTEN_ADDR)
            .await
            .unwrap(),
    );
    assert!(bound.validate().is_ok());

    let signal = ShutdownSignal::new();
    let waiter = signal.clone();
    assert!(!waiter.is_cancelled());
    signal.cancel();
    waiter.cancelled().await;
    assert!(waiter.is_cancelled());
}
