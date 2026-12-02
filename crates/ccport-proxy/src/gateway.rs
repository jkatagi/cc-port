use std::{
    collections::BTreeMap,
    fmt,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Json,
    body::{Body, Bytes, to_bytes},
    response::{IntoResponse, Response},
};
use http::{HeaderMap, StatusCode};
use serde::{
    Deserialize,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::auth::cache::CredentialCache;
use crate::budget::{OpenAiBudget, retain_budget};
use crate::compat::errors::{ProviderFailure, classify_anthropic_error, classify_http_status};
use crate::compat::history::{HistoryLedger, HistoryScope};
use crate::compat::request_checks::{RequestChecks, estimate_json};
use crate::compat::resilience::{
    CircuitBreaker, FailureDisposition, Trial, disposition, watch_response,
};
use crate::diagnostics::{Diagnostics, FailureEvent, FailureStage};
use crate::providers::{
    anthropic::ClaudeRelay,
    glm::GlmAdapter,
    openai::{SiwcManager, responses::SiwcResponses},
};
use crate::request_identity::ConversationIdentity;
use crate::server::Dispatch;
use crate::{
    CredentialValue, OpenAiRegistrationBinding, ProviderId, ProxyError, ProxyRuntime,
    ResolveOptions, RoutingMode, SecretString, StoreError,
};

pub(crate) enum GlmCredential {
    Ephemeral(Option<SecretString>),
    Store(Arc<CredentialCache>),
}

impl GlmCredential {
    pub(crate) async fn load(&self) -> Result<Option<SecretString>, StoreError> {
        let key = match self {
            Self::Ephemeral(key) => key.clone(),
            Self::Store(store) => match store.load().await?.map(|stored| stored.value) {
                Some(CredentialValue::Glm(key)) => Some(key),
                Some(_) => return Err(StoreError::InvalidFormat),
                None => None,
            },
        };
        use secrecy::ExposeSecret;
        Ok(key.filter(|value| !value.expose_secret().is_empty()))
    }
}

pub(crate) enum Backend {
    OpenAi {
        client: SiwcResponses,
        auth: Arc<SiwcManager>,
        enrollment: Option<OpenAiRegistrationBinding>,
        budget: Arc<OpenAiBudget>,
    },
    Claude(ClaudeRelay),
    Glm(GlmAdapter, GlmCredential),
}

pub(crate) struct Gateway {
    runtime: ProxyRuntime,
    options: ResolveOptions,
    backends: BTreeMap<ProviderId, Backend>,
    breakers: BTreeMap<ProviderId, Arc<CircuitBreaker>>,
    diagnostics: Arc<Diagnostics>,
    history: Option<Arc<HistoryLedger>>,
    scope_key: [u8; 32],
}

impl Gateway {
    pub(crate) fn new(
        runtime: ProxyRuntime,
        options: ResolveOptions,
        backends: BTreeMap<ProviderId, Backend>,
        breakers: BTreeMap<ProviderId, Arc<CircuitBreaker>>,
        diagnostics: Arc<Diagnostics>,
    ) -> Result<Self, ProxyError> {
        let history = if options.routing.mode == RoutingMode::Mixed {
            Some(Arc::new(HistoryLedger::new()?))
        } else {
            None
        };
        let mut scope_key = [0u8; 32];
        if history.is_some() {
            getrandom::fill(&mut scope_key).map_err(|_| ProxyError::EntropyUnavailable)?;
        }
        Ok(Self {
            runtime,
            options,
            backends,
            breakers,
            diagnostics,
            history,
            scope_key,
        })
    }

    fn identity(&self, provider: ProviderId, provider_credential: &[u8]) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(self.scope_key);
        hash.update(provider.as_str());
        hash.update([0]);
        hash.update(provider_credential);
        hash.finalize().into()
    }

    fn record(&self, event: FailureEvent) {
        // Write diagnostics out of band, without request bodies or headers.
        drop(self.diagnostics.record(event));
    }
}

#[async_trait::async_trait]
impl Dispatch for Gateway {
    async fn handle(
        &self,
        path: &str,
        query: Option<&str>,
        headers: HeaderMap,
        bytes: Bytes,
        cancel: CancellationToken,
    ) -> Response {
        let will_list = path == "/v1/models";
        let snapshot = match self.runtime.catalog(&self.options).await {
            Ok(snapshot) => snapshot,
            Err(_) => return failure_response(ProviderFailure::UpstreamUnavailable),
        };
        if will_list {
            return crate::catalog::wire::list(&snapshot, query);
        }
        let Ok(StrictValue(mut body)) = serde_json::from_slice::<StrictValue>(&bytes) else {
            return crate::anthropic::json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "The request body is invalid JSON or contains duplicate keys.",
            );
        };
        let Some(requested) = body
            .get("model")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
        else {
            return crate::anthropic::json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "The model field is required.",
            );
        };
        if requested.starts_with('@') {
            return crate::anthropic::json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "Resolve the role to a public model ID on the client.",
            );
        }
        let Ok(entry) = snapshot.resolve(&requested) else {
            return failure_response(ProviderFailure::UnknownModel);
        };
        let Some(backend) = self.backends.get(&entry.provider) else {
            return failure_response(ProviderFailure::UnknownModel);
        };
        if entry.provider == ProviderId::Claude && requested != entry.upstream_id {
            return crate::anthropic::json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "Use the actual Claude model ID, not an alias.",
            );
        }
        let checks = RequestChecks::new(entry, &self.options.routing);
        let started = Instant::now();
        let request_len = bytes.len() as u64;
        let event = FailureEvent {
            request_id: Some(uuid::Uuid::new_v4().simple().to_string()),
            provider: entry.provider,
            model: Some(entry.public_id.clone()),
            stage: if body.get("stream").and_then(Value::as_bool) == Some(true) {
                FailureStage::PreSse
            } else {
                FailureStage::Http
            },
            http_status: None,
            failure_code: "provider_failure",
            duration: Duration::ZERO,
            request_bytes: Some(request_len),
            response_bytes: None,
        };
        if entry.provider == ProviderId::OpenAi
            && crate::providers::openai::responses::contains_unsupported_media(&body)
        {
            return self.preflight_failed(event, ProviderFailure::UnsupportedCapability);
        }
        if (self.history.is_some() || entry.provider != ProviderId::Claude)
            && has_unsupported_server_state(&body, entry.provider)
        {
            return self.preflight_failed(event, ProviderFailure::UnsupportedCapability);
        }
        let is_count = path == "/v1/messages/count_tokens";
        let glm_key = if let Backend::Glm(_, credentials) = backend
            && (!is_count || self.history.is_some())
        {
            match credentials.load().await {
                Ok(key) => key,
                Err(_) if is_count => None,
                Err(_) => return failure_response(ProviderFailure::Authentication),
            }
        } else {
            None
        };
        let scope = if self.history.is_some() {
            let credential = self.target_identity(backend, &headers, glm_key.as_ref());
            let session = ConversationIdentity::from_headers(&headers).map(|id| match id {
                ConversationIdentity::Main(session) => format!("main:{session}"),
                ConversationIdentity::Agent(session, agent) => {
                    format!("agent:{}:{session}:{agent}", session.len())
                }
            });
            credential.zip(session).map(|(credential, session)| {
                let model_scope = format!(
                    "{}:{:?}:{:?}",
                    entry.upstream_id, entry.lane, entry.service_tier
                );
                HistoryScope::new(entry.provider, credential, &session, &model_scope)
            })
        } else {
            None
        };
        let mut adapted = false;
        if let Some(history) = &self.history {
            let translates_claude_envelope = entry.provider != ProviderId::Claude;
            adapted = match history.transform(scope.as_ref(), &mut body) {
                Ok(adapted) => adapted,
                Err(_) => {
                    return self.preflight_failed(event, ProviderFailure::InvalidRequest);
                }
            };
            if translates_claude_envelope && let Some(body) = body.as_object_mut() {
                // Do not forward Anthropic-specific settings or identifying metadata to other providers.
                for field in ["context_management", "metadata"] {
                    adapted |= body.remove(field).is_some();
                }
            }
        }
        if entry.provider == ProviderId::Claude
            && checks.needs_context()
            && let Err(failure) = checks.context(
                estimate_json(&body),
                body.get("max_tokens").and_then(Value::as_u64),
            )
        {
            return self.preflight_failed(event, failure);
        }
        let trial = if !is_count || entry.provider == ProviderId::Claude {
            match self.breakers[&entry.provider].begin() {
                Ok(trial) => Some(trial),
                Err(open) => {
                    let mut response = self.preflight_failed(event, ProviderFailure::Overloaded);
                    if let Ok(value) =
                        http::HeaderValue::from_str(&open.retry_after.as_secs().max(1).to_string())
                    {
                        response
                            .headers_mut()
                            .insert(http::header::RETRY_AFTER, value);
                    }
                    return response;
                }
            }
        } else {
            None
        };
        let response = match backend {
            Backend::OpenAi {
                client,
                auth,
                enrollment,
                budget,
            } => {
                if is_count {
                    client.handle(path, body, entry, None, checks).await
                } else {
                    let Some(expected) = enrollment
                        .as_ref()
                        .filter(|binding| snapshot.openai_binding() == Some(*binding))
                    else {
                        return self.preflight_failed(event, ProviderFailure::Authentication);
                    };
                    let Ok(lease) = budget.acquire(&cancel).await else {
                        return self.preflight_failed(event, ProviderFailure::Overloaded);
                    };
                    let credential = match auth.access(expected).await {
                        Ok(credential) => credential,
                        Err(ProxyError::InvalidConfiguration("siwc_scope_not_granted")) => {
                            return self.preflight_failed(
                                event,
                                ProviderFailure::Siwc(
                                    crate::compat::errors::SiwcFailure::ScopeNotAuthorized,
                                ),
                            );
                        }
                        Err(
                            ProxyError::MissingCredential
                            | ProxyError::InvalidConfiguration("siwc_registration_changed"),
                        ) => {
                            return self.preflight_failed(event, ProviderFailure::Authentication);
                        }
                        Err(_) => {
                            return self
                                .preflight_failed(event, ProviderFailure::UpstreamUnavailable);
                        }
                    };
                    retain_budget(
                        client
                            .handle(path, body, entry, Some(&credential.access), checks)
                            .await,
                        lease,
                        cancel.clone(),
                    )
                }
            }
            Backend::Claude(claude) => {
                let body_bytes = if adapted {
                    match serde_json::to_vec(&body) {
                        Ok(body) => Bytes::from(body),
                        Err(_) => {
                            return self.preflight_failed(event, ProviderFailure::InvalidRequest);
                        }
                    }
                } else {
                    bytes
                };
                retain_budget(
                    claude
                        .handle(path, query, &headers, body_bytes, &body)
                        .await,
                    None,
                    cancel.clone(),
                )
            }
            Backend::Glm(glm, _) => retain_budget(
                glm.handle_checked(path, entry, body, glm_key.as_ref(), checks)
                    .await,
                None,
                cancel.clone(),
            ),
        };
        let mut response = self.observe_response(response, trial, event, started).await;
        if adapted {
            response.headers_mut().insert(
                "x-ccport-history-adapted",
                http::HeaderValue::from_static("1"),
            );
        }
        if let (Some(history), Some(scope)) = (&self.history, scope)
            && path == "/v1/messages"
            && response.status().is_success()
        {
            history.wrap_response(scope, response)
        } else {
            response
        }
    }
}

impl Gateway {
    fn target_identity(
        &self,
        backend: &Backend,
        headers: &HeaderMap,
        glm_key: Option<&SecretString>,
    ) -> Option<[u8; 32]> {
        use secrecy::ExposeSecret;
        match backend {
            Backend::OpenAi { .. } => None,
            Backend::Glm(_, _) => {
                Some(self.identity(ProviderId::Glm, glm_key?.expose_secret().as_bytes()))
            }
            Backend::Claude(_) => {
                let mut values = ["authorization", "x-api-key"]
                    .into_iter()
                    .flat_map(|name| headers.get_all(name).iter().map(move |value| (name, value)));
                let (name, first) = values.next()?;
                if values.next().is_some() {
                    return None;
                }
                let bytes = self.identity(ProviderId::Claude, first.as_bytes());
                let mut discriminator = Sha256::new();
                discriminator.update(name.as_bytes());
                discriminator.update(bytes);
                Some(discriminator.finalize().into())
            }
        }
    }

    fn preflight_failed(&self, mut event: FailureEvent, failure: ProviderFailure) -> Response {
        let mapping = failure.http_mapping();
        event.failure_code = mapping.code;
        event.stage = FailureStage::Preflight;
        event.http_status = Some(mapping.status);
        self.record(event);
        failure_response(failure)
    }

    async fn observe_response(
        &self,
        response: Response,
        trial: Option<Trial>,
        mut event: FailureEvent,
        started: Instant,
    ) -> Response {
        let status = response.status();
        let provider = event.provider;
        event.http_status = Some(status.as_u16());
        event.duration = started.elapsed();
        let preserve = provider != ProviderId::Glm;
        let is_sse = response
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.split(';').next() == Some("text/event-stream"));
        let local = response.extensions().get::<LocalFailure>();
        if is_sse && status.is_success() {
            if let Some(trial) = trial {
                let (parts, body) = response.into_parts();
                event.stage = FailureStage::PostSse;
                let stream = watch_response(
                    body.into_data_stream(),
                    status.as_u16(),
                    preserve,
                    trial,
                    Some(((*self.diagnostics).clone(), event)),
                );
                return Response::from_parts(parts, Body::from_stream(stream));
            }
            return response;
        }
        if status.is_success() {
            if let Some(trial) = trial {
                trial.finish(FailureDisposition::Success);
            }
            return response;
        }
        let mut failure = local.map_or_else(
            || classify_http_status(status.as_u16()),
            |local| local.0.clone(),
        );
        let locally_generated = local.is_some();
        if locally_generated {
            event.stage = FailureStage::Preflight;
        }
        let rebuilt = if !preserve && !locally_generated {
            let (parts, body) = response.into_parts();
            if let Ok(bytes) = to_bytes(body, 64 * 1024).await {
                event.response_bytes = Some(bytes.len() as u64);
                if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                    let a = |field: &str| {
                        value
                            .get("error")
                            .and_then(|object| object.get(field))
                            .and_then(Value::as_str)
                    };
                    let from_body = classify_anthropic_error(a("type"), a("code"), a("message"));
                    if from_body != ProviderFailure::UpstreamUnavailable
                        || status == StatusCode::SERVICE_UNAVAILABLE
                    {
                        failure = from_body;
                    }
                }
            }
            let mut normalized = failure_response(failure.clone());
            for name in ["retry-after", "x-should-retry"] {
                if let Some(value) = parts.headers.get(name) {
                    normalized
                        .headers_mut()
                        .insert(http::HeaderName::from_static(name), value.clone());
                }
            }
            normalized
        } else {
            response
        };
        if let Some(trial) = trial {
            trial.finish(if locally_generated && provider != ProviderId::OpenAi {
                FailureDisposition::Terminal
            } else {
                disposition(&failure)
            });
        }
        event.failure_code = failure.http_mapping().code;
        self.record(event);
        rebuilt
    }
}

#[derive(Clone)]
pub(crate) struct LocalFailure(pub(crate) ProviderFailure);

pub(crate) fn failure_response(failure: ProviderFailure) -> Response {
    let mapping = failure.http_mapping();
    let status = StatusCode::from_u16(mapping.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut response = (status, Json(failure.anthropic_error())).into_response();
    if failure == ProviderFailure::ContextOverflow {
        let advice = crate::compat::compaction::ContextOverflow::RECOVERY_SENTINEL;
        response.headers_mut().insert(
            "x-ccport-context-recovery",
            http::HeaderValue::from_static(advice),
        );
        {
            let payload = serde_json::json!({"type":"error", "error":{
                "type":"invalid_request_error", "code":"context_overflow",
                "message":"prompt is too long. Run /compact with the current model, then retry."
            }});
            let (parts, _) = response.into_parts();
            let (_, body) = Json(payload).into_response().into_parts();
            response = Response::from_parts(parts, body);
        }
    }
    response.extensions_mut().insert(LocalFailure(failure));
    response
}

/// Check which server-side state can cross a routing boundary.
pub(crate) fn has_unsupported_server_state(body: &Value, provider: ProviderId) -> bool {
    let has_value = |field: &str| {
        body.get(field)
            .is_some_and(|value| provider == ProviderId::Glm || !value.is_null())
    };
    [
        "encrypted_content",
        "previous_response_id",
        "container",
        "thread",
        "provider_state",
        "provider_options",
    ]
    .into_iter()
    .any(has_value)
        || (provider != ProviderId::Claude
            && ["mcp_servers", "mcp_toolsets"].into_iter().any(has_value))
        || crate::compat::request_checks::has_unverified_file(body)
}

// Reject duplicate keys at every level because the original bytes may go to another JSON parser.
struct StrictValue(Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(StrictVisitor).map(Self)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("JSON without duplicate keys")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }
    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(Value::from(value))
    }
    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(Value::from(value))
    }
    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(Value::from(value))
    }
    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(Value::from(value))
    }
    fn visit_string<E>(self, value: String) -> Result<Value, E> {
        Ok(Value::String(value))
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut list = Vec::new();
        while let Some(StrictValue(value)) = seq.next_element()? {
            list.push(value);
        }
        Ok(Value::Array(list))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut object = Map::new();
        while let Some((key, StrictValue(value))) = map.next_entry()? {
            if object.insert(key, value).is_some() {
                return Err(de::Error::custom("JSON contains duplicate keys"));
            }
        }
        Ok(Value::Object(object))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_duplicate_keys_including_escaped_spellings_and_nested_fields() {
        for body in [
            r#"{"model":0,"model":1}"#,
            r#"{"messages":[{"role":"assistant","role":"user"}]}"#,
        ] {
            assert!(serde_json::from_str::<StrictValue>(body).is_err());
        }
        assert!(
            serde_json::from_str::<StrictValue>(
                r#"{"model":"claude-fixture","list":[null,1.25,true]}"#
            )
            .is_ok()
        );
    }
}
