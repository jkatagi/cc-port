use std::time::SystemTime;

use secrecy::ExposeSecret;

use crate::{CredentialValue, SecretString, StoreError};

#[derive(Clone)]
pub(crate) struct StoredAuth {
    access: SecretString,
    pub(crate) account_id: Option<String>,
    pub(crate) expires_at: SystemTime,
}

impl StoredAuth {
    pub(crate) fn from_value(value: &CredentialValue) -> Result<Self, StoreError> {
        let CredentialValue::Codex {
            access,
            account_id,
            expires_at,
            ..
        } = value
        else {
            return Err(StoreError::InvalidFormat);
        };
        if access.expose_secret().is_empty()
            || !access
                .expose_secret()
                .bytes()
                .all(|byte| byte.is_ascii_graphic())
            || account_id
                .as_ref()
                .is_some_and(|id| id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_graphic()))
        {
            return Err(StoreError::InvalidFormat);
        }
        Ok(Self {
            access: access.clone(),
            account_id: account_id.clone(),
            expires_at: *expires_at,
        })
    }

    pub(crate) fn identity(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        if let Some(account) = &self.account_id {
            hash.update(b"account\0");
            hash.update(account.as_bytes());
        } else {
            hash.update(b"unidentified-access\0");
            hash.update(self.access().as_bytes());
        }
        hash.finalize().into()
    }

    pub(crate) fn access(&self) -> &str {
        self.access.expose_secret()
    }
}
