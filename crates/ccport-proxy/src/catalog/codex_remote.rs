use std::{
    collections::BTreeSet,
    num::NonZeroU32,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use reqwest::{StatusCode, header};
use serde::Deserialize;

use crate::{
    EffortId, Freshness, ModelLane, ModelSource, ModelVisibility, ProxyError,
    providers::codex::auth::{
        constants::CODEX_API_ENDPOINT, manager::CodexAuthManager, token_store::StoredAuth,
    },
};

const TTL: Duration = Duration::from_secs(300);
const MAX_STALE: Duration = Duration::from_secs(86_400);
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_MODELS: usize = 4096;
const TIMEOUT: Duration = Duration::from_secs(20);
const BACKOFF_CAP: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RemoteEffort {
    pub id: EffortId,
    pub description: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RemoteModel {
    pub slug: String,
    pub visibility: ModelVisibility,
    pub priority: i32,
    pub lane: ModelLane,
    pub default_effort: Option<EffortId>,
    pub supported_efforts: Option<Vec<RemoteEffort>>,
    pub context_window: Option<NonZeroU32>,
    pub max_context_window: Option<NonZeroU32>,
    pub auto_compact_window: Option<NonZeroU32>,
}

#[derive(Clone, Debug)]
pub(crate) struct RemoteCatalogSnapshot {
    pub models: Vec<RemoteModel>,
    pub source: ModelSource,
    pub freshness: Freshness,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RemoteRefreshOutcome {
    Fresh,
    Stale,
    AuthenticationRequired,
    RateLimited,
    Unavailable,
    InvalidResponse,
    IdentityChanged,
    Backoff,
}

#[derive(Clone)]
struct CacheEntry {
    identity: [u8; 32],
    scope: [u8; 32],
    models: Vec<RemoteModel>,
    fetched_at: Instant,
}

#[derive(Default)]
struct State {
    entry: Option<CacheEntry>,
    epoch: u64,
    failures: u32,
    retry_at: Option<Instant>,
}

/// Fetches and caches authenticated Codex models per profile.
pub(crate) struct CodexRemoteCatalog {
    auth: Arc<CodexAuthManager>,
    protocol_version: String,
    endpoint: String,
    client: reqwest::Client,
    state: Mutex<State>,
    flight: tokio::sync::Mutex<()>,
}

impl CodexRemoteCatalog {
    pub(crate) fn new(
        auth: Arc<CodexAuthManager>,
        protocol_version: String,
    ) -> Result<Self, ProxyError> {
        Self::with_endpoint(
            auth,
            protocol_version,
            codex_models_endpoint(CODEX_API_ENDPOINT),
        )
    }

    fn with_endpoint(
        auth: Arc<CodexAuthManager>,
        protocol_version: String,
        endpoint: String,
    ) -> Result<Self, ProxyError> {
        if !valid_protocol_version(&protocol_version) {
            return Err(ProxyError::InvalidConfiguration(
                "invalid_codex_protocol_version",
            ));
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(TIMEOUT)
            .build()
            .map_err(|_| ProxyError::ServerFailure)?;
        Ok(Self {
            auth,
            protocol_version,
            endpoint,
            client,
            state: Mutex::new(State::default()),
            flight: tokio::sync::Mutex::new(()),
        })
    }

    /// Returns the local snapshot without making a network request.
    pub(crate) fn snapshot(&self, expected_identity: [u8; 32]) -> Option<RemoteCatalogSnapshot> {
        let state = self.state.lock().ok()?;
        let entry = state
            .entry
            .as_ref()
            .filter(|entry| entry.identity == expected_identity)?;
        let age = entry.fetched_at.elapsed();
        if age > MAX_STALE {
            return None;
        }
        let reported_age = Duration::from_secs(age.as_secs() / TTL.as_secs() * TTL.as_secs());
        Some(RemoteCatalogSnapshot {
            models: entry.models.clone(),
            source: ModelSource::CodexRemote,
            // Round age down to five-minute intervals to keep generations stable within each freshness window.
            freshness: if age < TTL {
                Freshness::Fresh { age: reported_age }
            } else {
                Freshness::Stale { age: reported_age }
            },
        })
    }

    pub(crate) fn invalidate(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.epoch = state.epoch.wrapping_add(1);
            state.entry = None;
            state.failures = 0;
            state.retry_at = None;
        }
    }

    pub(crate) async fn refresh(
        &self,
        expected_identity: [u8; 32],
        force: bool,
    ) -> RemoteRefreshOutcome {
        let _single_flight = self.flight.lock().await;
        self.refresh_locked(expected_identity, force).await
    }

    async fn refresh_locked(
        &self,
        expected_identity: [u8; 32],
        force: bool,
    ) -> RemoteRefreshOutcome {
        let Some((scope, identity)) = self.auth.dispatch_scope().await else {
            self.invalidate();
            return RemoteRefreshOutcome::AuthenticationRequired;
        };
        if identity != expected_identity {
            self.invalidate();
            return RemoteRefreshOutcome::IdentityChanged;
        }
        let auth = match self.auth.get_auth_for(Some(expected_identity)).await {
            Ok(auth) if auth.account_id.is_some() => auth,
            Ok(_) | Err(_) => {
                self.invalidate();
                return RemoteRefreshOutcome::AuthenticationRequired;
            }
        };
        let Some((scope_now, identity_now)) = self.auth.dispatch_scope().await else {
            self.invalidate();
            return RemoteRefreshOutcome::AuthenticationRequired;
        };
        if identity_now != expected_identity {
            self.invalidate();
            return RemoteRefreshOutcome::IdentityChanged;
        }
        // After refreshing credentials for the same account, use the new scope.
        let mut scope = if scope_now == scope { scope } else { scope_now };
        let epoch = {
            let Ok(state) = self.state.lock() else {
                return RemoteRefreshOutcome::Unavailable;
            };
            if !force
                && state.entry.as_ref().is_some_and(|entry| {
                    entry.identity == expected_identity
                        && entry.scope == scope
                        && entry.fetched_at.elapsed() < TTL
                })
            {
                return RemoteRefreshOutcome::Fresh;
            }
            if !force
                && state
                    .retry_at
                    .is_some_and(|retry_at| retry_at > Instant::now())
            {
                return RemoteRefreshOutcome::Backoff;
            }
            state.epoch
        };
        let mut result = self.fetch_catalog(&auth).await;
        if matches!(result, FetchResult::Unauthorized) {
            let refreshed = match self.auth.force_refresh(&auth).await {
                Ok(refreshed)
                    if refreshed.account_id.is_some()
                        && refreshed.identity() == expected_identity =>
                {
                    refreshed
                }
                _ => {
                    self.invalidate();
                    return RemoteRefreshOutcome::AuthenticationRequired;
                }
            };
            let Some((refreshed_scope, refreshed_identity)) = self.auth.dispatch_scope().await
            else {
                self.invalidate();
                return RemoteRefreshOutcome::AuthenticationRequired;
            };
            if refreshed_identity != expected_identity {
                self.invalidate();
                return RemoteRefreshOutcome::IdentityChanged;
            }
            scope = refreshed_scope;
            result = self.fetch_catalog(&refreshed).await;
        }
        let scope_after = self.auth.dispatch_scope().await;
        let Some((scope_after, identity_after)) = scope_after else {
            self.invalidate();
            return RemoteRefreshOutcome::AuthenticationRequired;
        };
        if identity_after != expected_identity {
            self.invalidate();
            return RemoteRefreshOutcome::IdentityChanged;
        }
        let Ok(mut state) = self.state.lock() else {
            return RemoteRefreshOutcome::Unavailable;
        };
        if !epoch_matches(&state, epoch) {
            state.entry = None;
            return RemoteRefreshOutcome::IdentityChanged;
        }
        if scope_after != scope {
            state.entry = None;
            state.epoch = state.epoch.wrapping_add(1);
            return RemoteRefreshOutcome::IdentityChanged;
        }
        match result {
            FetchResult::Models(models) => {
                state.entry = Some(CacheEntry {
                    identity: expected_identity,
                    scope,
                    models,
                    fetched_at: Instant::now(),
                });
                state.failures = 0;
                state.retry_at = None;
                RemoteRefreshOutcome::Fresh
            }
            FetchResult::Unauthorized => {
                state.entry = None;
                state.epoch = state.epoch.wrapping_add(1);
                RemoteRefreshOutcome::AuthenticationRequired
            }
            FetchResult::RateLimited => failed(&mut state, RemoteRefreshOutcome::RateLimited),
            FetchResult::Transient => failed(&mut state, RemoteRefreshOutcome::Unavailable),
            FetchResult::Invalid => failed(&mut state, RemoteRefreshOutcome::InvalidResponse),
            FetchResult::Page { .. } => RemoteRefreshOutcome::InvalidResponse,
        }
    }

    pub(crate) async fn probe(
        &self,
        expected_identity: [u8; 32],
        timeout: Duration,
    ) -> crate::ProbeOutcome {
        if timeout.is_zero() {
            return crate::ProbeOutcome::Unreachable;
        }
        let Some((_, identity)) = self.auth.dispatch_scope().await else {
            return crate::ProbeOutcome::AuthenticationRequired;
        };
        if identity != expected_identity {
            return crate::ProbeOutcome::AuthenticationRequired;
        }
        let Ok(auth) = self.auth.get_auth_for(Some(expected_identity)).await else {
            return crate::ProbeOutcome::AuthenticationRequired;
        };
        if auth.account_id.is_none() {
            return crate::ProbeOutcome::AuthenticationRequired;
        }
        let client = match reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(timeout.min(Duration::from_secs(5)))
            .timeout(timeout)
            .build()
        {
            Ok(client) => client,
            Err(_) => return crate::ProbeOutcome::Unreachable,
        };
        match self.request_page(&client, &auth, None).await {
            FetchResult::Page { models, .. } => {
                if parse_models(models).is_ok() {
                    crate::ProbeOutcome::Available
                } else {
                    crate::ProbeOutcome::Unreachable
                }
            }
            FetchResult::Unauthorized => crate::ProbeOutcome::AuthenticationRequired,
            FetchResult::RateLimited => crate::ProbeOutcome::RateLimited,
            FetchResult::Invalid => crate::ProbeOutcome::Unreachable,
            _ => crate::ProbeOutcome::Unreachable,
        }
    }

    async fn fetch_catalog(&self, auth: &StoredAuth) -> FetchResult {
        let mut models = Vec::new();
        let mut cursor: Option<String> = None;
        let mut total_bytes = 0usize;
        let mut cursors = BTreeSet::new();
        let mut pages = 0usize;
        loop {
            pages += 1;
            if pages > MAX_MODELS {
                return FetchResult::Invalid;
            }
            let page = self
                .request_page(&self.client, auth, cursor.as_deref())
                .await;
            let FetchResult::Page {
                body_len,
                models: page_models,
                next,
            } = page
            else {
                return page;
            };
            total_bytes = total_bytes.saturating_add(body_len);
            if total_bytes > MAX_BYTES
                || models.len().saturating_add(page_models.len()) > MAX_MODELS
            {
                return FetchResult::Invalid;
            }
            models.extend(page_models);
            match next {
                Some(next) if !next.is_empty() => {
                    if !cursors.insert(next.clone()) {
                        return FetchResult::Invalid;
                    }
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        parse_models(models).map_or(FetchResult::Invalid, FetchResult::Models)
    }

    async fn request_page(
        &self,
        client: &reqwest::Client,
        auth: &StoredAuth,
        cursor: Option<&str>,
    ) -> FetchResult {
        let mut request = client
            .get(&self.endpoint)
            .query(&[("client_version", self.protocol_version.as_str())])
            .bearer_auth(auth.access())
            .header("originator", "codex_cli_rs")
            .header(
                header::USER_AGENT,
                concat!("cc-port/", env!("CARGO_PKG_VERSION")),
            );
        if let Some(account) = auth.account_id.as_deref() {
            request = request.header("ChatGPT-Account-Id", account);
        }
        if let Some(cursor) = cursor {
            request = request.query(&[("cursor", cursor)]);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(_) => return FetchResult::Transient,
        };
        if let Err(result) = classify_status(response.status()) {
            return result;
        }
        let mut response = response;
        let mut body = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if body.len().saturating_add(chunk.len()) > MAX_BYTES {
                        return FetchResult::Invalid;
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(_) => return FetchResult::Transient,
            }
        }
        let body_len = body.len();
        let parsed: WirePage = match serde_json::from_slice(&body) {
            Ok(page) => page,
            Err(_) => return FetchResult::Invalid,
        };
        FetchResult::Page {
            body_len,
            models: parsed.models,
            next: parsed.next_cursor,
        }
    }
}

fn classify_status(status: StatusCode) -> Result<(), FetchResult> {
    match status {
        StatusCode::UNAUTHORIZED => Err(FetchResult::Unauthorized),
        StatusCode::TOO_MANY_REQUESTS => Err(FetchResult::RateLimited),
        status if status.is_success() => Ok(()),
        status if status.is_server_error() || status.is_redirection() => {
            Err(FetchResult::Transient)
        }
        _ => Err(FetchResult::Invalid),
    }
}

fn epoch_matches(state: &State, expected: u64) -> bool {
    state.epoch == expected
}

fn failed(state: &mut State, fallback: RemoteRefreshOutcome) -> RemoteRefreshOutcome {
    state.failures = state.failures.saturating_add(1);
    let exponent = state.failures.saturating_sub(1).min(10);
    let base = Duration::from_secs(1u64 << exponent).min(BACKOFF_CAP);
    let jitter = Duration::from_millis((now_nanos() % 1000) as u64);
    state.retry_at = Some(Instant::now() + base + jitter);
    if state
        .entry
        .as_ref()
        .is_some_and(|entry| entry.fetched_at.elapsed() <= MAX_STALE)
    {
        RemoteRefreshOutcome::Stale
    } else {
        fallback
    }
}

enum FetchResult {
    Models(Vec<RemoteModel>),
    Page {
        body_len: usize,
        models: Vec<WireModel>,
        next: Option<String>,
    },
    Unauthorized,
    RateLimited,
    Transient,
    Invalid,
}

#[derive(Deserialize)]
struct WirePage {
    #[serde(default)]
    models: Vec<WireModel>,
    #[serde(default, alias = "next_page", alias = "next_page_token")]
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct WireModel {
    slug: String,
    #[serde(default)]
    priority: i32,
    #[serde(default)]
    use_responses_lite: bool,
    visibility: String,
    #[serde(default)]
    default_reasoning_level: Option<String>,
    #[serde(default)]
    supported_reasoning_levels: Option<Vec<WireEffort>>,
    #[serde(default)]
    context_window: Option<u64>,
    #[serde(default)]
    max_context_window: Option<u64>,
    #[serde(default)]
    auto_compact_token_limit: Option<u64>,
    #[serde(flatten)]
    metadata: serde_json::Map<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct WireEffort {
    effort: String,
    #[serde(default)]
    description: Option<String>,
}

fn parse_models(wire: Vec<WireModel>) -> Result<Vec<RemoteModel>, ()> {
    if wire.is_empty() || wire.len() > MAX_MODELS {
        return Err(());
    }
    let mut models = Vec::with_capacity(wire.len());
    for model in wire {
        if !valid_slug(&model.slug) {
            continue;
        }
        let visibility = match model.visibility.as_str() {
            "list" => ModelVisibility::Listed,
            "hide" | "hidden" => ModelVisibility::Hidden,
            _ => continue,
        };
        let default_effort = model
            .default_reasoning_level
            .map(EffortId::new)
            .transpose()
            .map_err(|_| ())?;
        let supported_efforts = model
            .supported_reasoning_levels
            .map(|levels| {
                levels
                    .into_iter()
                    .map(|level| {
                        Ok(RemoteEffort {
                            id: EffortId::new(level.effort).map_err(|_| ())?,
                            description: level.description.filter(|value| value.len() <= 512),
                        })
                    })
                    .collect::<Result<Vec<_>, ()>>()
            })
            .transpose()?;
        if default_effort.as_ref().is_some_and(|default| {
            !supported_efforts
                .as_ref()
                .is_none_or(|levels| levels.iter().any(|level| &level.id == default))
        }) {
            return Err(());
        }
        models.push(RemoteModel {
            slug: model.slug,
            visibility,
            priority: model.priority,
            lane: if model.use_responses_lite {
                ModelLane::CodexResponsesLite
            } else {
                ModelLane::CodexResponsesFull
            },
            default_effort,
            supported_efforts,
            context_window: bounded_u32(
                model
                    .context_window
                    .or_else(|| metadata_u64(&model.metadata, "context_window")),
            ),
            max_context_window: bounded_u32(
                model
                    .max_context_window
                    .or_else(|| metadata_u64(&model.metadata, "max_context_window")),
            ),
            auto_compact_window: bounded_u32(
                model
                    .auto_compact_token_limit
                    .or_else(|| metadata_u64(&model.metadata, "auto_compact_token_limit")),
            ),
        });
    }
    models.sort_by(|a, b| a.priority.cmp(&b.priority).then(a.slug.cmp(&b.slug)));
    models.dedup_by(|a, b| a.slug == b.slug);
    if !models
        .iter()
        .any(|model| model.visibility == ModelVisibility::Listed)
    {
        return Err(());
    }
    Ok(models)
}

fn metadata_u64(metadata: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<u64> {
    [
        "context_window",
        "max_context_window",
        "auto_compact_token_limit",
    ]
    .contains(&key)
    .then(|| metadata.get(key)?.as_u64())
    .flatten()
}
fn bounded_u32(value: Option<u64>) -> Option<NonZeroU32> {
    value
        .and_then(|n| u32::try_from(n).ok())
        .and_then(NonZeroU32::new)
}
fn valid_slug(slug: &str) -> bool {
    slug.starts_with("gpt-")
        && slug.len() <= 128
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
}
fn valid_protocol_version(version: &str) -> bool {
    let parts: Vec<_> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}
fn codex_models_endpoint(base: &str) -> String {
    format!(
        "{}/models",
        base.trim_end_matches('/').trim_end_matches("/responses")
    )
}
fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

#[cfg(test)]
impl CodexRemoteCatalog {
    pub(crate) fn test_endpoint(
        auth: Arc<CodexAuthManager>,
        protocol_version: String,
        endpoint: String,
    ) -> Result<Self, ProxyError> {
        Self::with_endpoint(auth, protocol_version, endpoint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::cache::CredentialCache;
    use crate::{
        CredentialProfileId, CredentialRevision, CredentialStore, CredentialValue, SecretString,
        StoreError, StoredCredential,
    };
    use axum::{Json, Router, extract::Query, http::HeaderMap, routing::get};
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FixtureStore(Mutex<Option<StoredCredential>>);

    impl CredentialStore for FixtureStore {
        fn load(&self, _: &CredentialProfileId) -> Result<Option<StoredCredential>, StoreError> {
            Ok(self.0.lock().unwrap().clone())
        }

        fn compare_and_swap(
            &self,
            _: &CredentialProfileId,
            expected: Option<CredentialRevision>,
            next: Option<CredentialValue>,
        ) -> Result<CredentialRevision, StoreError> {
            let mut current = self.0.lock().unwrap();
            if current.as_ref().map(|item| item.revision.clone()) != expected {
                return Err(StoreError::Conflict);
            }
            let revision = CredentialRevision(expected.map_or(1, |value| value.0 + 1));
            *current = next.map(|value| StoredCredential {
                revision: revision.clone(),
                value,
            });
            Ok(revision)
        }
    }

    fn fixture_manager(token_endpoint: Option<String>) -> Arc<CodexAuthManager> {
        let profile = CredentialProfileId::new("fixture").unwrap();
        let store = Arc::new(FixtureStore(Mutex::new(Some(StoredCredential {
            revision: CredentialRevision(1),
            value: CredentialValue::Codex {
                access: SecretString::from("fixture-access-not-a-secret"),
                refresh: SecretString::from("fixture-refresh-not-a-secret"),
                account_id: Some("fixture-account".into()),
                expires_at: SystemTime::now() + Duration::from_secs(3600),
            },
        }))));
        let manager =
            CodexAuthManager::new(Arc::new(CredentialCache::new(store, profile)), true).unwrap();
        Arc::new(match token_endpoint {
            Some(endpoint) => manager.test_endpoint(endpoint),
            None => manager,
        })
    }

    async fn fixture_listener(app: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/models", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (endpoint, task)
    }

    fn model(slug: &str, visibility: &str) -> WireModel {
        serde_json::from_value(json!({"slug":slug,"visibility":visibility,"default_reasoning_level":"ultra","supported_reasoning_levels":[{"effort":"ultra"},{"effort":"future_effort","description":"future"}],"context_window":100000,"auto_compact_token_limit":80000,"use_responses_lite":true})).unwrap()
    }

    #[test]
    fn allowlisted_catalog_retains_lanes_windows_and_custom_efforts() {
        let catalog = parse_models(vec![
            model("gpt-future", "list"),
            model("gpt-hidden", "hide"),
        ])
        .unwrap();
        assert_eq!(catalog[0].slug, "gpt-future");
        assert_eq!(catalog[0].lane, ModelLane::CodexResponsesLite);
        assert_eq!(
            catalog[0].default_effort.as_ref().unwrap().as_str(),
            "ultra"
        );
        assert_eq!(
            catalog[0].supported_efforts.as_ref().unwrap()[1]
                .id
                .as_str(),
            "future_effort"
        );
        assert_eq!(catalog[0].context_window.unwrap().get(), 100000);
        assert_eq!(catalog[1].visibility, ModelVisibility::Hidden);
    }

    #[test]
    fn malformed_and_unknown_catalogs_are_rejected_without_raw_errors() {
        let empty_efforts: WireModel = serde_json::from_value(
            json!({"slug":"gpt-empty","visibility":"list","supported_reasoning_levels":[]}),
        )
        .unwrap();
        assert!(parse_models(vec![empty_efforts]).is_ok());
        let invalid_slug = model("gpt/bad", "list");
        assert!(parse_models(vec![invalid_slug]).is_err());
        assert!(!valid_slug("gpt-bad/slug"));
        assert!(!valid_protocol_version("1.2.3-beta"));
    }

    #[tokio::test]
    async fn snapshot_freshness_expires_after_twenty_four_hours() {
        let auth = fixture_manager(None);
        let identity = auth.dispatch_scope().await.unwrap().1;
        let catalog = CodexRemoteCatalog::test_endpoint(
            auth,
            "0.173.0".into(),
            "http://127.0.0.1:1/models".into(),
        )
        .unwrap();
        let models = parse_models(vec![model("gpt-fixture", "list")]).unwrap();
        {
            let mut state = catalog.state.lock().unwrap();
            state.entry = Some(CacheEntry {
                identity,
                scope: [4; 32],
                models,
                fetched_at: Instant::now() - TTL - Duration::from_secs(2),
            });
        }
        let snapshot = catalog.snapshot(identity).unwrap();
        assert!(matches!(snapshot.freshness, Freshness::Stale { age } if age >= TTL));
        {
            let mut state = catalog.state.lock().unwrap();
            state.entry.as_mut().unwrap().fetched_at =
                Instant::now() - MAX_STALE - Duration::from_secs(1);
        }
        assert!(catalog.snapshot(identity).is_none());
        let mut state = State {
            entry: Some(CacheEntry {
                identity,
                scope: [4; 32],
                models: Vec::new(),
                fetched_at: Instant::now() - TTL - Duration::from_secs(2),
            }),
            ..State::default()
        };
        assert_eq!(
            failed(&mut state, RemoteRefreshOutcome::Unavailable),
            RemoteRefreshOutcome::Stale
        );
        state.entry.as_mut().unwrap().fetched_at =
            Instant::now() - MAX_STALE - Duration::from_secs(1);
        assert_eq!(
            failed(&mut state, RemoteRefreshOutcome::Unavailable),
            RemoteRefreshOutcome::Unavailable
        );
    }

    #[tokio::test]
    async fn local_mock_verifies_headers_protocol_pin_ttl_and_single_flight() {
        let calls = Arc::new(AtomicUsize::new(0));
        let server_calls = calls.clone();
        let app = Router::new().route(
            "/models",
            get(
                move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
                    let calls = server_calls.clone();
                    async move {
                        assert_eq!(
                            query.get("client_version").map(String::as_str),
                            Some("0.173.0")
                        );
                        assert!(!query.contains_key("cursor"));
                        assert_eq!(
                            headers.get("authorization").unwrap(),
                            "Bearer fixture-access-not-a-secret"
                        );
                        assert_eq!(
                            headers.get("chatgpt-account-id").unwrap(),
                            "fixture-account"
                        );
                        assert_eq!(headers.get("originator").unwrap(), "codex_cli_rs");
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        Json(json!({"models":[{"slug":"gpt-fixture","visibility":"list"}]}))
                    }
                },
            ),
        );
        let (endpoint, server) = fixture_listener(app).await;
        let auth = fixture_manager(None);
        let catalog =
            CodexRemoteCatalog::test_endpoint(auth.clone(), "0.173.0".into(), endpoint).unwrap();
        let identity = auth.dispatch_scope().await.unwrap().1;
        let (one, two) = tokio::join!(
            catalog.refresh(identity, false),
            catalog.refresh(identity, false)
        );
        assert_eq!(one, RemoteRefreshOutcome::Fresh);
        assert_eq!(two, RemoteRefreshOutcome::Fresh);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let snapshot = catalog.snapshot(identity).unwrap();
        assert_eq!(snapshot.models[0].slug, "gpt-fixture");
        assert!(matches!(snapshot.freshness, Freshness::Fresh { .. }));
        assert_eq!(
            catalog.refresh(identity, false).await,
            RemoteRefreshOutcome::Fresh
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn unauthorized_mock_invalidates_cache_and_returns_safe_auth_outcome() {
        let app = Router::new().route("/models", get(|| async { StatusCode::UNAUTHORIZED }));
        let (endpoint, server) = fixture_listener(app).await;
        let auth = fixture_manager(None);
        let catalog =
            CodexRemoteCatalog::test_endpoint(auth.clone(), "0.173.0".into(), endpoint).unwrap();
        let identity = auth.dispatch_scope().await.unwrap().1;
        catalog.state.lock().unwrap().entry = Some(CacheEntry {
            identity,
            scope: [9; 32],
            models: parse_models(vec![model("gpt-prior", "list")]).unwrap(),
            fetched_at: Instant::now(),
        });
        assert_eq!(
            catalog.refresh(identity, false).await,
            RemoteRefreshOutcome::AuthenticationRequired
        );
        assert!(catalog.snapshot(identity).is_none());
        server.abort();
    }

    #[test]
    fn status_classification_exposes_only_safe_outcomes() {
        assert!(matches!(
            classify_status(StatusCode::UNAUTHORIZED),
            Err(FetchResult::Unauthorized)
        ));
        assert!(matches!(
            classify_status(StatusCode::TOO_MANY_REQUESTS),
            Err(FetchResult::RateLimited)
        ));
        assert!(matches!(
            classify_status(StatusCode::SERVICE_UNAVAILABLE),
            Err(FetchResult::Transient)
        ));
        assert!(matches!(
            classify_status(StatusCode::BAD_REQUEST),
            Err(FetchResult::Invalid)
        ));
        assert!(classify_status(StatusCode::OK).is_ok());
    }

    #[test]
    fn epoch_compare_and_swap_rejects_late_refresh_after_invalidation() {
        let mut state = State::default();
        let request_epoch = state.epoch;
        state.epoch = state.epoch.wrapping_add(1);
        assert!(!epoch_matches(&state, request_epoch));
        assert!(epoch_matches(&state, state.epoch));
    }

    #[test]
    fn endpoint_and_protocol_pin_are_deterministic() {
        assert_eq!(
            codex_models_endpoint(CODEX_API_ENDPOINT),
            "https://chatgpt.com/backend-api/codex/models"
        );
        assert!(valid_protocol_version("0.173.0"));
    }
}
