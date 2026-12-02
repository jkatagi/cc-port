use std::sync::Arc;

use axum::response::Response;
use http::{HeaderMap, StatusCode};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::ModelEntry;
use crate::anthropic::{MessagesRequest, json_error};
use crate::budget::{CodexBudget, retain_budget};
use crate::catalog::effort::{self, Selection};
use crate::compat::{errors::ProviderFailure, request_checks::RequestChecks};
use crate::gateway::failure_response;
use crate::provider::RequestContext;
use crate::providers::codex::{
    CodexProvider,
    auth::manager::CodexAuthManager,
    chat_completions::{ChatCompletionsBackend, request::translate_selected},
    client::CodexHttpClient,
    native::{CodexNativeBackend, openai_error},
};
use crate::request_identity::ConversationIdentity;

pub(crate) struct CodexDispatch {
    messages: CodexProvider,
    chat: ChatCompletionsBackend,
    native: CodexNativeBackend,
    auth: Arc<CodexAuthManager>,
    budget: Arc<CodexBudget>,
    scope: crate::InstanceId,
    tasks: tokio_util::task::TaskTracker,
}

impl CodexDispatch {
    pub(crate) fn new(
        client: Arc<CodexHttpClient>,
        auth: Arc<CodexAuthManager>,
        budget: Arc<CodexBudget>,
        scope: crate::InstanceId,
    ) -> Self {
        Self {
            messages: CodexProvider::with_client(client.clone()),
            chat: ChatCompletionsBackend::with_client(client.clone()),
            native: CodexNativeBackend::with_client(client),
            auth,
            budget,
            scope,
            tasks: tokio_util::task::TaskTracker::new(),
        }
    }
}

impl CodexDispatch {
    pub(crate) async fn drained(&self) {
        self.tasks.close();
        self.tasks.wait().await;
        let prefix = format!("ccport-{}-", self.scope.as_str());
        use crate::providers::codex::{compaction, continuation, websocket};
        websocket::clear_scope(&prefix);
        continuation::clear_scope(&prefix);
        compaction::clear_scope(&prefix);
    }

    pub(crate) async fn replay_identity(&self) -> Option<[u8; 32]> {
        self.auth.dispatch_scope().await.map(|(digest, _)| digest)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle(
        &self,
        path: &str,
        headers: HeaderMap,
        mut body: Value,
        entry: &ModelEntry,
        cancel: CancellationToken,
        chosen_effort: Selection,
        request_checks: RequestChecks,
        catalog_identity: Option<[u8; 32]>,
    ) -> Response {
        let openai = matches!(path, "/v1/chat/completions" | "/v1/responses");
        let object = body
            .as_object_mut()
            .expect("The router has already validated the request shape");
        if !openai
            && let Some(thread) = object.remove("thread")
            && thread.get("type").and_then(Value::as_str) != Some("create")
        {
            return invalid(
                false,
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "Codex does not support continuing Claude threads",
            );
        }
        if !openai
            && matches!(chosen_effort, Selection::Catalog(_))
            && let Some(output) = object
                .get_mut("output_config")
                .and_then(Value::as_object_mut)
        {
            output.remove("effort");
        }
        let req_id = uuid::Uuid::new_v4().simple().to_string();
        let mut ctx = RequestContext {
            req_id,
            request_checks,
            effort: chosen_effort.clone(),
            session_id: None,
            credential_identity: catalog_identity,
            traffic: None,
            monitor: None,
            cancel: cancel.clone(),
            tasks: self.tasks.clone(),
            budget: None,
        };
        if path == "/v1/messages/count_tokens" {
            return match serde_json::from_value::<MessagesRequest>(body) {
                Ok(req) => self.messages.handle_count_tokens(req, ctx, entry).await,
                Err(_) => invalid(
                    false,
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "Invalid Messages request",
                ),
            };
        }
        let budget = match self.budget.acquire(&cancel).await {
            Ok(budget) => budget,
            Err(()) => return failure_response(ProviderFailure::Overloaded, openai),
        };
        ctx.budget = budget.clone();
        let mut conversation = (!openai)
            .then(|| ConversationIdentity::from_headers(&headers))
            .flatten();
        if let Some(identity) = conversation.as_mut() {
            if let Some((credential, credential_identity)) = self.auth.dispatch_scope().await {
                if catalog_identity.is_some_and(|selected| selected != credential_identity) {
                    return failure_response(ProviderFailure::Authentication, openai);
                }
                ctx.credential_identity = Some(credential_identity);
                let id = match identity {
                    ConversationIdentity::Main(id) | ConversationIdentity::Agent(id, _) => id,
                };
                let mut digest = Sha256::new();
                digest.update(self.scope.as_str());
                digest.update(credential);
                digest.update((entry.public_id.as_str().len() as u64).to_le_bytes());
                digest.update(entry.public_id.as_str());
                digest.update(id.as_bytes());
                *id = format!("ccport-{}-{:x}", self.scope.as_str(), digest.finalize());
                ctx.session_id = Some(id.clone());
            } else {
                conversation = None;
            }
        }
        let response = match path {
            "/v1/messages" => match serde_json::from_value::<MessagesRequest>(body) {
                Ok(req) => {
                    self.messages
                        .handle_messages_with_conversation_identity(req, ctx, conversation, entry)
                        .await
                }
                Err(_) => invalid(
                    false,
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "Invalid Messages request",
                ),
            },
            "/v1/responses" => {
                effort::native_wire(&mut body, &chosen_effort);
                if let Err(failure) = request_checks.fit_serialized(&mut body, 32 * 1024 * 1024) {
                    failure_response(failure, true)
                } else {
                    self.native.handle(body, ctx, entry).await
                }
            }
            "/v1/chat/completions" => match translate_selected(body, entry, &chosen_effort) {
                Ok(mut req) => {
                    match request_checks.fit_serialized(&mut req.upstream, 32 * 1024 * 1024) {
                        Ok(()) => self.chat.handle(req, ctx).await,
                        Err(failure) => failure_response(failure, true),
                    }
                }
                Err(error) => error.response(),
            },
            _ => invalid(
                openai,
                StatusCode::NOT_FOUND,
                "not_found_error",
                "Endpoint not found",
            ),
        };
        let response = match response.status() {
            StatusCode::UNAUTHORIZED => invalid(
                openai,
                StatusCode::UNAUTHORIZED,
                "authentication_error",
                "Check your Codex credentials and reauthenticate if needed",
            ),
            StatusCode::FORBIDDEN => invalid(
                openai,
                StatusCode::FORBIDDEN,
                "permission_error",
                "This operation is not allowed for your Codex account or plan",
            ),
            _ => response,
        };
        retain_budget(response, budget, cancel)
    }
}

pub(crate) fn invalid(
    openai: bool,
    status: StatusCode,
    error_type: &'static str,
    message: &'static str,
) -> Response {
    if openai {
        openai_error(status, error_type, message, None, None)
    } else {
        json_error(status, error_type, message)
    }
}
