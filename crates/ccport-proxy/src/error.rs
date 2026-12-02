use thiserror::Error;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ProxyErrorKind {
    InvalidConfiguration,
    MissingCredential,
    ReadOnly,
    ClientManaged,
    EntropyUnavailable,
    ListenerFailure,
    ServerFailure,
    CredentialStoreFailure,
    AuthenticationFailed,
    AuthenticationCancelled,
    NotImplemented,
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ProxyError {
    #[error("Invalid configuration: {0}")]
    InvalidConfiguration(&'static str),
    #[error("No credentials are available")]
    MissingCredential,
    #[error("This credential source is read-only")]
    ReadOnly,
    #[error("Authentication is managed by the client")]
    ClientManaged,
    #[error("Could not obtain OS randomness")]
    EntropyUnavailable,
    #[error("Could not create the loopback listener")]
    ListenerFailure,
    #[error("The proxy server encountered an error")]
    ServerFailure,
    #[error("Could not access the credential store: {0}")]
    CredentialStoreFailure(#[from] crate::StoreError),
    #[error("Authentication failed")]
    AuthenticationFailed,
    #[error("Authentication was cancelled")]
    AuthenticationCancelled,
    #[error("{0} is not implemented yet")]
    NotImplemented(&'static str),
}

impl ProxyError {
    pub const fn not_implemented(operation: &'static str) -> Self {
        Self::NotImplemented(operation)
    }

    pub const fn kind(&self) -> ProxyErrorKind {
        match self {
            Self::InvalidConfiguration(_) => ProxyErrorKind::InvalidConfiguration,
            Self::MissingCredential => ProxyErrorKind::MissingCredential,
            Self::ReadOnly => ProxyErrorKind::ReadOnly,
            Self::ClientManaged => ProxyErrorKind::ClientManaged,
            Self::EntropyUnavailable => ProxyErrorKind::EntropyUnavailable,
            Self::ListenerFailure => ProxyErrorKind::ListenerFailure,
            Self::ServerFailure => ProxyErrorKind::ServerFailure,
            Self::CredentialStoreFailure(_) => ProxyErrorKind::CredentialStoreFailure,
            Self::AuthenticationFailed => ProxyErrorKind::AuthenticationFailed,
            Self::AuthenticationCancelled => ProxyErrorKind::AuthenticationCancelled,
            Self::NotImplemented(_) => ProxyErrorKind::NotImplemented,
        }
    }

    pub const fn code(&self) -> &'static str {
        if let Self::InvalidConfiguration(code) = self
            && matches!(code.as_bytes(), [b's', b'i', b'w', b'c', b'_', ..])
        {
            return code;
        }
        match self.kind() {
            ProxyErrorKind::InvalidConfiguration => "invalid_configuration",
            ProxyErrorKind::MissingCredential => "missing_credential",
            ProxyErrorKind::ReadOnly => "read_only_credential",
            ProxyErrorKind::ClientManaged => "client_managed_credential",
            ProxyErrorKind::EntropyUnavailable => "entropy_unavailable",
            ProxyErrorKind::ListenerFailure => "listener_failure",
            ProxyErrorKind::ServerFailure => "server_failure",
            ProxyErrorKind::CredentialStoreFailure => "credential_store_failure",
            ProxyErrorKind::AuthenticationFailed => "authentication_failed",
            ProxyErrorKind::AuthenticationCancelled => "authentication_cancelled",
            ProxyErrorKind::NotImplemented => "not_implemented",
        }
    }
}
