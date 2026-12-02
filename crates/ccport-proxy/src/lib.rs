//! `ccport` proxy library, providing Codex and local-only server support.

mod anthropic;
mod auth;
mod budget;
mod catalog;
mod codex_dispatch;
mod compat;
mod config;
mod diagnostics;
mod error;
mod gateway;
mod ids;
mod logging;
mod monitor;
#[allow(dead_code)] // Keep the ported generic conversions for adapters beyond Codex native/chat.
mod openai_compat;
mod provider;
mod providers;
mod registry;
mod request_identity;
#[allow(dead_code)] // Keep the upstream retry API for tests.
mod retry;
mod routing;
mod runtime;
mod server;
mod traffic;

pub use auth::{
    AuthAction, AuthEvent, AuthObserver, CredentialBinding, CredentialMode, CredentialRevision,
    CredentialSource, CredentialState, CredentialStatus, CredentialStore, CredentialValue,
    GlmDirectSpec, OwnedBackend, StoreError, StoredCredential,
};
pub use catalog::{
    CapabilitySupport, CatalogSnapshot, EffortCapabilities, EffortLevel, Freshness,
    MediaCapabilities, ModelAvailability, ModelCapabilities, ModelEntry, ModelLane, ModelResolver,
    ModelSource, ModelVisibility, ResolveError, ServiceTier,
};
pub use config::{
    API_VERSION, CodexFeatures, CodexRuntimeOptions, CodexTransport, DEFAULT_LISTEN_ADDR,
    DiagnosticsPolicy, INGRESS_HEADER, IngressKey, ListenSpec, PRODUCT, ProxyConfig, RuntimeConfig,
    ShutdownSignal, StatePaths,
};
pub use diagnostics::{
    DiagnosticEntry, DiagnosticReport, DiagnosticSeverity, HealthInfo, HealthState, InstanceId,
    ProbeOutcome, ProbeReport, ProbeRequest, ProxyCapability,
};
pub use error::{ProxyError, ProxyErrorKind};
pub use ids::{CredentialProfileId, EffortId, ProfileName, ProviderId, PublicModelId};
pub use routing::{
    ImagePruning, ProfileRoutingPolicy, ReasoningPortability, ResolveOptions, RoutingMode,
};
pub use runtime::{ExitStatus, ProxyHandle, ProxyRuntime};
pub use secrecy::SecretString;

#[cfg(test)]
mod upstream_tests {
    #[test]
    fn upstream_sse_encoder_round_trips() {
        let frame = crate::anthropic::encode_sse_event(Some("ping"), "{\"type\":\"ping\"}");
        let events = crate::anthropic::parse_sse_events(&frame);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("ping"));
        assert_eq!(events[0].data, r#"{"type":"ping"}"#);
    }

    #[test]
    fn upstream_retry_bound_remains_intact() {
        let outcome = crate::retry::compute_backoff_delay(0, Some("31"));
        assert!(outcome.exceeds_budget);
        assert_eq!(outcome.wait_ms, crate::retry::RETRY_MAX_DELAY_MS);
        assert!(crate::retry::should_retry_status(429));
        assert!(!crate::retry::should_retry_status(400));
    }
}
