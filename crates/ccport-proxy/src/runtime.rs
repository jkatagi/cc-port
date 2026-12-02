use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    net::SocketAddr,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

use tokio::net::TcpListener;

use crate::auth::{cache::CredentialCache, storage::make_store};
use crate::budget::OpenAiBudget;
use crate::compat::resilience::CircuitBreaker;
use crate::diagnostics::Diagnostics;
use crate::gateway::{Backend, Gateway, GlmCredential};
use crate::providers::{
    anthropic::{CLAUDE_ENDPOINT, ClaudeRelay},
    glm::{self, GLM_ENDPOINT, GlmAdapter},
    openai::{
        OpenAiRegistrationBinding, SiwcManager, responses::SiwcResponses, storage::SiwcStore,
    },
};
use crate::{
    AuthAction, AuthObserver, CatalogSnapshot, CredentialBinding, CredentialProfileId,
    CredentialSource, CredentialState, CredentialStatus, CredentialValue, DiagnosticEntry,
    DiagnosticReport, DiagnosticSeverity, ExecutionSurface, GlmDirectSpec, HealthInfo, HealthState,
    InstanceId, ListenSpec, LogoutOptions, LogoutOutcome, ModelAvailability, ProbeOutcome,
    ProbeReport, ProbeRequest, ProfileRoutingPolicy, ProviderId, ProxyCapability, ProxyConfig,
    ProxyError, PublicModelId, ResolveOptions, RoutingMode, RuntimeConfig, ShutdownSignal,
};

type Breakers = BTreeMap<(ProviderId, CredentialProfileId, String), Arc<CircuitBreaker>>;

#[derive(Clone)]
pub struct ProxyRuntime {
    config: Arc<RuntimeConfig>,
    stores: Arc<Mutex<BTreeMap<CredentialProfileId, Arc<CredentialCache>>>>,
    budget: Arc<OpenAiBudget>,
    claude_models: Option<Arc<BTreeSet<PublicModelId>>>,
    catalogs: Arc<Mutex<CatalogState>>,
    openai: Arc<Mutex<BTreeMap<CredentialProfileId, Arc<SiwcManager>>>>,
    expected_openai: BTreeMap<CredentialProfileId, OpenAiRegistrationBinding>,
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
            .field("credentials", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl ProxyRuntime {
    /// Construction validates configuration only; it does not access files, credentials, or the network.
    pub fn new(config: RuntimeConfig) -> Result<Self, ProxyError> {
        config.validate()?;
        let budget = Arc::new(OpenAiBudget::new(config.openai.max_concurrent));
        let diagnostics = Arc::new(Diagnostics::new(
            config.paths.diagnostics_dir.clone(),
            config.diagnostics.clone(),
        ));
        Ok(Self {
            config: Arc::new(config),
            stores: Arc::new(Mutex::new(BTreeMap::new())),
            budget,
            claude_models: None,
            catalogs: Arc::new(Mutex::new(CatalogState::default())),
            openai: Arc::new(Mutex::new(BTreeMap::new())),
            expected_openai: BTreeMap::new(),
            diagnostics,
            breakers: Arc::new(Mutex::new(BTreeMap::new())),
        })
    }

    /// Bind managed launch/resumption to a previously observed OpenAI enrollment.
    pub fn with_openai_registration_binding(
        mut self,
        profile: CredentialProfileId,
        expected: OpenAiRegistrationBinding,
    ) -> Result<Self, ProxyError> {
        if self.binding(&profile)?.provider != ProviderId::OpenAi {
            return Err(ProxyError::InvalidConfiguration(
                "credential_binding_provider_mismatch",
            ));
        }
        self.expected_openai.insert(profile, expected);
        Ok(self)
    }

    /// Read the local verified enrollment, without performing network I/O or refreshing tokens.
    pub async fn openai_registration_binding(
        &self,
        profile: &CredentialProfileId,
    ) -> Result<Option<OpenAiRegistrationBinding>, ProxyError> {
        self.siwc(self.binding(profile)?)?.binding().await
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
        self.start_with_endpoints(config, BTreeMap::new()).await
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
        self.start_with_endpoints(config, endpoints).await
    }

    async fn start_with_endpoints(
        &self,
        config: ProxyConfig,
        mut test_endpoints: BTreeMap<ProviderId, String>,
    ) -> Result<ProxyHandle, ProxyError> {
        self.validate_policy(&config.routing)?;
        if config.routing.allowed.contains(&ProviderId::OpenAi) {
            if config.surface != ExecutionSurface::ManagedLaunch {
                return Err(ProxyError::InvalidConfiguration(
                    "siwc_standalone_serve_forbidden",
                ));
            }
            if !matches!(&config.bind, ListenSpec::Address(address) if address.port() == 0) {
                return Err(ProxyError::InvalidConfiguration(
                    "siwc_requires_ephemeral_listener",
                ));
            }
        }
        config.bind.validate()?;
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
                    ProviderId::OpenAi => "https://api.openai.com/v1/responses".to_owned(),
                    ProviderId::Claude => CLAUDE_ENDPOINT.to_owned(),
                    ProviderId::Glm => GLM_ENDPOINT.to_owned(),
                });
            let breaker = self.breaker(provider, profile, &endpoint)?;
            let backend = match provider {
                ProviderId::OpenAi => {
                    let auth = self.siwc(binding)?;
                    let enrollment = auth.binding().await?;
                    if let Some(expected) = self.expected_openai.get(profile)
                        && Some(expected) != enrollment.as_ref()
                    {
                        return Err(ProxyError::InvalidConfiguration(
                            "siwc_registration_changed",
                        ));
                    }
                    #[cfg(test)]
                    let client = SiwcResponses::for_test(&endpoint)?;
                    #[cfg(not(test))]
                    let client = SiwcResponses::new()?;
                    Backend::OpenAi {
                        client,
                        auth,
                        enrollment,
                        budget: self.budget.clone(),
                    }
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
        let capabilities = [
            ProxyCapability::Messages,
            ProxyCapability::CountTokens,
            ProxyCapability::CatalogV1,
        ]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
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
        let server = crate::server::start(listener, config.ingress, health, dispatch)?;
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
        let openai = if let Some(profile) = options.routing.bindings.get(&ProviderId::OpenAi) {
            self.siwc(self.binding(profile)?)?.cached_models().await?
        } else {
            None
        };
        let mut snapshot = crate::catalog::sources::build(
            &options.routing,
            &statuses,
            self.claude_models.as_deref(),
            openai.as_ref().map(|(binding, cache)| (binding, cache)),
        )?;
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
        self.validate_policy(&options.routing)?;
        if let Some(profile) = options.routing.bindings.get(&ProviderId::OpenAi) {
            let result = self.siwc(self.binding(profile)?)?.refresh_models().await;
            self.reload_profile_views(profile).await;
            result?;
        }
        self.catalog(options).await
    }

    fn siwc(&self, binding: &CredentialBinding) -> Result<Arc<SiwcManager>, ProxyError> {
        let CredentialSource::Owned { backend } = binding.source else {
            return Err(ProxyError::InvalidConfiguration(
                "credential_binding_provider_mismatch",
            ));
        };
        if binding.provider != ProviderId::OpenAi {
            return Err(ProxyError::InvalidConfiguration(
                "credential_binding_provider_mismatch",
            ));
        }
        let mut managers = self.openai.lock().map_err(|_| ProxyError::ServerFailure)?;
        if let Some(manager) = managers.get(&binding.profile) {
            return Ok(manager.clone());
        }
        let store = SiwcStore::new(&self.config.paths.state_dir, &binding.profile, backend);
        let manager = Arc::new(SiwcManager::new(store)?);
        managers.insert(binding.profile.clone(), manager.clone());
        Ok(manager)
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
        if entry.provider == ProviderId::OpenAi {
            return self.siwc(entry)?.status(entry).await;
        }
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
            _ => return Err(ProxyError::ClientManaged),
        };
        Ok(CredentialStatus {
            profile: profile.clone(),
            provider: entry.provider,
            mode: entry.source.mode(),
            state,
            expires_at,
            code,
            client_registered: None,
            granted_scopes_present: None,
            chatgpt_tokens_use_direct: None,
            resource_invoke_granted: None,
            last_observed_at: None,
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
            (AuthAction::OpenAiSiwcBrowser, ProviderId::OpenAi) => {
                let options = crate::SiwcLoginOptions::default();
                self.siwc(binding)?
                    .login(&options, observer, cancel)
                    .await?;
                self.reload_profile_views(profile).await;
                return self.auth_status(profile).await;
            }
            (AuthAction::OpenAiSiwc(options), ProviderId::OpenAi) => {
                self.siwc(binding)?.login(options, observer, cancel).await?;
                self.reload_profile_views(profile).await;
                return self.auth_status(profile).await;
            }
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
        let AuthAction::GlmApiKey(key) = action else {
            unreachable!()
        };
        let next = CredentialValue::Glm(key);
        if cancel.is_cancelled() {
            return Err(ProxyError::AuthenticationCancelled);
        }
        cache
            .compare_and_swap(previous, Some(next), Some(process_lock))
            .await?;
        self.reload_profile_views(profile).await;
        self.auth_status(profile).await
    }

    pub async fn auth_logout(
        &self,
        profile: &CredentialProfileId,
        options: LogoutOptions,
    ) -> Result<LogoutOutcome, ProxyError> {
        let entry = self.owned_binding(profile)?;
        if entry.provider == ProviderId::OpenAi {
            let result = self.siwc(entry)?.logout(options).await;
            self.reload_profile_views(profile).await;
            return result;
        }
        let cache = self.cache(entry)?;
        let _guard = cache.lock_refresh().await;
        let process_lock = cache.lock_process().await?;
        let local_session_cleared = if let Some(stored) = cache.reload().await? {
            cache
                .compare_and_swap(Some(stored.revision), None, Some(process_lock))
                .await?;
            true
        } else {
            cache.invalidate().await;
            false
        };
        self.reload_profile_views(profile).await;
        Ok(LogoutOutcome {
            local_session_cleared,
            already_signed_out: !local_session_cleared,
            ..LogoutOutcome::default()
        })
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
        let outcome = if request.provider == ProviderId::OpenAi {
            let binding = self.binding(&request.routing.bindings[&ProviderId::OpenAi])?;
            let auth = self.siwc(binding)?;
            let slug = request
                .model
                .as_ref()
                .and_then(|model| model.as_str().strip_prefix("openai:"));
            tokio::time::timeout(request.timeout, auth.probe(slug))
                .await
                .unwrap_or(ProbeOutcome::Unreachable)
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
#[path = "runtime_siwc_tests.rs"]
mod tests;
