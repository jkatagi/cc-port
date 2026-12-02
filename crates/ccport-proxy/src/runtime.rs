use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    net::SocketAddr,
    sync::{Arc, Mutex, RwLock},
    time::{Duration, SystemTime},
};

use tokio::net::TcpListener;

use crate::auth::{cache::CredentialCache, storage::make_store};
use crate::budget::CodexBudget;
use crate::catalog::codex_remote::{CodexRemoteCatalog, RemoteCatalogSnapshot};
use crate::codex_dispatch::CodexDispatch;
use crate::compat::resilience::CircuitBreaker;
use crate::diagnostics::Diagnostics;
use crate::gateway::{Backend, Gateway, GlmCredential};
use crate::providers::codex::{
    auth::{constants::CODEX_API_ENDPOINT, manager::CodexAuthManager},
    client::CodexHttpClient,
    translate::model_catalog::LocalCatalog,
};
use crate::providers::{
    anthropic::{CLAUDE_ENDPOINT, ClaudeRelay},
    glm::{self, GLM_ENDPOINT, GlmAdapter},
};
use crate::{
    AuthAction, AuthObserver, CatalogSnapshot, CodexFeatures, CredentialBinding,
    CredentialProfileId, CredentialSource, CredentialState, CredentialStatus, CredentialValue,
    DiagnosticEntry, DiagnosticReport, DiagnosticSeverity, GlmDirectSpec, HealthInfo, HealthState,
    InstanceId, ListenSpec, ModelAvailability, ProbeOutcome, ProbeReport, ProbeRequest,
    ProfileRoutingPolicy, ProviderId, ProxyCapability, ProxyConfig, ProxyError, PublicModelId,
    ResolveOptions, RoutingMode, RuntimeConfig, ShutdownSignal, StoreError,
};

type Breakers = BTreeMap<(ProviderId, CredentialProfileId, String), Arc<CircuitBreaker>>;

#[derive(Clone)]
pub struct ProxyRuntime {
    config: Arc<RuntimeConfig>,
    stores: Arc<Mutex<BTreeMap<CredentialProfileId, Arc<CredentialCache>>>>,
    budget: Arc<CodexBudget>,
    features: CodexFeatures,
    claude_models: Option<Arc<BTreeSet<PublicModelId>>>,
    catalogs: Arc<Mutex<CatalogState>>,
    local_catalog: Arc<LocalCatalog>,
    remote_catalogs: Arc<Mutex<BTreeMap<CredentialProfileId, Arc<CodexRemoteCatalog>>>>,
    diagnostics: Arc<Diagnostics>,
    breakers: Arc<Mutex<Breakers>>,
}

#[derive(Default)]
struct CatalogState {
    generation: u64,
    snapshots: Vec<(ViewKey, Arc<CatalogView>)>,
}

#[derive(Clone, Eq, PartialEq)]
struct ViewKey {
    routing: ProfileRoutingPolicy,
    full_lane: bool,
    claude_models: Option<Arc<BTreeSet<PublicModelId>>>,
}

pub(crate) struct CatalogView(RwLock<Arc<CatalogSnapshot>>);

impl CatalogView {
    pub(crate) fn snapshot(&self) -> Arc<CatalogSnapshot> {
        self.0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl fmt::Debug for ProxyRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyRuntime")
            .field("features", &self.features)
            .field("credentials", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl ProxyRuntime {
    /// Construction validates configuration only; it does not access files, credentials, or the network.
    pub fn new(config: RuntimeConfig) -> Result<Self, ProxyError> {
        config.validate()?;
        let budget = Arc::new(CodexBudget::new(config.codex.max_concurrent));
        let diagnostics = Arc::new(Diagnostics::new(
            config.paths.diagnostics_dir.clone(),
            config.diagnostics.clone(),
        ));
        Ok(Self {
            config: Arc::new(config),
            stores: Arc::new(Mutex::new(BTreeMap::new())),
            budget,
            features: CodexFeatures::default(),
            claude_models: None,
            catalogs: Arc::new(Mutex::new(CatalogState::default())),
            local_catalog: Arc::new(LocalCatalog::default()),
            remote_catalogs: Arc::new(Mutex::new(BTreeMap::new())),
            diagnostics,
            breakers: Arc::new(Mutex::new(BTreeMap::new())),
        })
    }

    pub fn with_codex_features(mut self, features: CodexFeatures) -> Self {
        self.features = features;
        self
    }

    /// Use the native Claude models allowed by the profile instead of the built-in list.
    pub fn with_claude_models(
        mut self,
        models: impl IntoIterator<Item = PublicModelId>,
    ) -> Result<Self, ProxyError> {
        let mut unique = BTreeSet::new();
        for model in models {
            if model.provider() != ProviderId::Claude
                || !unique.insert(model)
                || unique.len() > 1000
            {
                return Err(ProxyError::InvalidConfiguration("invalid_claude_models"));
            }
        }
        if unique.is_empty() {
            return Err(ProxyError::InvalidConfiguration("empty_claude_models"));
        }
        self.claude_models = Some(Arc::new(unique));
        Ok(self)
    }

    pub async fn start(&self, config: ProxyConfig) -> Result<ProxyHandle, ProxyError> {
        self.start_with_endpoints(config, BTreeMap::new(), true)
            .await
    }

    #[cfg(test)]
    async fn start_codex(
        &self,
        config: ProxyConfig,
        endpoint: String,
    ) -> Result<ProxyHandle, ProxyError> {
        assert_eq!(config.routing.mode, RoutingMode::Single(ProviderId::Codex));
        self.start_with_endpoints(config, [(ProviderId::Codex, endpoint)].into(), false)
            .await
    }

    #[cfg(test)]
    async fn start_with_endpoint(
        &self,
        config: ProxyConfig,
        test_endpoint: Option<String>,
    ) -> Result<ProxyHandle, ProxyError> {
        let endpoints = match (config.routing.mode, test_endpoint) {
            (RoutingMode::Single(provider), Some(endpoint)) => [(provider, endpoint)].into(),
            _ => BTreeMap::new(),
        };
        self.start_with_endpoints(config, endpoints, false).await
    }

    async fn start_with_endpoints(
        &self,
        config: ProxyConfig,
        mut test_endpoints: BTreeMap<ProviderId, String>,
        schedule: bool,
    ) -> Result<ProxyHandle, ProxyError> {
        config.bind.validate()?;
        self.validate_policy(&config.routing)?;
        let options = ResolveOptions {
            routing: config.routing.clone(),
        };
        self.catalog(&options).await?;
        let catalog = self.view(&options.routing)?;
        let instance_id = InstanceId(uuid::Uuid::new_v4().simple().to_string());
        let mut backends = BTreeMap::new();
        let mut breakers = BTreeMap::new();
        for (&provider, profile) in &options.routing.bindings {
            let binding = self.binding(profile)?;
            let endpoint = test_endpoints
                .remove(&provider)
                .unwrap_or_else(|| match provider {
                    ProviderId::Codex => CODEX_API_ENDPOINT.to_owned(),
                    ProviderId::Claude => CLAUDE_ENDPOINT.to_owned(),
                    ProviderId::Glm => GLM_ENDPOINT.to_owned(),
                });
            let breaker = self.breaker(provider, profile, &endpoint)?;
            let backend = match provider {
                ProviderId::Codex => {
                    let auth = self.codex_auth(binding)?;
                    let client = Arc::new(CodexHttpClient::configured(
                        auth.clone(),
                        endpoint,
                        self.features,
                    )?);
                    Backend::Codex(Box::new(CodexDispatch::new(
                        client,
                        auth,
                        self.budget.clone(),
                        instance_id.clone(),
                    )))
                }
                ProviderId::Claude => Backend::Claude(ClaudeRelay::new(endpoint)?),
                ProviderId::Glm => {
                    Backend::Glm(GlmAdapter::new(endpoint)?, self.glm_credential(binding)?)
                }
            };
            backends.insert(provider, backend);
            breakers.insert(provider, breaker);
        }
        let listener = match config.bind {
            ListenSpec::Address(addr) => TcpListener::bind(addr)
                .await
                .map_err(|_| ProxyError::ListenerFailure)?,
            ListenSpec::Listener(listener) => listener,
        };
        let addr = listener
            .local_addr()
            .map_err(|_| ProxyError::ListenerFailure)?;
        let mut capabilities = [
            ProxyCapability::Messages,
            ProxyCapability::CountTokens,
            ProxyCapability::CatalogV1,
        ]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
        if config.routing.openai_surface {
            capabilities.extend([ProxyCapability::Responses, ProxyCapability::ChatCompletions]);
        }
        let health = HealthInfo {
            product: crate::PRODUCT,
            api_version: crate::API_VERSION,
            version: env!("CARGO_PKG_VERSION"),
            instance_id: instance_id.clone(),
            state: HealthState::Ready,
            capabilities,
        };
        let dispatch = Arc::new(Gateway::new(
            self.clone(),
            options,
            backends,
            breakers,
            self.diagnostics.clone(),
        )?);
        let server = crate::server::start(
            listener,
            config.ingress,
            health,
            config.routing.openai_surface,
            dispatch.clone(),
        )?;
        if schedule
            && self.config.codex.remote_discovery
            && config.routing.allowed.contains(&ProviderId::Codex)
        {
            dispatch.schedule_remote_refresh();
        }
        Ok(ProxyHandle {
            addr,
            catalog,
            server,
        })
    }

    fn breaker(
        &self,
        provider: ProviderId,
        profile: &CredentialProfileId,
        endpoint: &str,
    ) -> Result<Arc<CircuitBreaker>, ProxyError> {
        let mut shared = self
            .breakers
            .lock()
            .map_err(|_| ProxyError::ServerFailure)?;
        Ok(shared
            .entry((provider, profile.clone(), endpoint.to_owned()))
            .or_insert_with(|| Arc::new(CircuitBreaker::new(format!("{provider}:{profile}"))))
            .clone())
    }

    fn key(&self, routing: &ProfileRoutingPolicy) -> ViewKey {
        ViewKey {
            routing: routing.clone(),
            full_lane: self.features.full_lane,
            claude_models: self.claude_models.clone(),
        }
    }

    fn view(&self, routing: &ProfileRoutingPolicy) -> Result<Arc<CatalogView>, ProxyError> {
        let key = self.key(routing);
        let state = self
            .catalogs
            .lock()
            .map_err(|_| ProxyError::ServerFailure)?;
        state
            .snapshots
            .iter()
            .find(|(current, _)| *current == key)
            .map(|(_, view)| view.clone())
            .ok_or(ProxyError::ServerFailure)
    }

    pub async fn catalog(
        &self,
        options: &ResolveOptions,
    ) -> Result<Arc<CatalogSnapshot>, ProxyError> {
        self.validate_policy(&options.routing)?;
        let mut statuses = BTreeMap::new();
        for (&provider, profile) in &options.routing.bindings {
            let status = match self.auth_status(profile).await {
                Ok(status) => match status.state {
                    CredentialState::Usable => ModelAvailability::Ready,
                    CredentialState::ClientManaged => ModelAvailability::PlanNotVerified,
                    CredentialState::Missing | CredentialState::Expired => {
                        ModelAvailability::NeedsCredential
                    }
                    CredentialState::Unavailable => ModelAvailability::Unavailable,
                },
                Err(_) => ModelAvailability::Unavailable,
            };
            statuses.insert(provider, status);
        }
        let (local, age) = match &self.config.paths.codex_models_cache {
            Some(path) if options.routing.allowed.contains(&ProviderId::Codex) => {
                let path = path.clone();
                let cache = self.local_catalog.clone();
                tokio::task::spawn_blocking(move || cache.read(&path))
                    .await
                    .map_err(|_| ProxyError::ServerFailure)?
            }
            _ => (Vec::new(), Duration::ZERO),
        };
        let remote = self.remote_snapshot(&options.routing).await;
        let mut snapshot = crate::catalog::sources::build(
            &options.routing,
            &statuses,
            local,
            age,
            self.features.full_lane,
            self.claude_models.as_deref(),
            remote.as_ref().map(|(_, snapshot)| snapshot),
        )?;
        if let Some((identity, _)) = remote {
            snapshot.set_codex_identity(identity);
        }
        let key = self.key(&options.routing);
        let mut state = self
            .catalogs
            .lock()
            .map_err(|_| ProxyError::ServerFailure)?;
        let view = state
            .snapshots
            .iter()
            .find(|(stored, _)| *stored == key)
            .map(|(_, view)| view.clone());
        if let Some(view) = &view {
            let prior = view.snapshot();
            if prior.same_contents(&snapshot) {
                return Ok(prior);
            }
        }
        state.generation = state
            .generation
            .checked_add(1)
            .ok_or(ProxyError::ServerFailure)?;
        snapshot.set_generation(state.generation);
        let snapshot = Arc::new(snapshot);
        if let Some(view) = view {
            *view.0.write().map_err(|_| ProxyError::ServerFailure)? = snapshot.clone();
        } else {
            state
                .snapshots
                .push((key, Arc::new(CatalogView(RwLock::new(snapshot.clone())))));
        }
        Ok(snapshot)
    }

    pub async fn refresh_catalog(
        &self,
        options: &ResolveOptions,
    ) -> Result<Arc<CatalogSnapshot>, ProxyError> {
        self.refresh_remote(options, true).await?;
        self.catalog(options).await
    }

    pub(crate) async fn refresh_remote(
        &self,
        options: &ResolveOptions,
        force: bool,
    ) -> Result<(), ProxyError> {
        self.validate_policy(&options.routing)?;
        if self.config.codex.remote_discovery
            && let Some(profile) = options.routing.bindings.get(&ProviderId::Codex)
        {
            let binding = self.binding(profile)?;
            let Some(identity) = self.codex_identity(binding).await else {
                self.invalidate_remote(profile);
                return Ok(());
            };
            let remote = self.remote_catalog(binding)?;
            let cancel = tokio_util::sync::CancellationToken::new();
            if let Ok(_lease) = self.budget.acquire(&cancel).await {
                let _ = remote.refresh(identity, force).await;
            }
        }
        Ok(())
    }

    async fn remote_snapshot(
        &self,
        policy: &ProfileRoutingPolicy,
    ) -> Option<([u8; 32], RemoteCatalogSnapshot)> {
        if !self.config.codex.remote_discovery {
            return None;
        }
        let profile = policy.bindings.get(&ProviderId::Codex)?;
        let remote = self.remote_catalogs.lock().ok()?.get(profile)?.clone();
        let identity = self.codex_identity(self.binding(profile).ok()?).await;
        if let Some(identity) = identity {
            remote
                .snapshot(identity)
                .map(|snapshot| (identity, snapshot))
        } else {
            remote.invalidate();
            None
        }
    }

    fn codex_auth(&self, binding: &CredentialBinding) -> Result<Arc<CodexAuthManager>, ProxyError> {
        Ok(Arc::new(CodexAuthManager::new(
            self.cache(binding)?,
            matches!(binding.source, CredentialSource::CodexCliReadOnly { .. }),
        )?))
    }

    async fn codex_identity(&self, binding: &CredentialBinding) -> Option<[u8; 32]> {
        let stored = self.cache(binding).ok()?.load().await.ok()??;
        let auth =
            crate::providers::codex::auth::token_store::StoredAuth::from_value(&stored.value)
                .ok()?;
        auth.account_id.as_ref()?;
        Some(auth.identity())
    }

    fn remote_catalog(
        &self,
        binding: &CredentialBinding,
    ) -> Result<Arc<CodexRemoteCatalog>, ProxyError> {
        let mut entries = self
            .remote_catalogs
            .lock()
            .map_err(|_| ProxyError::ServerFailure)?;
        if let Some(existing) = entries.get(&binding.profile) {
            return Ok(existing.clone());
        }
        let remote = Arc::new(CodexRemoteCatalog::new(
            self.codex_auth(binding)?,
            self.config.codex.protocol_version.clone(),
        )?);
        entries.insert(binding.profile.clone(), remote.clone());
        Ok(remote)
    }

    fn invalidate_remote(&self, profile: &CredentialProfileId) {
        if let Ok(entries) = self.remote_catalogs.lock()
            && let Some(remote) = entries.get(profile)
        {
            remote.invalidate();
        }
    }

    async fn reload_profile_views(&self, profile: &CredentialProfileId) {
        let views: Vec<_> = self
            .catalogs
            .lock()
            .map(|state| {
                state
                    .snapshots
                    .iter()
                    .filter(|(key, _)| key.routing.bindings.values().any(|id| id == profile))
                    .map(|(key, _)| key.routing.clone())
                    .collect()
            })
            .unwrap_or_default();
        for routing in views {
            let _ = self.catalog(&ResolveOptions { routing }).await;
        }
    }

    pub async fn auth_status(
        &self,
        profile: &CredentialProfileId,
    ) -> Result<CredentialStatus, ProxyError> {
        let entry = self.binding(profile)?;
        let (state, expires_at, code) = match &entry.source {
            CredentialSource::ClaudeClient => (CredentialState::ClientManaged, None, None),
            _ if entry.provider == ProviderId::Glm => {
                match self.glm_credential(entry)?.load().await? {
                    Some(key) => {
                        crate::auth::validate_glm_key(&key)?;
                        (CredentialState::Usable, None, None)
                    }
                    None => (CredentialState::Missing, None, Some("missing_credential")),
                }
            }
            _ if entry.provider == ProviderId::Codex => match self.cache(entry)?.load().await? {
                Some(crate::StoredCredential {
                    value: CredentialValue::Codex { expires_at, .. },
                    ..
                }) => {
                    if expires_at <= SystemTime::now() {
                        (
                            CredentialState::Expired,
                            Some(expires_at),
                            Some("expired_credential"),
                        )
                    } else {
                        (CredentialState::Usable, Some(expires_at), None)
                    }
                }
                Some(_) => return Err(StoreError::InvalidFormat.into()),
                None => (CredentialState::Missing, None, Some("missing_credential")),
            },
            _ => return Err(ProxyError::ClientManaged),
        };
        Ok(CredentialStatus {
            profile: profile.clone(),
            provider: entry.provider,
            mode: entry.source.mode(),
            state,
            expires_at,
            code,
        })
    }

    pub async fn auth_login(
        &self,
        profile: &CredentialProfileId,
        action: AuthAction,
        observer: Arc<dyn AuthObserver>,
        cancel: ShutdownSignal,
    ) -> Result<CredentialStatus, ProxyError> {
        let binding = self.owned_binding(profile)?;
        match (&action, binding.provider) {
            (AuthAction::CodexBrowser | AuthAction::CodexDevice, ProviderId::Codex) => (),
            (AuthAction::GlmApiKey(key), ProviderId::Glm) => crate::auth::validate_glm_key(key)?,
            _ => {
                return Err(ProxyError::InvalidConfiguration(
                    "auth_action_provider_mismatch",
                ));
            }
        }
        let cache = self.cache(binding)?;
        let _guard = tokio::select! { biased; _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled), guard = cache.lock_refresh() => guard };
        let process_lock = tokio::select! { biased; _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled), result = cache.lock_process() => result? };
        let previous = cache.reload().await?.map(|record| record.revision);
        let next = match action {
            AuthAction::GlmApiKey(key) => CredentialValue::Glm(key),
            action => {
                crate::providers::codex::auth::oauth::login(action, observer, cancel.clone())
                    .await?
            }
        };
        if cancel.is_cancelled() {
            return Err(ProxyError::AuthenticationCancelled);
        }
        self.invalidate_remote(profile);
        cache
            .compare_and_swap(previous, Some(next), Some(process_lock))
            .await?;
        self.invalidate_remote(profile);
        self.reload_profile_views(profile).await;
        self.auth_status(profile).await
    }

    pub async fn auth_logout(
        &self,
        profile: &CredentialProfileId,
    ) -> Result<CredentialStatus, ProxyError> {
        let entry = self.owned_binding(profile)?;
        let cache = self.cache(entry)?;
        let _guard = cache.lock_refresh().await;
        let process_lock = cache.lock_process().await?;
        self.invalidate_remote(profile);
        if let Some(stored) = cache.reload().await? {
            cache
                .compare_and_swap(Some(stored.revision), None, Some(process_lock))
                .await?;
        } else {
            cache.invalidate().await;
        }
        self.invalidate_remote(profile);
        self.reload_profile_views(profile).await;
        self.auth_status(profile).await
    }

    pub async fn diagnose(
        &self,
        policy: &ProfileRoutingPolicy,
    ) -> Result<DiagnosticReport, ProxyError> {
        self.validate_policy(policy)?;
        let mut report = DiagnosticReport {
            issues: Vec::new(),
            credentials: Vec::new(),
            catalog: None,
            glm_capability_table_version: None,
        };
        for (provider, id) in &policy.bindings {
            match self.auth_status(id).await {
                Ok(status) => {
                    if let Some(code) = status.code {
                        report.issues.push(DiagnosticEntry {
                            code,
                            severity: DiagnosticSeverity::Warning,
                            provider: Some(*provider),
                            model: None,
                        });
                    }
                    report.credentials.push(status);
                }
                Err(err) => report.issues.push(DiagnosticEntry {
                    code: err.code(),
                    severity: DiagnosticSeverity::Warning,
                    provider: Some(*provider),
                    model: None,
                }),
            }
        }
        report.catalog = Some(
            self.catalog(&ResolveOptions {
                routing: policy.clone(),
            })
            .await?,
        );
        if policy.allowed.contains(&ProviderId::Glm) {
            report.glm_capability_table_version = Some(glm::table_version());
            report.issues.push(DiagnosticEntry {
                code: "glm_coding_plan_terms_unverified",
                severity: DiagnosticSeverity::Warning,
                provider: Some(ProviderId::Glm),
                model: None,
            });
        }
        Ok(report)
    }

    pub async fn probe(&self, request: ProbeRequest) -> Result<ProbeReport, ProxyError> {
        self.validate_policy(&request.routing)?;
        if !request.explicitly_authorized {
            return Err(ProxyError::InvalidConfiguration(
                "live_probe_not_authorized",
            ));
        }
        if !request.routing.allowed.contains(&request.provider)
            || request
                .model
                .as_ref()
                .is_some_and(|model| model.provider() != request.provider)
            || request.timeout.is_zero()
        {
            return Err(ProxyError::InvalidConfiguration("invalid_probe_target"));
        }
        if request.timeout > Duration::from_secs(60) {
            return Err(ProxyError::InvalidConfiguration("probe_timeout_too_large"));
        }
        let outcome = if request.provider == ProviderId::Codex {
            let binding = self.binding(&request.routing.bindings[&ProviderId::Codex])?;
            if let Some(model) = &request.model {
                let snapshot = self
                    .catalog(&ResolveOptions {
                        routing: request.routing.clone(),
                    })
                    .await?;
                if snapshot.resolve(model.as_str()).is_err() {
                    return Err(ProxyError::InvalidConfiguration("invalid_probe_target"));
                }
            }
            if let Some(identity) = self.codex_identity(binding).await {
                let remote = self.remote_catalog(binding)?;
                let probe = async {
                    let cancel = tokio_util::sync::CancellationToken::new();
                    let _lease = self.budget.acquire(&cancel).await.map_err(|_| ())?;
                    Ok::<_, ()>(remote.probe(identity, request.timeout).await)
                };
                match tokio::time::timeout(request.timeout, probe).await {
                    Ok(Ok(outcome)) => outcome,
                    Ok(Err(())) => ProbeOutcome::Blocked,
                    Err(_) => ProbeOutcome::Unreachable,
                }
            } else {
                ProbeOutcome::AuthenticationRequired
            }
        } else {
            ProbeOutcome::Unsupported
        };
        let code = match outcome {
            ProbeOutcome::Available => "probe_available",
            ProbeOutcome::Blocked => "probe_blocked",
            ProbeOutcome::Unsupported => "no_supported_probe",
            ProbeOutcome::Skipped => "probe_skipped",
            ProbeOutcome::AuthenticationRequired => "authentication_required",
            ProbeOutcome::RateLimited => "probe_rate_limited",
            ProbeOutcome::Unreachable => "probe_unreachable",
        };
        Ok(ProbeReport {
            provider: request.provider,
            model: request.model,
            outcome,
            code,
        })
    }

    pub async fn prepare_glm_direct(
        &self,
        policy: &ProfileRoutingPolicy,
        model: &str,
    ) -> Result<GlmDirectSpec, ProxyError> {
        self.validate_policy(policy)?;
        if policy.mode != RoutingMode::Single(ProviderId::Glm) {
            return Err(ProxyError::InvalidConfiguration("direct_requires_glm_only"));
        }
        let requested = self
            .catalog(&ResolveOptions {
                routing: policy.clone(),
            })
            .await?;
        let entry = requested
            .resolve(model)
            .map_err(|_| ProxyError::InvalidConfiguration("unknown_glm_model"))?;
        let binding = self.binding(&entry.credential_profile)?;
        let bearer = self
            .glm_credential(binding)?
            .load()
            .await?
            .ok_or(ProxyError::MissingCredential)?;
        crate::auth::validate_glm_key(&bearer)?;
        Ok(GlmDirectSpec::new(
            GLM_ENDPOINT,
            entry.clone(),
            glm::TOOL_SEARCH_HINT,
            glm::DISABLED_TOOLS,
            bearer,
        ))
    }

    pub fn validate_policy(&self, policy: &ProfileRoutingPolicy) -> Result<(), ProxyError> {
        policy.validate()?;
        for (provider, id) in &policy.bindings {
            if self.binding(id)?.provider != *provider {
                return Err(ProxyError::InvalidConfiguration(
                    "credential_binding_provider_mismatch",
                ));
            }
        }
        Ok(())
    }

    fn glm_credential(&self, binding: &CredentialBinding) -> Result<GlmCredential, ProxyError> {
        match &binding.source {
            CredentialSource::EphemeralGlm { key } => Ok(GlmCredential::Ephemeral(key.clone())),
            CredentialSource::Owned { .. } | CredentialSource::OpenCodeGlmReadOnly { .. } => {
                Ok(GlmCredential::Store(self.cache(binding)?))
            }
            _ => Err(ProxyError::InvalidConfiguration(
                "credential_provider_mismatch",
            )),
        }
    }

    fn cache(&self, binding: &CredentialBinding) -> Result<Arc<CredentialCache>, ProxyError> {
        let mut stores = self.stores.lock().map_err(|_| ProxyError::ServerFailure)?;
        if let Some(cache) = stores.get(&binding.profile) {
            return Ok(cache.clone());
        }
        let store = make_store(&self.config.paths, binding)?;
        let cache = CredentialCache::new(store, binding.profile.clone());
        let cache = if matches!(binding.source, CredentialSource::Owned { .. }) {
            cache.with_process_lock(
                self.config.paths.state_dir.join("credentials"),
                binding.provider.as_str(),
            )
        } else {
            cache
        };
        let cache = Arc::new(cache);
        stores.insert(binding.profile.clone(), cache.clone());
        Ok(cache)
    }

    fn binding(&self, profile: &CredentialProfileId) -> Result<&CredentialBinding, ProxyError> {
        self.config
            .credentials
            .iter()
            .find(|entry| &entry.profile == profile)
            .ok_or(ProxyError::InvalidConfiguration(
                "unknown_credential_profile",
            ))
    }

    fn owned_binding(
        &self,
        profile: &CredentialProfileId,
    ) -> Result<&CredentialBinding, ProxyError> {
        let entry = self.binding(profile)?;
        match entry.source {
            CredentialSource::Owned { .. } => Ok(entry),
            CredentialSource::ClaudeClient => Err(ProxyError::ClientManaged),
            _ => Err(ProxyError::ReadOnly),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExitStatus {
    pub forced: bool,
}

/// An owning handle for a running instance.
pub struct ProxyHandle {
    addr: SocketAddr,
    catalog: Arc<CatalogView>,
    server: crate::server::ServerHandle,
}

impl fmt::Debug for ProxyHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyHandle")
            .field("addr", &self.addr)
            .field("health", &self.health())
            .finish_non_exhaustive()
    }
}

impl ProxyHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
    pub fn health(&self) -> HealthInfo {
        self.server.health()
    }
    pub fn catalog(&self) -> Arc<CatalogSnapshot> {
        self.catalog.snapshot()
    }
    pub fn request_shutdown(&self) {
        self.server.request_shutdown();
    }
    pub async fn wait(&mut self) -> Result<ExitStatus, ProxyError> {
        self.server.wait().await
    }
    pub async fn shutdown(&mut self, grace: Duration) -> Result<ExitStatus, ProxyError> {
        self.server.shutdown(grace).await
    }
}

#[cfg(test)]
use crate::ProfileName;

#[cfg(test)]
#[path = "runtime_m3_tests.rs"]
mod m3_tests;

#[cfg(test)]
#[path = "runtime_m2_tests.rs"]
mod m2_tests;
#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
