use std::sync::Arc;
use std::time::{Duration, SystemTime};

use secrecy::ExposeSecret;

use crate::auth::cache::CredentialCache;
use crate::{CredentialValue, SecretString, StoreError};

use super::{
    constants::{CLIENT_ID, ISSUER, REFRESH_MARGIN_MS},
    jwt::{TokenResponse, extract_account_id, validate_token_response},
    token_store::StoredAuth,
};

pub(crate) struct CodexAuthManager {
    cache: Arc<CredentialCache>,
    read_only: bool,
    refresh_client: reqwest::Client,
    endpoint: String,
}

impl CodexAuthManager {
    pub(crate) fn new(
        cache: Arc<CredentialCache>,
        read_only: bool,
    ) -> Result<Self, crate::ProxyError> {
        let refresh_client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| crate::ProxyError::ServerFailure)?;
        Ok(Self {
            cache,
            read_only,
            refresh_client,
            endpoint: format!("{ISSUER}/oauth/token"),
        })
    }

    #[cfg(test)]
    pub(crate) fn test_endpoint(mut self, endpoint: String) -> Self {
        self.endpoint = endpoint;
        self
    }

    pub(crate) async fn dispatch_scope(&self) -> Option<([u8; 32], [u8; 32])> {
        use sha2::{Digest, Sha256};
        let stored = self.cache.load().await.ok()??;
        let auth = StoredAuth::from_value(&stored.value).ok()?;
        let mut scope = Sha256::new();
        scope.update(stored.revision.0.to_le_bytes());
        scope.update(auth.access().as_bytes());
        Some((scope.finalize().into(), auth.identity()))
    }

    pub(crate) async fn get_auth_for(
        &self,
        expected_identity: Option<[u8; 32]>,
    ) -> anyhow::Result<StoredAuth> {
        let auth = self.get_auth().await?;
        if expected_identity.is_some_and(|expected| expected != auth.identity()) {
            anyhow::bail!("Codex credentials changed. Retry the request");
        }
        Ok(auth)
    }

    pub(crate) async fn get_auth(&self) -> anyhow::Result<StoredAuth> {
        let stored = self
            .cache
            .load()
            .await?
            .ok_or(crate::ProxyError::MissingCredential)?;
        let auth = StoredAuth::from_value(&stored.value)?;
        if auth.fresh(self.read_only) {
            return Ok(auth);
        }
        self.refresh(None).await
    }

    pub(crate) async fn force_refresh(&self, rejected: &StoredAuth) -> anyhow::Result<StoredAuth> {
        self.refresh(Some(rejected)).await
    }

    async fn refresh(&self, rejected: Option<&StoredAuth>) -> anyhow::Result<StoredAuth> {
        let _guard = self.cache.lock_refresh().await;
        let process_lock = if self.read_only {
            None
        } else {
            Some(self.cache.lock_process().await?)
        };
        // Another request or an external CLI may have refreshed credentials while we waited.
        let current = self
            .cache
            .reload()
            .await?
            .ok_or(crate::ProxyError::MissingCredential)?;
        let auth = StoredAuth::from_value(&current.value)?;
        if let Some(rejected) = rejected {
            if auth.identity() != rejected.identity() {
                self.cache.invalidate().await;
                anyhow::bail!("Codex account changed. Retry the request");
            }
            if auth.access() != rejected.access() && auth.fresh(self.read_only) {
                return Ok(auth);
            }
        } else if auth.fresh(self.read_only) {
            return Ok(auth);
        }
        if self.read_only {
            anyhow::bail!("Reauthenticate with the Codex CLI");
        }
        let CredentialValue::Codex {
            refresh,
            account_id,
            ..
        } = &current.value
        else {
            return Err(StoreError::InvalidFormat.into());
        };
        if refresh.expose_secret().is_empty() {
            anyhow::bail!("Codex authentication must be renewed");
        }
        let form = [
            ("client_id", CLIENT_ID),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh.expose_secret()),
        ];
        let mut response = self
            .refresh_client
            .post(&self.endpoint)
            .form(&form)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Could not connect to the Codex token endpoint"))?;
        let status = response.status().as_u16();
        if matches!(status, 400 | 401 | 403) {
            // Preserve successful updates from other processes and never expose secrets in conflicts or I/O errors.
            let latest = self.cache.reload().await?;
            if let Some(latest) = latest {
                if latest.revision != current.revision {
                    let latest_auth = StoredAuth::from_value(&latest.value)?;
                    if latest_auth.account_id == *account_id && latest_auth.fresh(false) {
                        return Ok(latest_auth);
                    }
                } else if status != 400 {
                    let _ = self
                        .cache
                        .compare_and_swap(Some(current.revision.clone()), None, process_lock)
                        .await;
                }
            }
            self.cache.invalidate().await;
            anyhow::bail!("Codex authentication must be renewed");
        }
        if !response.status().is_success() {
            anyhow::bail!("Could not refresh Codex credentials");
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("Could not read the Codex token response"))?
        {
            if body.len().saturating_add(chunk.len()) > 256 * 1024 {
                anyhow::bail!("Codex token response is too large");
            }
            body.extend_from_slice(&chunk);
        }
        let tokens: TokenResponse = serde_json::from_slice(&body)
            .map_err(|_| anyhow::anyhow!("Invalid Codex token response"))?;
        validate_token_response(&tokens)?;
        let refreshed_account = extract_account_id(&tokens);
        if account_id.is_some() && refreshed_account.is_some() && *account_id != refreshed_account {
            self.cache.invalidate().await;
            anyhow::bail!("Codex account changed during token refresh");
        }
        let value = CredentialValue::Codex {
            access: SecretString::from(tokens.access_token),
            refresh: SecretString::from(tokens.refresh_token),
            account_id: refreshed_account.or_else(|| account_id.clone()),
            expires_at: SystemTime::now()
                + Duration::from_secs(tokens.expires_in.unwrap_or(3600).min(86_400 * 30)),
        };
        let next = StoredAuth::from_value(&value)?;
        self.cache
            .compare_and_swap(Some(current.revision), Some(value), process_lock)
            .await?;
        Ok(next)
    }
}

impl StoredAuth {
    fn fresh(&self, read_only: bool) -> bool {
        let margin = if read_only {
            Duration::ZERO
        } else {
            Duration::from_millis(REFRESH_MARGIN_MS)
        };
        self.expires_at > SystemTime::now() + margin
    }
}
