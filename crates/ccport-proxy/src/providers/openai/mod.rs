mod oauth;
mod oidc;
pub(crate) mod responses;
pub(crate) mod storage;

use std::{
    collections::BTreeSet,
    fmt,
    sync::Arc,
    time::{Duration, SystemTime},
};

use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use self::{
    oauth::{RefreshError, SiwcOAuth},
    storage::{CachedModel, PersistedModels, ProcessLock, Registration, SiwcStore},
};
use crate::{
    AuthObserver, CredentialBinding, CredentialState, CredentialStatus, LogoutOptions,
    LogoutOutcome, ProbeOutcome, ProxyError, PublicModelId, ShutdownSignal, SiwcCredential,
    StoreError,
};

const ISSUER: &str = "https://auth.openai.com";
const MODELS_ENDPOINT: &str = "https://api.openai.com/v1/models";
const DIRECT_SCOPE: &str = "chatgpt.tokens.use.direct";
const RESOURCE_SCOPE: &str = "resource.invoke";
const MAX_MODELS_BYTES: usize = 2 * 1024 * 1024;

/// Opaque identity of a verified SIWC enrollment. Not a token or a source of authorization.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAiRegistrationBinding([u8; 32]);

impl fmt::Debug for OpenAiRegistrationBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

fn digest(parts: &[&str]) -> [u8; 32] {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize().into()
}

impl OpenAiRegistrationBinding {
    fn new(enrollment: &Registration, session: &SiwcCredential) -> Self {
        Self(digest(&[
            "ccport-siwc-enrollment-v1",
            &session.issuer,
            &enrollment.client_id,
            &session.sub_digest,
            &enrollment.generation,
        ]))
    }
}

pub(crate) struct SiwcManager {
    store: SiwcStore,
    oauth: SiwcOAuth,
    issuer: String,
    models: reqwest::Client,
    models_endpoint: String,
    mutations: Mutex<()>,
}

impl SiwcManager {
    pub(crate) fn new(store: SiwcStore) -> Result<Self, ProxyError> {
        Self::configured(store, SiwcOAuth::new()?, ISSUER, MODELS_ENDPOINT)
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        store: SiwcStore,
        issuer: &str,
        models: &str,
    ) -> Result<Self, ProxyError> {
        Self::configured(store, SiwcOAuth::for_test(issuer)?, issuer, models)
    }

    fn configured(
        store: SiwcStore,
        oauth: SiwcOAuth,
        issuer: &str,
        models_endpoint: &str,
    ) -> Result<Self, ProxyError> {
        let models = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| ProxyError::ServerFailure)?;
        Ok(Self {
            store,
            oauth,
            issuer: issuer.into(),
            models,
            models_endpoint: models_endpoint.into(),
            mutations: Mutex::new(()),
        })
    }

    fn matches_enrollment(&self, registration: &Registration, session: &SiwcCredential) -> bool {
        registration.client_id == session.client_id
            && registration.sub_digest.as_deref() == Some(&session.sub_digest)
            && self.issuer == session.issuer
            && uuid::Uuid::parse_str(&registration.generation).is_ok()
    }

    async fn read_session(
        &self,
    ) -> Result<(Option<Registration>, Option<SiwcCredential>), ProxyError> {
        let session = self.store.session().await?;
        let registration = self.store.registration().await?;
        let session = session.filter(|session| {
            registration
                .as_ref()
                .is_some_and(|r| self.matches_enrollment(r, session))
        });
        Ok((registration, session))
    }

    pub(crate) async fn binding(&self) -> Result<Option<OpenAiRegistrationBinding>, ProxyError> {
        let (registration, session) = self.read_session().await?;
        Ok(registration
            .as_ref()
            .zip(session.as_ref())
            .map(|(r, s)| OpenAiRegistrationBinding::new(r, s)))
    }

    pub(crate) async fn status(
        &self,
        binding: &CredentialBinding,
    ) -> Result<CredentialStatus, ProxyError> {
        let (registration, session) = self.read_session().await?;
        let scopes = session
            .as_ref()
            .and_then(|session| session.granted_scopes.as_ref());
        let (state, code) = match &session {
            None => (CredentialState::Missing, Some("missing_credential")),
            Some(session) if !permits_api(session) => {
                (CredentialState::Unavailable, Some("siwc_scope_not_granted"))
            }
            Some(session) if session.expires_at <= SystemTime::now() => {
                (CredentialState::Expired, Some("expired_credential"))
            }
            Some(_) => (CredentialState::Usable, None),
        };
        Ok(CredentialStatus {
            profile: binding.profile.clone(),
            provider: binding.provider,
            mode: binding.source.mode(),
            state,
            code,
            expires_at: session.as_ref().map(|s| s.expires_at),
            client_registered: Some(registration.is_some()),
            granted_scopes_present: session.as_ref().map(|_| scopes.is_some()),
            chatgpt_tokens_use_direct: session
                .as_ref()
                .map(|_| scopes.is_some_and(|s| s.contains(DIRECT_SCOPE))),
            resource_invoke_granted: session
                .as_ref()
                .map(|_| scopes.is_some_and(|s| s.contains(RESOURCE_SCOPE))),
            last_observed_at: session.as_ref().map(|s| s.observed_at),
        })
    }

    pub(crate) async fn login(
        &self,
        options: &crate::SiwcLoginOptions,
        observer: Arc<dyn AuthObserver>,
        cancel: ShutdownSignal,
    ) -> Result<(), ProxyError> {
        let host = self.store.host_id().await?;
        let previous = self.store.registration().await?;
        let previous_revision = self.store.session().await?.map(|session| session.revision);
        let grant = self
            .oauth
            .login_with_options(
                &host,
                previous.as_ref().map(|r| r.client_id.as_str()),
                options,
                observer,
                cancel.clone(),
            )
            .await?;
        let _single_flight = tokio::select! { biased; _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled), guard = self.mutations.lock() => guard };
        let lock = tokio::select! { biased; _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled), lock = self.store.lock() => lock? };
        if cancel.is_cancelled() {
            return Err(ProxyError::AuthenticationCancelled);
        }
        if self.store.registration().await? != previous {
            return Err(StoreError::Conflict.into());
        }
        let sub_digest: String = digest(&["ccport-siwc-subject-v1", &self.issuer, &grant.sub])
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let registration = match previous {
            Some(mut current) => {
                if current.client_id != grant.client_id
                    || current
                        .sub_digest
                        .as_ref()
                        .is_some_and(|s| *s != sub_digest)
                {
                    return Err(ProxyError::InvalidConfiguration(
                        "siwc_account_changed_forget_registration",
                    ));
                }
                current.sub_digest = Some(sub_digest.clone());
                current
            }
            None => Registration::new(grant.client_id.clone(), Some(sub_digest.clone())),
        };
        let prior = self.store.session().await?.map(|s| s.revision);
        if prior != previous_revision {
            return Err(StoreError::Conflict.into());
        }
        let next = SiwcCredential {
            client_id: grant.client_id,
            sub_digest,
            issuer: self.issuer.clone(),
            access: grant.tokens.access,
            refresh: grant.tokens.refresh,
            expires_at: grant.tokens.expires_at,
            granted_scopes: grant.tokens.granted_scopes,
            observed_at: SystemTime::now(),
            revision: next_revision(prior)?,
        };
        self.store.save_models(&lock, None).await?;
        self.store
            .save_registration(&lock, Some(registration))
            .await?;
        self.store.save_session(&lock, prior, Some(next)).await?;
        Ok(())
    }

    pub(crate) async fn logout(&self, options: LogoutOptions) -> Result<LogoutOutcome, ProxyError> {
        let _single_flight = self.mutations.lock().await;
        let lock = self.store.lock().await?;
        let current = self.store.session().await?;
        let remote_revoked = if let Some(session) = &current
            && session.issuer == self.issuer
            && let Some(refresh) = &session.refresh
        {
            self.oauth.revoke(&session.client_id, refresh).await
        } else {
            false
        };
        if let Some(session) = &current {
            self.store
                .save_session(&lock, Some(session.revision), None)
                .await?;
        }
        self.store.save_models(&lock, None).await?;
        let registration_forgotten =
            options.forget_registration && self.store.registration().await?.is_some();
        if registration_forgotten {
            self.store.save_registration(&lock, None).await?;
        }
        Ok(LogoutOutcome {
            remote_revoked,
            local_session_cleared: current.is_some(),
            registration_forgotten,
            already_signed_out: current.is_none(),
        })
    }

    pub(crate) async fn cached_models(
        &self,
    ) -> Result<Option<(OpenAiRegistrationBinding, PersistedModels)>, ProxyError> {
        let (Some(registration), Some(session)) = self.read_session().await? else {
            return Ok(None);
        };
        if !permits_api(&session) {
            return Ok(None);
        }
        let binding = OpenAiRegistrationBinding::new(&registration, &session);
        let cache = self.store.models().await?.filter(|cache| {
            cache.client_id == session.client_id
                && cache.sub_digest == session.sub_digest
                && cache.registration_generation == registration.generation
        });
        // Discard an offline read raced by logout or a different enrollment.
        if self.binding().await?.as_ref() != Some(&binding) {
            return Ok(None);
        }
        Ok(cache.map(|rows| (binding, rows)))
    }

    pub(crate) async fn access(
        &self,
        expected: &OpenAiRegistrationBinding,
    ) -> Result<SiwcCredential, ProxyError> {
        let (registration, session) = self.read_session().await?;
        let (_, session) = self.checked(registration, session, Some(expected))?;
        if session.expires_at > SystemTime::now() {
            return Ok(session);
        }
        let _single_flight = self.mutations.lock().await;
        let lock = self.store.lock().await?;
        self.credential_locked(&lock, Some(expected))
            .await
            .map(|(_, session)| session)
    }

    fn checked(
        &self,
        registration: Option<Registration>,
        session: Option<SiwcCredential>,
        expected: Option<&OpenAiRegistrationBinding>,
    ) -> Result<(Registration, SiwcCredential), ProxyError> {
        let (registration, session) = registration
            .zip(session)
            .ok_or(ProxyError::MissingCredential)?;
        if expected.is_some_and(|wanted| {
            *wanted != OpenAiRegistrationBinding::new(&registration, &session)
        }) {
            return Err(ProxyError::InvalidConfiguration(
                "siwc_registration_changed",
            ));
        }
        if !permits_api(&session) {
            return Err(ProxyError::InvalidConfiguration("siwc_scope_not_granted"));
        }
        Ok((registration, session))
    }

    async fn credential_locked(
        &self,
        lock: &ProcessLock,
        expected: Option<&OpenAiRegistrationBinding>,
    ) -> Result<(Registration, SiwcCredential), ProxyError> {
        let (registration, session) = self.read_session().await?;
        let (registration, mut session) = self.checked(registration, session, expected)?;
        if session.expires_at > SystemTime::now() {
            return Ok((registration, session));
        }
        let refresh = session
            .refresh
            .as_ref()
            .ok_or(ProxyError::MissingCredential)?;
        let prior = session.revision;
        let next = next_revision(Some(prior))?;
        match self.oauth.refresh(&session.client_id, refresh).await {
            Ok(tokens) => {
                session.access = tokens.access;
                session.refresh = tokens.refresh;
                session.expires_at = tokens.expires_at;
                // A refresh omitting `scope` preserves the existing grant, never expands it.
                if tokens.granted_scopes.is_some() {
                    session.granted_scopes = tokens.granted_scopes;
                }
                session.observed_at = SystemTime::now();
                session.revision = next;
                self.store
                    .save_session(lock, Some(prior), Some(session.clone()))
                    .await?;
                if !permits_api(&session) {
                    self.store.save_models(lock, None).await?;
                    return Err(ProxyError::InvalidConfiguration("siwc_scope_not_granted"));
                }
                Ok((registration, session))
            }
            Err(RefreshError::InvalidOrRevoked) => {
                self.store.save_session(lock, Some(prior), None).await?;
                self.store.save_models(lock, None).await?;
                Err(ProxyError::MissingCredential)
            }
            Err(RefreshError::Transient) => Err(ProxyError::ServerFailure),
        }
    }

    pub(crate) async fn refresh_models(&self) -> Result<(), ProxyError> {
        let _single_flight = self.mutations.lock().await;
        let lock = self.store.lock().await?;
        let (registration, session) = self.credential_locked(&lock, None).await?;
        let models = self
            .fetch_models(&session)
            .await
            .map_err(|outcome| match outcome {
                ProbeOutcome::AuthenticationRequired => ProxyError::AuthenticationFailed,
                ProbeOutcome::Blocked => {
                    ProxyError::InvalidConfiguration("siwc_models_not_authorized")
                }
                ProbeOutcome::RateLimited => {
                    ProxyError::InvalidConfiguration("siwc_models_rate_limited")
                }
                _ => ProxyError::ServerFailure,
            })?;
        self.store
            .save_models(
                &lock,
                Some(PersistedModels {
                    client_id: session.client_id,
                    sub_digest: session.sub_digest,
                    registration_generation: registration.generation,
                    models,
                    observed_at: SystemTime::now(),
                }),
            )
            .await
    }

    pub(crate) async fn probe(&self, slug: Option<&str>) -> ProbeOutcome {
        let Ok((registration, session)) = self.read_session().await else {
            return ProbeOutcome::Unreachable;
        };
        // A probe never rotates credentials or updates the catalog cache.
        let Ok((_, session)) = self.checked(registration, session, None) else {
            return ProbeOutcome::AuthenticationRequired;
        };
        if session.expires_at <= SystemTime::now() {
            return ProbeOutcome::AuthenticationRequired;
        }
        match self.fetch_models(&session).await {
            Ok(models) if slug.is_none_or(|slug| models.iter().any(|model| model.slug == slug)) => {
                ProbeOutcome::Available
            }
            Ok(_) => ProbeOutcome::Blocked,
            Err(outcome) => outcome,
        }
    }

    async fn fetch_models(
        &self,
        session: &SiwcCredential,
    ) -> Result<Vec<CachedModel>, ProbeOutcome> {
        let mut response = self
            .models
            .get(&self.models_endpoint)
            .bearer_auth(session.access.expose_secret())
            .send()
            .await
            .map_err(|_| ProbeOutcome::Unreachable)?;
        match response.status().as_u16() {
            200 => (),
            401 => return Err(ProbeOutcome::AuthenticationRequired),
            403 => return Err(ProbeOutcome::Blocked),
            429 => return Err(ProbeOutcome::RateLimited),
            _ => return Err(ProbeOutcome::Unreachable),
        }
        if response
            .content_length()
            .is_some_and(|n| n > MAX_MODELS_BYTES as u64)
        {
            return Err(ProbeOutcome::Unreachable);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| ProbeOutcome::Unreachable)?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_MODELS_BYTES {
                return Err(ProbeOutcome::Unreachable);
            }
            bytes.extend_from_slice(&chunk);
        }
        parse_models(&bytes).ok_or(ProbeOutcome::Unreachable)
    }
}

fn next_revision(prior: Option<u64>) -> Result<u64, ProxyError> {
    prior
        .unwrap_or(0)
        .checked_add(1)
        .ok_or(StoreError::Conflict.into())
}

fn permits_api(session: &SiwcCredential) -> bool {
    session
        .granted_scopes
        .as_ref()
        .is_some_and(|scopes| scopes.contains(DIRECT_SCOPE) && scopes.contains(RESOURCE_SCOPE))
}

fn parse_models(bytes: &[u8]) -> Option<Vec<CachedModel>> {
    #[derive(Deserialize)]
    struct Models {
        models: Vec<Row>,
    }
    #[derive(Deserialize)]
    struct Row {
        visibility: String,
        slug: Option<String>,
        display_name: Option<String>,
    }
    let models: Models = serde_json::from_slice(bytes).ok()?;
    let mut result = Vec::new();
    let mut seen = BTreeSet::new();
    for row in models
        .models
        .into_iter()
        .filter(|row| row.visibility == "list")
    {
        let slug = row.slug?;
        let display_name = row.display_name?;
        if result.len() >= 1000
            || display_name.trim().is_empty()
            || display_name.len() > 256
            || display_name.chars().any(char::is_control)
        {
            return None;
        }
        PublicModelId::new(format!("openai:{slug}")).ok()?;
        if !seen.insert(slug.clone()) {
            return None;
        }
        result.push(CachedModel { slug, display_name });
    }
    Some(result)
}
