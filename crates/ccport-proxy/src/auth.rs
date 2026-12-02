pub(crate) mod cache;
pub(crate) mod storage;

use std::{collections::BTreeSet, fmt, path::PathBuf, time::SystemTime};

use secrecy::{ExposeSecret, SecretString};
use thiserror::Error;

use crate::{CredentialProfileId, ModelEntry, ProviderId, ProxyError};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OwnedBackend {
    Keychain,
    File,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CredentialMode {
    Owned(OwnedBackend),
    OpenCodeGlmReadOnly,
    EphemeralGlm,
    ClaudeClient,
}

#[derive(Clone)]
pub enum CredentialSource {
    Owned { backend: OwnedBackend },
    OpenCodeGlmReadOnly { auth_file: PathBuf },
    EphemeralGlm { key: Option<SecretString> },
    ClaudeClient,
}

impl fmt::Debug for CredentialSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EphemeralGlm { .. } => f.write_str("EphemeralGlm { key: <redacted> }"),
            source => fmt::Debug::fmt(&source.mode(), f),
        }
    }
}

impl CredentialSource {
    pub const fn mode(&self) -> CredentialMode {
        match self {
            Self::Owned { backend } => CredentialMode::Owned(*backend),
            Self::OpenCodeGlmReadOnly { .. } => CredentialMode::OpenCodeGlmReadOnly,
            Self::EphemeralGlm { .. } => CredentialMode::EphemeralGlm,
            Self::ClaudeClient => CredentialMode::ClaudeClient,
        }
    }

    pub(crate) fn validate(&self, provider: ProviderId) -> Result<(), ProxyError> {
        match (self, provider) {
            (Self::Owned { .. }, ProviderId::OpenAi | ProviderId::Glm)
            | (Self::ClaudeClient, ProviderId::Claude) => Ok(()),
            (Self::OpenCodeGlmReadOnly { auth_file }, ProviderId::Glm) => {
                if auth_file.is_absolute() {
                    Ok(())
                } else {
                    Err(ProxyError::InvalidConfiguration("relative_auth_file"))
                }
            }
            (Self::EphemeralGlm { key }, ProviderId::Glm) => match key {
                Some(key) if !key.expose_secret().is_empty() => validate_glm_key(key),
                _ => Ok(()),
            },
            _ => Err(ProxyError::InvalidConfiguration(
                "credential_provider_mismatch",
            )),
        }
    }
}

pub(crate) fn validate_glm_key(key: &SecretString) -> Result<(), ProxyError> {
    if valid_glm_bearer(key.expose_secret()) {
        Ok(())
    } else {
        Err(ProxyError::InvalidConfiguration("invalid_glm_bearer"))
    }
}

pub(crate) fn valid_glm_bearer(key: &str) -> bool {
    let token = key.trim_end_matches('=');
    !token.is_empty()
        && key.len() <= 4096
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.~+/".contains(&byte))
}

#[derive(Clone, Debug)]
pub struct CredentialBinding {
    pub profile: CredentialProfileId,
    pub provider: ProviderId,
    pub source: CredentialSource,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CredentialRevision(pub u64);

#[derive(Clone)]
pub enum CredentialValue {
    OpenAiSiwc { credential: SiwcCredential },
    Glm(SecretString),
}

impl fmt::Debug for CredentialValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(Clone)]
pub struct SiwcCredential {
    pub(crate) client_id: String,
    pub(crate) sub_digest: String,
    pub(crate) issuer: String,
    pub(crate) access: SecretString,
    pub(crate) refresh: Option<SecretString>,
    pub(crate) expires_at: SystemTime,
    pub(crate) granted_scopes: Option<BTreeSet<String>>,
    pub(crate) observed_at: SystemTime,
    pub(crate) revision: u64,
}

impl fmt::Debug for SiwcCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(Clone, Debug)]
pub struct StoredCredential {
    pub revision: CredentialRevision,
    pub value: CredentialValue,
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StoreError {
    #[error("Credentials were updated by another operation")]
    Conflict,
    #[error("Credential source is read-only")]
    ReadOnly,
    #[error("Access to the credential store was denied")]
    PermissionDenied,
    #[error("Credential store has an invalid format")]
    InvalidFormat,
    #[error("Could not access the credential store")]
    Unavailable,
}

pub trait CredentialStore: Send + Sync {
    fn load(&self, key: &CredentialProfileId) -> Result<Option<StoredCredential>, StoreError>;
    fn compare_and_swap(
        &self,
        key: &CredentialProfileId,
        expected: Option<CredentialRevision>,
        next: Option<CredentialValue>,
    ) -> Result<CredentialRevision, StoreError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CredentialState {
    Usable,
    Missing,
    Expired,
    ClientManaged,
    Unavailable,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CredentialStatus {
    pub profile: CredentialProfileId,
    pub provider: ProviderId,
    pub mode: CredentialMode,
    pub state: CredentialState,
    pub expires_at: Option<SystemTime>,
    pub code: Option<&'static str>,
    pub client_registered: Option<bool>,
    pub granted_scopes_present: Option<bool>,
    pub chatgpt_tokens_use_direct: Option<bool>,
    pub resource_invoke_granted: Option<bool>,
    pub last_observed_at: Option<SystemTime>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LogoutOptions {
    pub forget_registration: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LogoutOutcome {
    pub remote_revoked: bool,
    pub local_session_cleared: bool,
    pub registration_forgotten: bool,
    pub already_signed_out: bool,
}

pub trait ManualCallbackReader: Send + Sync {
    fn read_callback_url(
        &self,
        cancel: crate::ShutdownSignal,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<SecretString, ProxyError>> + Send + '_>,
    >;
}

#[derive(Clone, Default)]
pub struct SiwcLoginOptions {
    pub callback_port: Option<u16>,
    pub manual_callback: Option<std::sync::Arc<dyn ManualCallbackReader>>,
}

impl fmt::Debug for SiwcLoginOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SiwcLoginOptions")
            .field("callback_port", &self.callback_port)
            .field("manual_callback", &self.manual_callback.is_some())
            .finish()
    }
}

pub enum AuthAction {
    OpenAiSiwcBrowser,
    OpenAiSiwc(SiwcLoginOptions),
    GlmApiKey(SecretString),
}

impl fmt::Debug for AuthAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenAiSiwcBrowser => f.write_str("OpenAiSiwcBrowser"),
            Self::OpenAiSiwc(options) => f.debug_tuple("OpenAiSiwc").field(options).finish(),
            Self::GlmApiKey(_) => f.write_str("GlmApiKey(<redacted>)"),
        }
    }
}

pub enum AuthEvent {
    Browser { url: SecretString },
    Progress { code: &'static str },
}

impl fmt::Debug for AuthEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Browser { .. } => f.write_str("Browser(<redacted>)"),
            Self::Progress { code } => f.debug_struct("Progress").field("code", code).finish(),
        }
    }
}

pub trait AuthObserver: Send + Sync {
    fn on_event(&self, event: AuthEvent);
}

pub struct GlmDirectSpec {
    pub endpoint: String,
    pub model: ModelEntry,
    pub system_prompt_append: Option<&'static str>,
    pub disabled_tools: &'static [&'static str],
    bearer: SecretString,
}

impl GlmDirectSpec {
    pub(crate) fn new(
        endpoint: &str,
        model: ModelEntry,
        hint: &'static str,
        disabled_tools: &'static [&'static str],
        bearer: SecretString,
    ) -> Self {
        Self {
            endpoint: endpoint.to_owned(),
            model,
            system_prompt_append: Some(hint),
            disabled_tools,
            bearer,
        }
    }

    /// Use only to build an authentication header for a child process configured for direct access.
    pub fn expose_bearer(&self) -> &str {
        self.bearer.expose_secret()
    }
}

impl fmt::Debug for GlmDirectSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GlmDirectSpec")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("bearer", &"<redacted>")
            .finish_non_exhaustive()
    }
}
