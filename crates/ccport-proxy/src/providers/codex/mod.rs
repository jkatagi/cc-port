pub mod auth;
pub mod chat_completions;
pub mod client;
pub mod compaction;
pub mod continuation;
pub mod count_tokens;
pub(crate) mod events;
pub mod native;
pub mod request_summary;
pub mod search;
pub mod translate;
pub mod websocket;

use axum::Json;
use axum::body::Body;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::anthropic::error::json_error;
use crate::anthropic::schema::{CountTokensResponse, MessagesRequest};
use crate::anthropic::sse::parse_sse_events;
use crate::config;
use crate::logging::create_logger;
use crate::monitor::usage_from_anthropic_sse;
use crate::provider::RequestContext;
use crate::request_identity::ConversationIdentity;
use crate::retry::{compute_backoff_delay, sleep};

use self::client::CodexHttpClient;
use self::compaction::{
    CompactionAttempt, CompactionError, abort_compaction_attempt, activate_compaction,
    apply_compaction_replay, begin_compaction, peek_compaction_replay, request_compaction,
    store_compaction,
};
use self::continuation::{
    ContinuationReservation, abort_continuation_for_owner, continuation_candidate_for_owner,
    record_continuation_for_owner,
};
use self::count_tokens::count_translated_tokens;
use self::translate::IncompleteResponsePolicy;
use self::translate::accumulate::accumulate_response_with_policy_and_traffic;
use self::translate::live_stream::LiveStreamTranslator;
use self::translate::model_allowlist::{ResolvedModel, full_lane_web_search_model};
use self::translate::reducer::finish_metadata_from_upstream;
use self::translate::request::{
    TranslateOptions, claude_ephemeral_fork_label, has_hosted_web_search,
    is_compact_messages_request, translate_request,
};

const MAX_RETRYABLE_LIVE_STREAM_RETRIES: u32 = 10;
const MAX_EMPTY_COMPLETION_RETRIES: u32 = 10;
const EMPTY_CODEX_COMPLETION_DETAIL: &str = "empty_codex_completion";
const LIVE_STREAM_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
use self::translate::stream::translate_stream_bytes_with_traffic;

// ---------------------------------------------------------------------------
// Provider
// ---------------------------------------------------------------------------

pub(crate) fn clear_session_compaction(session_id: &str) {
    compaction::clear_compaction(session_id);
}

pub struct CodexProvider {
    client: Arc<CodexHttpClient>,
}

impl CodexProvider {
    pub(crate) fn with_client(client: Arc<CodexHttpClient>) -> Self {
        Self { client }
    }
}

fn fork_isolated_conversation_identity(
    conversation_identity: Option<ConversationIdentity>,
    fork_label: Option<&str>,
) -> Option<ConversationIdentity> {
    match (conversation_identity, fork_label) {
        (Some(ConversationIdentity::Main(session_id)), Some(label)) => {
            Some(ConversationIdentity::Agent(session_id, label.to_string()))
        }
        (identity, _) => identity,
    }
}

impl CodexProvider {
    async fn handle_messages_inner(
        &self,
        body: MessagesRequest,
        ctx: RequestContext,
        conversation_identity: Option<ConversationIdentity>,
        entry: &crate::ModelEntry,
    ) -> Response {
        let message_id = format!("msg_{}", uuid::Uuid::new_v4().to_string().replace('-', ""));
        let want_stream = body.stream;
        let model = entry.public_id.as_str();
        let mut resolved = selected_model(entry);
        if search::is_standalone_search_request(&body) {
            if let Some(monitor) = ctx.monitor.as_ref() {
                monitor.model_resolved(&ctx.req_id, &resolved.model);
            }
            let (search_request, query) = match search::build_search_request(
                &body,
                &resolved.model,
                ctx.session_id.as_deref(),
            ) {
                Ok(request) => request,
                Err(error) => {
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_request_error",
                        error.to_string(),
                    );
                }
            };
            let log = create_logger("codex");
            let started_at = Instant::now();
            log.info(
                "codex_standalone_search_started",
                Some(serde_json::Map::from_iter([
                    ("reqId".to_string(), serde_json::json!(&ctx.req_id)),
                    ("model".to_string(), serde_json::json!(&resolved.model)),
                    ("stream".to_string(), serde_json::json!(want_stream)),
                ])),
            );
            if let Some(monitor) = ctx.monitor.as_ref() {
                monitor.upstream_started(&ctx.req_id);
            }
            let search_response = match self.client.post_search(&search_request, &ctx).await {
                Ok(response) => response,
                Err(error) => {
                    log.warn(
                        "codex_standalone_search_failed",
                        Some(serde_json::Map::from_iter([
                            ("reqId".to_string(), serde_json::json!(&ctx.req_id)),
                            ("model".to_string(), serde_json::json!(&resolved.model)),
                            ("status".to_string(), serde_json::json!(error.status)),
                            (
                                "ms".to_string(),
                                serde_json::json!(started_at.elapsed().as_millis()),
                            ),
                        ])),
                    );
                    return map_codex_error_to_response(&error);
                }
            };
            log.info(
                "codex_standalone_search_completed",
                Some(serde_json::Map::from_iter([
                    ("reqId".to_string(), serde_json::json!(&ctx.req_id)),
                    ("model".to_string(), serde_json::json!(&resolved.model)),
                    (
                        "resultCount".to_string(),
                        serde_json::json!(search_response.results.as_ref().map(Vec::len)),
                    ),
                    (
                        "ms".to_string(),
                        serde_json::json!(started_at.elapsed().as_millis()),
                    ),
                ])),
            );
            let input_tokens = search::search_request_input_tokens(&search_request);
            let output_tokens = search::search_response_output_tokens(&search_response);
            if let Some(monitor) = ctx.monitor.as_ref() {
                monitor.usage_updated(&ctx.req_id, Some(input_tokens), Some(output_tokens));
            }
            return search::anthropic_search_response(
                &search_response,
                &query,
                &message_id,
                model,
                want_stream,
                input_tokens,
                ctx.traffic.as_deref(),
            );
        }
        let use_responses_lite = apply_model_lane_for_request(
            &mut resolved.model,
            &body,
            entry.lane == crate::ModelLane::CodexResponsesLite,
        );
        if let Some(monitor) = ctx.monitor.as_ref() {
            monitor.model_resolved(&ctx.req_id, &resolved.model);
        }

        let mut translated = match translate_request(
            &body,
            TranslateOptions {
                session_id: ctx.session_id.clone(),
                service_tier: resolved.service_tier.clone(),
                model: resolved.model.clone(),
                use_responses_lite,
            },
        ) {
            Ok(t) => t,
            Err(e) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    e.to_string(),
                );
            }
        };

        if let Err(failure) = apply_request_checks(&ctx, &mut translated, body.max_tokens) {
            return crate::gateway::failure_response(failure, false);
        }
        let compact_boundary = is_compact_messages_request(&body);
        let fork_label = (!compact_boundary)
            .then(|| claude_ephemeral_fork_label(&body))
            .flatten();
        let conversation_identity =
            fork_isolated_conversation_identity(conversation_identity, fork_label);
        let server_compaction_enabled = self.client.features().server_compaction;
        let mut compaction_attempt = None;
        if !server_compaction_enabled && let Some(session_id) = ctx.session_id.as_deref() {
            compaction::clear_compaction(session_id);
        }
        if server_compaction_enabled
            && compact_boundary
            && let Some(session_id) = ctx.session_id.as_deref()
        {
            let attempt = begin_compaction(session_id, &translated.model);
            compaction_attempt = Some(attempt);
            log_compaction_event(
                "server_compaction_triggered",
                &ctx,
                translated.input.len(),
                None,
            );
            if let Some(monitor) = ctx.monitor.as_ref() {
                monitor.compaction_started(&ctx.req_id);
            }
            let mut compaction_ctx = ctx.clone();
            compaction_ctx.monitor = None;
            match request_compaction(self.client.as_ref(), &translated, &compaction_ctx).await {
                Ok(native_history) => {
                    if store_compaction(session_id, attempt, native_history) {
                        log_compaction_event(
                            "server_compaction_completed",
                            &ctx,
                            translated.input.len(),
                            None,
                        );
                    } else {
                        log_compaction_event(
                            "server_compaction_failed",
                            &ctx,
                            translated.input.len(),
                            Some("compaction state was superseded or exceeded the in-memory limit"),
                        );
                    }
                }
                Err(CompactionError::Upstream(error)) if error.usage_limit.is_some() => {
                    abort_compaction_attempt(Some(session_id), Some(attempt));
                    log_compaction_event(
                        "server_compaction_failed",
                        &ctx,
                        translated.input.len(),
                        Some(&error.to_string()),
                    );
                    return map_codex_error_to_response(&error);
                }
                Err(error) => {
                    abort_compaction_attempt(Some(session_id), Some(attempt));
                    log_compaction_event(
                        "server_compaction_failed",
                        &ctx,
                        translated.input.len(),
                        Some(&error.to_string()),
                    );
                }
            }
        } else if server_compaction_enabled && !compact_boundary && fork_label.is_some() {
            if let Some(replayed) = peek_compaction_replay(ctx.session_id.as_deref(), &translated) {
                translated = replayed;
            }
        } else if server_compaction_enabled
            && !compact_boundary
            && let Some(replay) = apply_compaction_replay(ctx.session_id.as_deref(), &translated)
        {
            translated = replay.request;
            compaction_attempt = Some(replay.attempt);
        }

        // Check continuation
        let previous_response_id_enabled = self.client.features().continuation;
        let continuation = continuation_candidate_for_owner(
            conversation_identity.as_ref(),
            &translated,
            previous_response_id_enabled,
        );
        let turn_id = continuation.turn_id();
        let configured_transport = self.client.features().transport;
        let transport = configured_transport.as_str();
        let upstream_started_at = Instant::now();
        let log = create_logger("codex");
        let req_id = ctx.req_id.clone();
        log.info(
            "codex_upstream_request_started",
            Some(serde_json::Map::from_iter([
                ("reqId".to_string(), serde_json::json!(&req_id)),
                ("transport".to_string(), serde_json::json!(transport)),
                ("model".to_string(), serde_json::json!(&resolved.model)),
                ("stream".to_string(), serde_json::json!(want_stream)),
                (
                    "responsesLite".to_string(),
                    serde_json::json!(use_responses_lite),
                ),
                (
                    "previousResponseIdEnabled".to_string(),
                    serde_json::json!(previous_response_id_enabled),
                ),
                (
                    "hasPreviousResponseId".to_string(),
                    serde_json::json!(continuation.candidate().previous_response_id.is_some()),
                ),
                (
                    "inputDeltaCount".to_string(),
                    serde_json::json!(continuation.candidate().input_delta.as_ref().map(Vec::len)),
                ),
                ("turnId".to_string(), serde_json::json!(turn_id)),
            ])),
        );

        // Post to upstream with continuation
        let client = self.client.clone();
        if let Some(monitor) = ctx.monitor.as_ref() {
            monitor.upstream_started(&ctx.req_id);
        }
        if want_stream {
            let stream_request = translated.clone();
            let response = live_stream_response(
                client,
                message_id,
                model,
                ctx,
                stream_request,
                continuation,
                LiveStreamCompaction {
                    compact_boundary,
                    attempt: compaction_attempt,
                },
                configured_transport,
                tail_is_successful_tool_result(&body),
            )
            .await;
            log.info(
                "codex_upstream_response_ready",
                Some(serde_json::Map::from_iter([
                    ("reqId".to_string(), serde_json::json!(&req_id)),
                    ("transport".to_string(), serde_json::json!(transport)),
                    (
                        "status".to_string(),
                        serde_json::json!(response.status().as_u16()),
                    ),
                    (
                        "ms".to_string(),
                        serde_json::json!(upstream_started_at.elapsed().as_millis()),
                    ),
                ])),
            );
            return response;
        }

        let request_continuation = continuation.clone();
        let mut continuation = Some(continuation);
        let mut attempt = 0_u32;
        let successful_tool_tail = tail_is_successful_tool_result(&body);
        let upstream = loop {
            let response = match client
                .post_codex_for_owner(&translated, &ctx, continuation.as_ref())
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    log.warn(
                        "codex_upstream_request_failed",
                        Some(serde_json::Map::from_iter([
                            ("reqId".to_string(), serde_json::json!(&req_id)),
                            ("transport".to_string(), serde_json::json!(transport)),
                            ("status".to_string(), serde_json::json!(e.status)),
                            (
                                "origin".to_string(),
                                serde_json::json!(format!("{:?}", e.origin)),
                            ),
                            ("error".to_string(), serde_json::json!(&e.message)),
                            (
                                "ms".to_string(),
                                serde_json::json!(upstream_started_at.elapsed().as_millis()),
                            ),
                        ])),
                    );
                    abort_compaction_attempt(ctx.session_id.as_deref(), compaction_attempt);
                    abort_continuation_for_owner(&request_continuation);
                    return map_codex_error_to_response(&e);
                }
            };
            if !is_empty_codex_success_completion(&response.body) {
                break response;
            }
            if accept_empty_completion(successful_tool_tail, attempt)
                && buffered_terminal_is_completed(&response.body)
            {
                // A repeated empty success can end a fully resolved tool exchange.
                break response;
            }
            // A successful terminal event with no output would translate into
            // an empty end_turn; retry with full context instead.
            let error = empty_buffered_completion_error(configured_transport);
            drop_live_continuation_for_retry(&mut continuation);
            if attempt >= MAX_EMPTY_COMPLETION_RETRIES {
                log.warn(
                    "codex_empty_completion_exhausted",
                    Some(empty_completion_exhausted_fields(
                        &req_id,
                        transport,
                        &resolved.model,
                        attempt + 1,
                        "max_attempts",
                        upstream_started_at.elapsed().as_millis(),
                    )),
                );
                abort_compaction_attempt(ctx.session_id.as_deref(), compaction_attempt);
                abort_continuation_for_owner(&request_continuation);
                return map_codex_error_to_response(&error);
            }
            let delay = compute_backoff_delay(attempt, None);
            if delay.exceeds_budget {
                log.warn(
                    "codex_empty_completion_exhausted",
                    Some(empty_completion_exhausted_fields(
                        &req_id,
                        transport,
                        &resolved.model,
                        attempt + 1,
                        "backoff_budget",
                        upstream_started_at.elapsed().as_millis(),
                    )),
                );
                abort_compaction_attempt(ctx.session_id.as_deref(), compaction_attempt);
                abort_continuation_for_owner(&request_continuation);
                return map_codex_error_to_response(&error);
            }
            log.warn(
                "codex_empty_completion_retry",
                Some(serde_json::Map::from_iter([
                    ("reqId".to_string(), serde_json::json!(&req_id)),
                    (
                        "configuredTransport".to_string(),
                        serde_json::json!(transport),
                    ),
                    ("model".to_string(), serde_json::json!(&resolved.model)),
                    ("failedAttempt".to_string(), serde_json::json!(attempt + 1)),
                    (
                        "maxAttempts".to_string(),
                        serde_json::json!(MAX_EMPTY_COMPLETION_RETRIES + 1),
                    ),
                    ("delayMs".to_string(), serde_json::json!(delay.wait_ms)),
                    (
                        "ms".to_string(),
                        serde_json::json!(upstream_started_at.elapsed().as_millis()),
                    ),
                ])),
            );
            attempt += 1;
            sleep(delay.wait_ms).await;
        };
        if let Some(failure) = events::first_event_failure(&upstream.body) {
            abort_compaction_attempt(ctx.session_id.as_deref(), compaction_attempt);
            abort_continuation_for_owner(&request_continuation);
            return map_codex_event_failure_to_response(&failure);
        }
        log.info(
            "codex_upstream_response_received",
            Some(serde_json::Map::from_iter([
                ("reqId".to_string(), serde_json::json!(&req_id)),
                ("transport".to_string(), serde_json::json!(transport)),
                ("status".to_string(), serde_json::json!(upstream.status)),
                (
                    "bodyBytes".to_string(),
                    serde_json::json!(upstream.body.len()),
                ),
                (
                    "ms".to_string(),
                    serde_json::json!(upstream_started_at.elapsed().as_millis()),
                ),
            ])),
        );

        if want_stream {
            let estimated_input_tokens = count_translated_tokens(&translated);
            let sse_bytes = match translate_stream_bytes_with_traffic(
                &upstream.body,
                &message_id,
                model,
                estimated_input_tokens,
                ctx.traffic.as_deref(),
            ) {
                Ok(b) => b,
                Err(e) => {
                    abort_compaction_attempt(ctx.session_id.as_deref(), compaction_attempt);
                    abort_continuation_for_owner(&request_continuation);
                    return map_codex_failure_to_response(&format!(
                        "Stream translation error: {e}"
                    ));
                }
            };
            if let Some(monitor) = ctx.monitor.as_ref() {
                let (input_tokens, output_tokens) = usage_from_anthropic_sse(&sse_bytes);
                monitor.stream_progress(
                    &ctx.req_id,
                    sse_bytes.len() as u64,
                    count_sse_events(&sse_bytes),
                    input_tokens,
                    output_tokens,
                );
            }
            update_continuation_from_upstream(
                ctx.session_id.as_deref(),
                &request_continuation,
                compaction_attempt,
                &translated,
                &upstream.body,
                upstream.socket_id,
                compact_boundary,
            );

            let headers = [
                (http::header::CONTENT_TYPE, "text/event-stream"),
                (http::header::CACHE_CONTROL, "no-cache"),
                (http::header::CONNECTION, "keep-alive"),
            ];
            (headers, sse_bytes).into_response()
        } else {
            match accumulate_response_with_policy_and_traffic(
                &upstream.body,
                &message_id,
                model,
                IncompleteResponsePolicy::AllowMaxOutputTokens,
                ctx.traffic.as_deref(),
            ) {
                Ok(json) => {
                    if let Some(monitor) = ctx.monitor.as_ref() {
                        monitor.usage_updated(
                            &ctx.req_id,
                            json.pointer("/usage/input_tokens").and_then(|v| v.as_u64()),
                            json.pointer("/usage/output_tokens")
                                .and_then(|v| v.as_u64()),
                        );
                    }
                    update_continuation_from_upstream(
                        ctx.session_id.as_deref(),
                        &request_continuation,
                        compaction_attempt,
                        &translated,
                        &upstream.body,
                        upstream.socket_id,
                        compact_boundary,
                    );
                    (StatusCode::OK, Json(json)).into_response()
                }
                Err(e) => {
                    abort_compaction_attempt(ctx.session_id.as_deref(), compaction_attempt);
                    abort_continuation_for_owner(&request_continuation);
                    map_codex_failure_to_response(&format!("Accumulation error: {e}"))
                }
            }
        }
    }
}

impl CodexProvider {
    pub(crate) async fn handle_messages_with_conversation_identity(
        &self,
        body: MessagesRequest,
        ctx: RequestContext,
        conversation_identity: Option<ConversationIdentity>,
        entry: &crate::ModelEntry,
    ) -> Response {
        self.handle_messages_inner(body, ctx, conversation_identity, entry)
            .await
    }

    pub(crate) async fn handle_count_tokens(
        &self,
        body: MessagesRequest,
        ctx: RequestContext,
        entry: &crate::ModelEntry,
    ) -> Response {
        let mut resolved = selected_model(entry);
        let use_responses_lite = apply_model_lane_for_request(
            &mut resolved.model,
            &body,
            entry.lane == crate::ModelLane::CodexResponsesLite,
        );
        if let Some(monitor) = ctx.monitor.as_ref() {
            monitor.model_resolved(&ctx.req_id, &resolved.model);
        }

        let mut translated = match translate_request(
            &body,
            TranslateOptions {
                session_id: None,
                service_tier: resolved.service_tier.clone(),
                model: resolved.model.clone(),
                use_responses_lite,
            },
        ) {
            Ok(t) => t,
            Err(e) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    e.to_string(),
                );
            }
        };

        if let Err(failure) = apply_request_checks(&ctx, &mut translated, body.max_tokens) {
            return crate::gateway::failure_response(failure, false);
        }
        let tokens = count_translated_tokens(&translated);
        if let Some(monitor) = ctx.monitor.as_ref() {
            monitor.usage_updated(&ctx.req_id, Some(tokens), None);
        }
        (
            StatusCode::OK,
            Json(CountTokensResponse {
                input_tokens: tokens,
            }),
        )
            .into_response()
    }
}

fn apply_request_checks(
    ctx: &RequestContext,
    translated: &mut translate::request::ResponsesRequest,
    requested_output: Option<u32>,
) -> Result<(), crate::compat::errors::ProviderFailure> {
    use crate::compat::errors::ProviderFailure;
    use translate::request::{Effort, ResponsesReasoning, to_codex_effort};
    if let crate::catalog::effort::Selection::Catalog(value) = &ctx.effort {
        let reason = translated.reasoning.get_or_insert(ResponsesReasoning {
            effort: None,
            summary: None,
            context: None,
        });
        reason.effort = value.as_ref().map(|value| {
            if value == "none" {
                Effort::None
            } else {
                to_codex_effort(Some(value)).unwrap_or_else(|| Effort::Custom(value.clone()))
            }
        });
        if reason
            .effort
            .as_ref()
            .is_some_and(|effort| *effort != Effort::None)
        {
            reason.summary = Some("auto".into());
            translated.include = Some(vec!["reasoning.encrypted_content".into()]);
        } else {
            reason.summary = None;
            translated.include = None;
            if reason.context.is_none() && reason.effort.is_none() {
                translated.reasoning = None;
            }
        }
    }
    const BUDGET: usize = 32 * 1024 * 1024;
    let bytes = serde_json::to_vec(translated).map_err(|_| ProviderFailure::InvalidRequest)?;
    if bytes.len() > BUDGET {
        if !ctx.request_checks.wants_pruning() {
            return Err(ProviderFailure::OutboundTooLarge);
        }
        let mut wire =
            serde_json::from_slice(&bytes).map_err(|_| ProviderFailure::InvalidRequest)?;
        ctx.request_checks.fit_serialized(&mut wire, BUDGET)?;
        *translated = serde_json::from_value(wire).map_err(|_| ProviderFailure::InvalidRequest)?;
    }
    if ctx.request_checks.needs_context() {
        ctx.request_checks.context(
            count_translated_tokens(translated),
            requested_output.map(u64::from),
        )?;
    }
    Ok(())
}

pub(crate) fn selected_model(entry: &crate::ModelEntry) -> ResolvedModel {
    use crate::ServiceTier;
    use translate::request::ServiceTier as WireTier;
    let service_tier = match entry.service_tier {
        Some(ServiceTier::Priority) => Some(WireTier::Priority),
        Some(ServiceTier::Ultrafast) => Some(WireTier::Ultrafast),
        _ => None,
    };
    ResolvedModel {
        model: entry.upstream_id.clone(),
        service_tier,
    }
}

/// Picks the upstream model and lane for a request. Hosted web_search must
/// run on the full Responses API (the lite lane rejects hosted tools), and
/// lite-only models like gpt-5.6-luna don't exist there, so such requests
/// are upgraded to a full-lane model. Returns whether to use the lite lane.
fn apply_model_lane_for_request(
    model: &mut String,
    body: &MessagesRequest,
    selected_lite: bool,
) -> bool {
    if has_hosted_web_search(body) {
        *model = full_lane_web_search_model(model).to_string();
        return false;
    }
    selected_lite
}

fn count_sse_events(bytes: &[u8]) -> u64 {
    String::from_utf8_lossy(bytes).matches("event:").count() as u64
}

fn log_compaction_event(
    event: &str,
    ctx: &RequestContext,
    input_items: usize,
    error: Option<&str>,
) {
    let mut fields = serde_json::Map::new();
    fields.insert("reqId".into(), serde_json::json!(ctx.req_id));
    fields.insert("inputItems".into(), serde_json::json!(input_items));
    if let Some(error) = error {
        fields.insert("error".into(), serde_json::json!(error));
        create_logger("codex").warn(event, Some(fields));
    } else {
        create_logger("codex").info(event, Some(fields));
    }
}

fn abort_request_state(
    session_id: Option<&str>,
    continuation: &ContinuationReservation,
    compaction_attempt: Option<CompactionAttempt>,
) {
    abort_compaction_attempt(session_id, compaction_attempt);
    abort_continuation_for_owner(continuation);
}

struct LiveRequestStateCleanup {
    continuation: ContinuationReservation,
    session_id: Option<String>,
    compaction_attempt: Option<CompactionAttempt>,
    armed: bool,
}

impl LiveRequestStateCleanup {
    fn new(
        continuation: ContinuationReservation,
        session_id: Option<String>,
        compaction_attempt: Option<CompactionAttempt>,
    ) -> Self {
        Self {
            continuation,
            session_id,
            compaction_attempt,
            armed: true,
        }
    }

    fn abort(&mut self) {
        if self.armed {
            abort_request_state(
                self.session_id.as_deref(),
                &self.continuation,
                self.compaction_attempt,
            );
            self.armed = false;
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for LiveRequestStateCleanup {
    fn drop(&mut self) {
        if self.armed {
            abort_request_state(
                self.session_id.as_deref(),
                &self.continuation,
                self.compaction_attempt,
            );
        }
    }
}

enum LiveStreamStart {
    Response(Response),
    Retry {
        error: client::CodexError,
        full_context_retry_attempted: bool,
    },
}

#[derive(Clone, Copy)]
struct LiveStreamCompaction {
    compact_boundary: bool,
    attempt: Option<CompactionAttempt>,
}

#[allow(clippy::too_many_arguments)]
async fn live_stream_response(
    client: Arc<CodexHttpClient>,
    message_id: String,
    model: &str,
    ctx: RequestContext,
    request_body: translate::request::ResponsesRequest,
    continuation: ContinuationReservation,
    compaction: LiveStreamCompaction,
    transport: config::CodexTransport,
    successful_tool_tail: bool,
) -> Response {
    let model = model.to_string();
    let started_at = Instant::now();
    let request_continuation = continuation.clone();
    // Transport failures interrupt the consecutive empty-success sequence.
    let mut empty_completion_attempts = 0_u32;
    let mut cleanup = LiveRequestStateCleanup::new(
        request_continuation.clone(),
        ctx.session_id.clone(),
        compaction.attempt,
    );
    let mut attempt = 0_u32;
    let mut continuation = Some(continuation);

    loop {
        let upstream_events = match transport {
            config::CodexTransport::Http => {
                client
                    .stream_codex_http_events_for_owner(&request_body, &ctx)
                    .await
            }
            config::CodexTransport::WebSocket => {
                client
                    .stream_codex_websocket_events_for_owner(
                        &request_body,
                        &ctx,
                        continuation.as_ref(),
                    )
                    .await
            }
            config::CodexTransport::Auto => {
                client
                    .stream_codex_auto_events_for_owner(&request_body, &ctx, continuation.as_ref())
                    .await
            }
        };
        let upstream_events = match upstream_events {
            Ok(events) => events,
            Err(err) if err.origin == client::CodexErrorOrigin::Http => {
                cleanup.abort();
                return map_codex_error_to_response(&err);
            }
            Err(err) if retryable_live_start_codex_error(&err) => {
                empty_completion_attempts = 0;
                let dropped = drop_live_continuation_for_retry(&mut continuation);
                if dropped && is_missing_previous_response_error(&err) {
                    attempt += 1;
                    continue;
                }
                if attempt >= MAX_RETRYABLE_LIVE_STREAM_RETRIES {
                    cleanup.abort();
                    return map_codex_error_to_response(&err);
                }
                let delay = compute_backoff_delay(attempt, err.retry_after.as_deref());
                if delay.exceeds_budget {
                    cleanup.abort();
                    return map_codex_error_to_response(&err);
                }
                attempt += 1;
                sleep(delay.wait_ms).await;
                continue;
            }
            Err(err) => {
                cleanup.abort();
                return map_codex_error_to_response(&err);
            }
        };

        match live_stream_response_once(
            upstream_events,
            message_id.clone(),
            &model,
            ctx.clone(),
            request_continuation.clone(),
            request_body.clone(),
            compaction,
            transport,
            accept_empty_completion(successful_tool_tail, empty_completion_attempts),
        )
        .await
        {
            LiveStreamStart::Response(response) => {
                cleanup.disarm();
                return response;
            }
            LiveStreamStart::Retry {
                error,
                full_context_retry_attempted,
            } => {
                // The incremental HTTP reader performs its own bounded
                // pre-semantic retries so it can stop immediately when the
                // consumer disappears. Do not multiply that exhausted retry
                // loop by the provider-level WebSocket retry policy.
                if error.origin == client::CodexErrorOrigin::Http {
                    cleanup.abort();
                    return map_codex_error_to_response(&error);
                }
                if error.detail.as_deref() == Some(EMPTY_CODEX_COMPLETION_DETAIL) {
                    empty_completion_attempts += 1;
                } else {
                    empty_completion_attempts = 0;
                }
                let dropped = drop_live_continuation_for_retry(&mut continuation);
                if full_context_retry_attempted && is_missing_previous_response_error(&error) {
                    cleanup.abort();
                    return map_codex_error_to_response(&error);
                }
                if dropped && is_missing_previous_response_error(&error) {
                    attempt += 1;
                    continue;
                }
                if attempt >= MAX_RETRYABLE_LIVE_STREAM_RETRIES {
                    if is_empty_completion_error(&error) {
                        create_logger("codex").warn(
                            "codex_empty_completion_exhausted",
                            Some(empty_completion_exhausted_fields(
                                &ctx.req_id,
                                transport.as_str(),
                                &model,
                                attempt + 1,
                                "max_attempts",
                                started_at.elapsed().as_millis(),
                            )),
                        );
                    }
                    cleanup.abort();
                    return map_codex_error_to_response(&error);
                }
                let delay = compute_backoff_delay(attempt, error.retry_after.as_deref());
                if delay.exceeds_budget {
                    if is_empty_completion_error(&error) {
                        create_logger("codex").warn(
                            "codex_empty_completion_exhausted",
                            Some(empty_completion_exhausted_fields(
                                &ctx.req_id,
                                transport.as_str(),
                                &model,
                                attempt + 1,
                                "backoff_budget",
                                started_at.elapsed().as_millis(),
                            )),
                        );
                    }
                    cleanup.abort();
                    return map_codex_error_to_response(&error);
                }
                attempt += 1;
                sleep(delay.wait_ms).await;
            }
        }
    }
}

fn provider_retry(
    upstream_events: &websocket::CodexWebSocketEventStream,
    error: client::CodexError,
) -> LiveStreamStart {
    let full_context_retry_attempted = upstream_events.used_full_context_retry();
    upstream_events.mark_provider_retry_handoff();
    LiveStreamStart::Retry {
        error,
        full_context_retry_attempted,
    }
}

#[allow(clippy::too_many_arguments)]
async fn live_stream_response_once(
    mut upstream_events: websocket::CodexWebSocketEventStream,
    message_id: String,
    model: &str,
    ctx: RequestContext,
    request_continuation: ContinuationReservation,
    request_body: translate::request::ResponsesRequest,
    compaction: LiveStreamCompaction,
    configured_transport: config::CodexTransport,
    accept_empty: bool,
) -> LiveStreamStart {
    let estimated_input_tokens = count_translated_tokens(&request_body);
    let mut translator = LiveStreamTranslator::with_estimated_input_tokens(
        message_id,
        model.to_string(),
        estimated_input_tokens,
    )
    .with_incomplete_response_policy(IncompleteResponsePolicy::AllowMaxOutputTokens);
    let mut upstream_sse_body = Vec::new();
    // Keep protocol framing private until real output makes a transparent retry unsafe.
    // Every branch that consumes pending_chunk returns, so it is never flushed twice.
    let mut pending_chunk = Vec::new();
    let mut generation_started = false;

    while let Some(item) = upstream_events.recv().await {
        let payload = match item {
            Ok(payload) => payload,
            Err(err) => {
                if retryable_live_start_codex_error(&err) {
                    return provider_retry(&upstream_events, err);
                }
                abort_request_state(
                    ctx.session_id.as_deref(),
                    &request_continuation,
                    compaction.attempt,
                );
                return LiveStreamStart::Response(map_codex_error_to_response(&err));
            }
        };
        if !generation_started && codex_generation_event(&payload) {
            if let Some(monitor) = ctx.monitor.as_ref() {
                monitor.generation_started(&ctx.req_id);
            }
            generation_started = true;
        }
        append_upstream_sse_payload(&mut upstream_sse_body, &payload);
        let (chunk, terminal) = match translate_live_stream_payload(&mut translator, &payload, None)
        {
            Ok(result) => result,
            Err(message) => {
                // A spent subscription window reopens hours from now, so the
                // retry budget can only burn the request down to the same 429.
                // Report it once, with the reset clock upstream supplied.
                if let Some(limit) = events::usage_limit_from_event(&payload) {
                    abort_request_state(
                        ctx.session_id.as_deref(),
                        &request_continuation,
                        compaction.attempt,
                    );
                    return LiveStreamStart::Response(usage_limit_response(&limit));
                }
                if let Some(failure) = events::classify_event_failure(&payload) {
                    if failure.retryable() {
                        return provider_retry(
                            &upstream_events,
                            codex_event_failure_error(
                                &failure,
                                client::CodexErrorOrigin::WebSocket,
                            ),
                        );
                    }
                    abort_request_state(
                        ctx.session_id.as_deref(),
                        &request_continuation,
                        compaction.attempt,
                    );
                    return LiveStreamStart::Response(map_codex_event_failure_to_response(
                        &failure,
                    ));
                }
                abort_request_state(
                    ctx.session_id.as_deref(),
                    &request_continuation,
                    compaction.attempt,
                );
                return LiveStreamStart::Response(map_codex_failure_to_response(&message));
            }
        };
        pending_chunk.extend_from_slice(&chunk);
        if terminal
            && !events::is_standard_max_output_tokens_incomplete(&payload)
            && is_codex_success_terminal_event(&payload)
            && !translator.has_semantic_output()
            && !(accept_empty && terminal_status_is_completed(&payload))
        {
            create_logger("codex").warn(
                "codex_empty_completion_retry",
                Some(serde_json::Map::from_iter([
                    ("reqId".to_string(), serde_json::json!(&ctx.req_id)),
                    (
                        "configuredTransport".to_string(),
                        serde_json::json!(configured_transport.as_str()),
                    ),
                    ("model".to_string(), serde_json::json!(model)),
                    ("stream".to_string(), serde_json::json!(true)),
                ])),
            );
            return provider_retry(&upstream_events, empty_live_completion_error());
        }
        if translator.has_semantic_output() && !pending_chunk.is_empty() {
            record_live_stream_downstream_capture(&ctx, &pending_chunk);
            record_live_stream_progress(&ctx, &pending_chunk);
            if terminal {
                update_continuation_from_upstream(
                    ctx.session_id.as_deref(),
                    &request_continuation,
                    compaction.attempt,
                    &request_body,
                    &upstream_sse_body,
                    upstream_events.socket_id(),
                    compaction.compact_boundary,
                );
                return LiveStreamStart::Response(single_live_stream_response(pending_chunk));
            }
            return LiveStreamStart::Response(remaining_live_stream_response(
                upstream_events,
                translator,
                pending_chunk,
                ctx,
                request_continuation,
                request_body,
                upstream_sse_body,
                compaction,
            ));
        }
        if terminal {
            update_continuation_from_upstream(
                ctx.session_id.as_deref(),
                &request_continuation,
                compaction.attempt,
                &request_body,
                &upstream_sse_body,
                upstream_events.socket_id(),
                compaction.compact_boundary,
            );
            if pending_chunk.is_empty() {
                return LiveStreamStart::Response(empty_live_stream_response());
            }
            record_live_stream_downstream_capture(&ctx, &pending_chunk);
            record_live_stream_progress(&ctx, &pending_chunk);
            return LiveStreamStart::Response(single_live_stream_response(pending_chunk));
        }
    }

    provider_retry(
        &upstream_events,
        client::CodexError {
            status: 0,
            message: "WebSocket connection closed before terminal Codex response event".to_string(),
            detail: Some(websocket::WEBSOCKET_MISSING_TERMINAL_DETAIL.to_string()),
            retry_after: None,
            usage_limit: None,
            origin: client::CodexErrorOrigin::WebSocket,
        },
    )
}

const MAX_PASSIVE_REMINDER_BLOCK_BYTES: usize = 4096;
const MAX_PASSIVE_REMINDER_SEGMENT_BYTES: usize = 512;
const MAX_PASSIVE_REMINDER_SEGMENTS: usize = 8;
const MAX_TRAILING_PASSIVE_REMINDER_MESSAGES: usize = 8;

fn is_ascii_uint(s: &str) -> bool {
    (1..=20).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_ascii_int(s: &str) -> bool {
    is_ascii_uint(s.strip_prefix('-').unwrap_or(s))
}

fn is_js_number(s: &str) -> bool {
    let (mantissa, exp) = match s.find(['e', 'E']) {
        Some(idx) => (&s[..idx], Some(&s[idx + 1..])),
        None => (s, None),
    };
    let mantissa_ok = match mantissa.split_once('.') {
        Some((whole, frac)) => is_ascii_uint(whole) && is_ascii_uint(frac),
        None => is_ascii_uint(mantissa),
    };
    let exp_ok = match exp {
        Some(exp_part) => is_ascii_uint(exp_part.strip_prefix(['+', '-']).unwrap_or(exp_part)),
        None => true,
    };
    mantissa_ok && exp_ok
}

fn is_signed_js_number(s: &str) -> bool {
    is_js_number(s.strip_prefix('-').unwrap_or(s))
}

fn is_compact_tokens(s: &str) -> bool {
    let core = s.strip_suffix(['k', 'm', 'b', 'q', 't']).unwrap_or(s);
    match core.split_once('.') {
        Some((whole, frac)) => is_ascii_uint(whole) && is_ascii_uint(frac),
        None => is_ascii_uint(core),
    }
}

/// Strictly matches passive numeric/telemetry `<system-reminder>` bodies emitted by
/// Claude Code (`total_tokens_reminder`, `token_usage`, `budget_usd`, `output_token_usage`).
/// Rejects hook outputs, queued user commands, and any multi-line or unknown text.
/// Note: Anthropic `Message` carries only `role` and `content`, so this is a narrow
/// lexical allowlist rather than authenticated provenance.
fn is_passive_claude_code_telemetry_reminder(body: &str) -> bool {
    if body.contains('\n') || body.contains('\r') {
        return false;
    }
    if let Some(tokens) = body
        .strip_prefix("<total_tokens>")
        .and_then(|s| s.strip_suffix(" tokens left</total_tokens>"))
    {
        return tokens == "Infinite" || is_ascii_uint(tokens);
    }
    if let Some(rest) = body.strip_prefix("Token usage: ")
        && let Some((counts, rem)) = rest.split_once("; ")
        && let Some((used, total)) = counts.split_once('/')
        && let Some(rem) = rem.strip_suffix(" remaining")
    {
        return is_ascii_uint(used) && is_ascii_uint(total) && is_ascii_int(rem);
    }
    if let Some(rest) = body.strip_prefix("USD budget: $")
        && let Some((counts, rem)) = rest.split_once("; $")
        && let Some((used, total)) = counts.split_once("/$")
        && let Some(rem) = rem.strip_suffix(" remaining")
    {
        return is_js_number(used) && is_js_number(total) && is_signed_js_number(rem);
    }
    if let Some(rest) = body.strip_prefix("Output tokens \u{2014} turn: ")
        && let Some((turn, session)) = rest.split_once(" \u{00b7} session: ")
    {
        let turn_ok = match turn.split_once(" / ") {
            Some((used, budget)) => is_compact_tokens(used) && is_compact_tokens(budget),
            None => is_compact_tokens(turn),
        };
        return turn_ok && is_compact_tokens(session);
    }
    false
}

fn is_ignorable_tool_tail_text(text: &str) -> bool {
    let mut rest = text.trim();
    if rest.is_empty() {
        return true;
    }
    if rest.len() > MAX_PASSIVE_REMINDER_BLOCK_BYTES {
        return false;
    }
    let mut segments = 0_usize;
    while !rest.is_empty() {
        if segments >= MAX_PASSIVE_REMINDER_SEGMENTS {
            return false;
        }
        let Some(after_open) = rest.strip_prefix("<system-reminder>") else {
            return false;
        };
        let Some((inner, after_close)) = after_open.split_once("</system-reminder>") else {
            return false;
        };
        if inner.len() > MAX_PASSIVE_REMINDER_SEGMENT_BYTES || inner.contains("<system-reminder") {
            return false;
        }
        if !is_passive_claude_code_telemetry_reminder(inner.trim()) {
            return false;
        }
        segments += 1;
        rest = after_close.trim_start();
    }
    segments > 0
}

fn is_passive_reminder_only_user_message(message: &crate::anthropic::schema::Message) -> bool {
    if message.role != "user" {
        return false;
    }
    match &message.content {
        serde_json::Value::String(text) => is_ignorable_tool_tail_text(text),
        serde_json::Value::Array(blocks) => {
            !blocks.is_empty()
                && blocks.iter().all(|block| {
                    block.get("type").and_then(|v| v.as_str()) == Some("text")
                        && block
                            .get("text")
                            .and_then(|v| v.as_str())
                            .is_some_and(is_ignorable_tool_tail_text)
                })
        }
        _ => false,
    }
}

/// Empty success is eligible only when the last exchange resolves every tool call.
/// Text and system messages remain instructions (even when described as hook output),
/// except for whitespace and passive Claude Code runtime telemetry `<system-reminder>` blocks.
fn tail_is_successful_tool_result(body: &MessagesRequest) -> bool {
    use std::collections::HashSet;

    let mut messages = body.messages.as_slice();
    let mut peeled = 0_usize;
    while peeled < MAX_TRAILING_PASSIVE_REMINDER_MESSAGES
        && messages
            .last()
            .is_some_and(is_passive_reminder_only_user_message)
    {
        messages = &messages[..messages.len() - 1];
        peeled += 1;
    }

    let [.., assistant, user] = messages else {
        return false;
    };
    if assistant.role != "assistant" || user.role != "user" {
        return false;
    }
    let (Some(calls), Some(results)) = (assistant.content.as_array(), user.content.as_array())
    else {
        return false;
    };
    let mut pending = HashSet::new();
    for block in calls {
        if block.get("type").and_then(|v| v.as_str()) == Some("tool_use") {
            let Some(id) = block
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|id| !id.is_empty())
            else {
                return false;
            };
            if !pending.insert(id) {
                return false;
            }
        }
    }
    if pending.is_empty() {
        return false;
    }
    for block in results {
        match block.get("type").and_then(|v| v.as_str()) {
            Some("text")
                if block
                    .get("text")
                    .and_then(|v| v.as_str())
                    .is_some_and(is_ignorable_tool_tail_text) => {}
            Some("tool_result") => {
                if !matches!(
                    block.get("is_error"),
                    None | Some(serde_json::Value::Bool(false))
                ) {
                    return false;
                }
                let Some(id) = block.get("tool_use_id").and_then(|v| v.as_str()) else {
                    return false;
                };
                if !pending.remove(id) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    pending.is_empty()
}

/// An empty end_turn must not hide a missing or contradictory upstream status.
fn terminal_status_is_completed(payload: &serde_json::Value) -> bool {
    payload.pointer("/response/status").and_then(|v| v.as_str()) == Some("completed")
}

fn buffered_terminal_is_completed(upstream_sse: &[u8]) -> bool {
    crate::anthropic::sse::parse_sse_events(upstream_sse)
        .into_iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .rfind(events::event_is_terminal)
        .is_some_and(|payload| {
            is_codex_success_terminal_event(&payload) && terminal_status_is_completed(&payload)
        })
}

/// Retry once with full context before permitting an empty successful tool follow-up.
/// Repetition is a heuristic, not proof that the tool delivered a user-visible answer.
fn accept_empty_completion(successful_tool_tail: bool, empty_attempts: u32) -> bool {
    successful_tool_tail && empty_attempts >= 1
}

fn empty_live_completion_error() -> client::CodexError {
    client::CodexError {
        status: 503,
        message: "Codex completed without producing output".to_string(),
        detail: Some(EMPTY_CODEX_COMPLETION_DETAIL.to_string()),
        retry_after: None,
        usage_limit: None,
        origin: client::CodexErrorOrigin::WebSocket,
    }
}

fn codex_generation_event(payload: &serde_json::Value) -> bool {
    !matches!(
        payload.get("type").and_then(|value| value.as_str()),
        Some("codex.rate_limits" | "keepalive") | None
    )
}

fn translate_live_stream_payload(
    translator: &mut LiveStreamTranslator,
    payload: &serde_json::Value,
    traffic: Option<&crate::traffic::TrafficCapture>,
) -> Result<(Vec<u8>, bool), String> {
    let chunk = translator.accept(payload, traffic)?;
    let terminal = events::event_is_terminal(payload) || translator.is_finished();
    Ok((chunk, terminal))
}

fn record_live_stream_downstream_capture(ctx: &RequestContext, chunk: &[u8]) {
    let Some(traffic) = ctx.traffic.as_ref() else {
        return;
    };
    for event in parse_sse_events(chunk) {
        let Ok(data) = serde_json::from_str::<serde_json::Value>(&event.data) else {
            continue;
        };
        traffic.write_json_event(
            "050-downstream-event",
            &serde_json::json!({
                "event": event.event.as_deref().unwrap_or("message"),
                "data": data,
            }),
        );
    }
}

fn record_live_stream_progress(ctx: &RequestContext, chunk: &[u8]) {
    if let Some(monitor) = ctx.monitor.as_ref() {
        let (input_tokens, output_tokens) = usage_from_anthropic_sse(chunk);
        monitor.stream_progress(
            &ctx.req_id,
            chunk.len() as u64,
            count_sse_events(chunk),
            input_tokens,
            output_tokens,
        );
    }
}

fn single_live_stream_response(chunk: Vec<u8>) -> Response {
    event_stream_response(futures_util::stream::once(async move {
        Ok::<Bytes, std::io::Error>(Bytes::from(chunk))
    }))
}

fn empty_live_stream_response() -> Response {
    event_stream_response(futures_util::stream::empty::<Result<Bytes, std::io::Error>>())
}

#[allow(clippy::too_many_arguments)]
fn remaining_live_stream_response(
    mut upstream_events: websocket::CodexWebSocketEventStream,
    mut translator: LiveStreamTranslator,
    first_chunk: Vec<u8>,
    ctx: RequestContext,
    request_continuation: ContinuationReservation,
    request_body: translate::request::ResponsesRequest,
    mut upstream_sse_body: Vec<u8>,
    compaction: LiveStreamCompaction,
) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(64);
    ctx.tasks.clone().spawn(async move {
        if tx.send(Ok(Bytes::from(first_chunk))).await.is_err() {
            abort_request_state(
                ctx.session_id.as_deref(),
                &request_continuation,
                compaction.attempt,
            );
            return;
        }
        let mut heartbeat = tokio::time::interval(LIVE_STREAM_HEARTBEAT_INTERVAL);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        heartbeat.tick().await;
        loop {
            let item = tokio::select! {
                biased;
                _ = async { tokio::select! { _ = tx.closed() => (), _ = ctx.cancel.cancelled() => () } } => {
                    abort_request_state(
                        ctx.session_id.as_deref(),
                        &request_continuation,
                        compaction.attempt,
                    );
                    return;
                }
                item = upstream_events.recv() => item,
                _ = heartbeat.tick() => {
                    let chunk = translator.ping_chunk(ctx.traffic.as_deref());
                    if !chunk.is_empty() {
                        record_live_stream_progress(&ctx, &chunk);
                        if tx.send(Ok(Bytes::from(chunk))).await.is_err() {
                            abort_request_state(
                                ctx.session_id.as_deref(),
                                &request_continuation,
                                compaction.attempt,
                            );
                            return;
                        }
                    }
                    continue;
                }
            };
            let Some(item) = item else {
                break;
            };
            match item {
                Ok(payload) => {
                    append_upstream_sse_payload(&mut upstream_sse_body, &payload);
                    let (chunk, terminal) = match translate_live_stream_payload(
                        &mut translator,
                        &payload,
                        ctx.traffic.as_deref(),
                    ) {
                        Ok(result) => result,
                        Err(message) => {
                            abort_request_state(
                                ctx.session_id.as_deref(),
                                &request_continuation,
                                compaction.attempt,
                            );
                            let failure = events::classify_event_failure(&payload);
                            let error_type = failure
                                .as_ref()
                                .map_or("api_error", events::CodexEventFailure::client_error_type);
                            let error_message = failure
                                .as_ref()
                                .map_or(message.as_str(), |failure| failure.message.as_str());
                            let chunk = translator.error_chunk(
                                error_message,
                                error_type,
                                ctx.traffic.as_deref(),
                            );
                            if !chunk.is_empty() {
                                record_live_stream_progress(&ctx, &chunk);
                                let _ = tx.send(Ok(Bytes::from(chunk))).await;
                            }
                            return;
                        }
                    };
                    if !chunk.is_empty() {
                        record_live_stream_progress(&ctx, &chunk);
                        if tx.send(Ok(Bytes::from(chunk))).await.is_err() {
                            abort_request_state(
                                ctx.session_id.as_deref(),
                                &request_continuation,
                                compaction.attempt,
                            );
                            return;
                        }
                    }
                    if terminal {
                        update_continuation_from_upstream(
                            ctx.session_id.as_deref(),
                            &request_continuation,
                            compaction.attempt,
                            &request_body,
                            &upstream_sse_body,
                            upstream_events.socket_id(),
                            compaction.compact_boundary,
                        );
                        return;
                    }
                }
                Err(err) => {
                    abort_request_state(
                        ctx.session_id.as_deref(),
                        &request_continuation,
                        compaction.attempt,
                    );
                    if err.origin == client::CodexErrorOrigin::WebSocket {
                        let chunk = translator
                            .finish_after_closed_completed_tool_call(ctx.traffic.as_deref());
                        if !chunk.is_empty() {
                            record_live_stream_progress(&ctx, &chunk);
                            let _ = tx.send(Ok(Bytes::from(chunk))).await;
                            return;
                        }
                    }
                    let error_type = codex_stream_error_type(&err);
                    let chunk = translator.error_chunk(
                        codex_error_message(&err),
                        error_type,
                        ctx.traffic.as_deref(),
                    );
                    if !chunk.is_empty() {
                        record_live_stream_progress(&ctx, &chunk);
                        let _ = tx.send(Ok(Bytes::from(chunk))).await;
                    }
                    return;
                }
            }
        }

        abort_request_state(
            ctx.session_id.as_deref(),
            &request_continuation,
            compaction.attempt,
        );
        let chunk = translator.finish_after_closed_completed_tool_call(ctx.traffic.as_deref());
        if !chunk.is_empty() {
            record_live_stream_progress(&ctx, &chunk);
            let _ = tx.send(Ok(Bytes::from(chunk))).await;
            return;
        }
        let chunk = translator.error_chunk(
            "Upstream event stream closed before terminal Codex response event",
            "api_error",
            ctx.traffic.as_deref(),
        );
        if !chunk.is_empty() {
            record_live_stream_progress(&ctx, &chunk);
            let _ = tx.send(Ok(Bytes::from(chunk))).await;
        }
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async {
        rx.recv().await.map(|item| (item, rx))
    });
    event_stream_response(stream)
}

fn append_upstream_sse_payload(buffer: &mut Vec<u8>, payload: &serde_json::Value) {
    let text = payload.to_string();
    for line in text.lines() {
        buffer.extend_from_slice(b"data: ");
        buffer.extend_from_slice(line.as_bytes());
        buffer.push(b'\n');
    }
    buffer.push(b'\n');
}

fn event_stream_response<S>(stream: S) -> Response
where
    S: futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
{
    let headers = [
        (http::header::CONTENT_TYPE, "text/event-stream"),
        (http::header::CACHE_CONTROL, "no-cache"),
        (http::header::CONNECTION, "keep-alive"),
    ];
    (headers, Body::from_stream(stream)).into_response()
}

/// True when *error* is the empty-completion 503 rather than some other
/// retryable failure sharing the live-stream retry loop.
fn is_empty_completion_error(error: &client::CodexError) -> bool {
    error.detail.as_deref() == Some(EMPTY_CODEX_COMPLETION_DETAIL)
}

/// Log fields for giving up on an empty completion, on either exit.
///
/// `reason` separates the two: `"max_attempts"` when the retry budget ran
/// out, `"backoff_budget"` when the next delay would have exceeded the
/// backoff budget. They produce the same 503, so the log is the only place
/// the difference is visible.
fn empty_completion_exhausted_fields(
    req_id: &str,
    configured_transport: &str,
    model: &str,
    attempts: u32,
    reason: &str,
    elapsed_ms: u128,
) -> serde_json::Map<String, serde_json::Value> {
    serde_json::Map::from_iter([
        ("reqId".to_string(), serde_json::json!(req_id)),
        (
            "configuredTransport".to_string(),
            serde_json::json!(configured_transport),
        ),
        ("model".to_string(), serde_json::json!(model)),
        ("attempts".to_string(), serde_json::json!(attempts)),
        ("reason".to_string(), serde_json::json!(reason)),
        ("ms".to_string(), serde_json::json!(elapsed_ms)),
    ])
}

fn empty_buffered_completion_error(
    configured_transport: config::CodexTransport,
) -> client::CodexError {
    client::CodexError {
        status: 503,
        message: "Codex completed without producing output".to_string(),
        detail: Some(EMPTY_CODEX_COMPLETION_DETAIL.to_string()),
        retry_after: None,
        usage_limit: None,
        origin: match configured_transport {
            config::CodexTransport::Http => client::CodexErrorOrigin::BufferedHttp,
            _ => client::CodexErrorOrigin::BufferedWebSocket,
        },
    }
}

/// True when the buffered upstream body ended in a successful terminal event
/// without ever producing semantic output (text, thinking, tool, web search).
fn is_empty_codex_success_completion(upstream_sse: &[u8]) -> bool {
    use self::translate::reducer::{ReducerEvent, TERM_COMPLETED, TERM_DONE};

    let Ok(events) = self::translate::reducer::reduce_upstream_bytes(upstream_sse) else {
        return false;
    };
    let mut saw_success_terminal = false;
    for event in &events {
        match event {
            ReducerEvent::TextDelta { text, .. } if !text.is_empty() => return false,
            ReducerEvent::ThinkingStart { .. }
            | ReducerEvent::ToolStart { .. }
            | ReducerEvent::WebSearch { .. } => return false,
            ReducerEvent::Finish { terminal_type, .. }
                if terminal_type == TERM_COMPLETED || terminal_type == TERM_DONE =>
            {
                saw_success_terminal = true;
            }
            _ => {}
        }
    }
    saw_success_terminal
}

fn is_codex_success_terminal_event(payload: &serde_json::Value) -> bool {
    events::event_is_success_terminal(payload)
}

fn retryable_live_start_codex_error(err: &client::CodexError) -> bool {
    if err.origin == client::CodexErrorOrigin::WebSocketHandshake {
        if err.detail.as_deref() == Some(websocket::WEBSOCKET_PROXY_TUNNEL_REJECTED_DETAIL) {
            return false;
        }
        return err.status == 0 || matches!(err.status, 429 | 500 | 502 | 503 | 504 | 529);
    }
    if err.detail.as_deref() == Some(websocket::WEBSOCKET_KEEPALIVE_FAILURE_DETAIL) {
        return true;
    }
    matches!(err.status, 429 | 500 | 502 | 503 | 504 | 529)
        || (err.status == 0 && retryable_live_message(codex_error_message(err)))
}

fn is_missing_previous_response_error(err: &client::CodexError) -> bool {
    matches!(
        err.detail.as_deref(),
        Some("previous_response_not_found")
            | Some(websocket::WEBSOCKET_CONTINUATION_SOCKET_MISSING_DETAIL)
    )
}

fn drop_live_continuation_for_retry(continuation: &mut Option<ContinuationReservation>) -> bool {
    if continuation
        .as_ref()
        .and_then(|reservation| reservation.candidate().previous_response_id.as_deref())
        .is_none()
    {
        return false;
    }

    if let Some(reservation) = continuation.as_ref() {
        *continuation = Some(reservation.full_context_retry());
    }
    true
}

fn retryable_live_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "overloaded",
        "rate limit",
        "you can retry your request",
        "temporarily unavailable",
        "timed out",
        "connection closed",
        "connection reset",
        "broken pipe",
        "epipe",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn codex_event_failure_error(
    failure: &events::CodexEventFailure,
    origin: client::CodexErrorOrigin,
) -> client::CodexError {
    client::CodexError {
        status: failure.status,
        message: failure.message.clone(),
        detail: Some(failure.message.clone()),
        retry_after: failure.retry_after.clone(),
        usage_limit: None,
        origin,
    }
}

fn codex_stream_error_type(err: &client::CodexError) -> &'static str {
    match err.status {
        429 => "rate_limit_error",
        529 => "overloaded_error",
        _ if codex_error_message(err)
            .to_lowercase()
            .contains("overloaded") =>
        {
            "overloaded_error"
        }
        _ => "api_error",
    }
}

#[allow(clippy::too_many_arguments)]
fn update_continuation_from_upstream(
    session_id: Option<&str>,
    continuation: &ContinuationReservation,
    compaction_attempt: Option<CompactionAttempt>,
    request_body: &translate::request::ResponsesRequest,
    upstream_body: &[u8],
    socket_id: Option<u64>,
    compact_boundary: bool,
) {
    match finish_metadata_from_upstream(upstream_body) {
        Ok(Some(finish)) if finish.continuation_eligible => {
            if compact_boundary {
                activate_compaction(
                    session_id,
                    compaction_attempt,
                    &request_body.model,
                    &finish.output_items,
                );
            }
            record_continuation_for_owner(
                continuation,
                request_body,
                finish.response_id.as_deref(),
                socket_id,
                &finish.output_items,
            );
        }
        _ => {
            abort_compaction_attempt(session_id, compaction_attempt);
            abort_continuation_for_owner(continuation);
        }
    }
}

// ---------------------------------------------------------------------------
// Error mapping
// ---------------------------------------------------------------------------

/// Answer a spent subscription window with the rate limit headers the client
/// reads, so it can name the exhausted window and show when it reopens.
///
/// `Retry-After` is deliberately absent: clients sleep for its full value, and
/// here that is hours. `x-should-retry: false` stops the retry loop instead,
/// which is the honest signal — a spent window does not reopen on a backoff.
fn usage_limit_response(limit: &events::CodexUsageLimit) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("x-should-retry"),
        HeaderValue::from_static("false"),
    );
    headers.insert(
        HeaderName::from_static("anthropic-ratelimit-unified-status"),
        HeaderValue::from_static("rejected"),
    );
    if let Some(resets_at) = limit.resets_at
        && let Ok(value) = HeaderValue::from_str(&resets_at.to_string())
    {
        headers.insert(
            HeaderName::from_static("anthropic-ratelimit-unified-reset"),
            value,
        );
    }
    if let Some(window) = limit.window {
        headers.insert(
            HeaderName::from_static("anthropic-ratelimit-unified-representative-claim"),
            HeaderValue::from_static(window.claim()),
        );
    }

    (
        headers,
        json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            &limit.message,
        ),
    )
        .into_response()
}

fn map_codex_error_to_response(err: &client::CodexError) -> Response {
    if let Some(limit) = err.usage_limit.as_ref() {
        return usage_limit_response(limit);
    }
    let message = codex_error_message(err);
    if is_context_window_overflow(message) {
        return map_codex_failure_to_response(message);
    }
    if err.detail.as_deref() == Some(EMPTY_CODEX_COMPLETION_DETAIL) {
        // The proxy has already spent its own retry budget on this request, so
        // a client retry only multiplies it: Claude Code resends a 503 up to
        // ten times, each one repeating the proxy's full retry loop.
        return (
            [(
                HeaderName::from_static("x-should-retry"),
                HeaderValue::from_static("false"),
            )],
            json_error(StatusCode::SERVICE_UNAVAILABLE, "api_error", &err.message),
        )
            .into_response();
    }

    match err.status {
        401 => json_error(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            err.detail.as_deref().unwrap_or("Authentication failed"),
        ),
        403 => json_error(
            StatusCode::FORBIDDEN,
            "permission_error",
            err.detail.as_deref().unwrap_or("Permission denied"),
        ),
        429 => {
            let response = json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_error",
                &err.message,
            );
            if let Some(retry_after) = err.retry_after.as_deref() {
                ([(http::header::RETRY_AFTER, retry_after)], response).into_response()
            } else {
                response
            }
        }
        status @ (400..=599) => {
            let response = json_error(
                StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
                if status == 529 {
                    "overloaded_error"
                } else {
                    "api_error"
                },
                codex_error_message(err),
            );
            if let Some(retry_after) = err.retry_after.as_deref() {
                ([(http::header::RETRY_AFTER, retry_after)], response).into_response()
            } else {
                response
            }
        }
        _ => json_error(
            StatusCode::BAD_GATEWAY,
            "api_error",
            codex_error_message(err),
        ),
    }
}

fn map_codex_failure_to_response(message: &str) -> Response {
    if is_context_window_overflow(message) {
        crate::gateway::failure_response(
            crate::compat::errors::ProviderFailure::ContextOverflow,
            false,
        )
    } else {
        json_error(StatusCode::BAD_GATEWAY, "api_error", message)
    }
}

fn map_codex_event_failure_to_response(failure: &events::CodexEventFailure) -> Response {
    if is_context_window_overflow(&failure.message) {
        return crate::gateway::failure_response(
            crate::compat::errors::ProviderFailure::ContextOverflow,
            false,
        );
    }
    let status = StatusCode::from_u16(failure.client_status()).unwrap_or(StatusCode::BAD_GATEWAY);
    let response = json_error(status, failure.client_error_type(), &failure.message);
    if let Some(retry_after) = failure.retry_after.as_deref() {
        ([(http::header::RETRY_AFTER, retry_after)], response).into_response()
    } else {
        response
    }
}

fn is_context_window_overflow(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("context window")
        || message.contains("context_length_exceeded")
        || message.contains("context length")
        || message.contains("prompt is too long")
}

fn codex_error_message(err: &client::CodexError) -> &str {
    if err.status == 0 {
        err.message.as_str()
    } else {
        err.detail.as_deref().unwrap_or("Upstream error")
    }
}

// ---------------------------------------------------------------------------
// CLI
