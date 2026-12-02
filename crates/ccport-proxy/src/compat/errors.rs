use std::time::Duration;

use serde_json::{Value, json};

/// Classifies upstream failures without retaining request bodies.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ProviderFailure {
    InboundTooLarge,
    OutboundTooLarge,
    ContextOverflow,
    InvalidRequest,
    UnknownModel,
    Authentication,
    Permission,
    PlanUnavailable,
    RateLimited { retry_after: Option<Duration> },
    Overloaded,
    Timeout,
    UpstreamTransport,
    ProtocolViolation,
    UpstreamUnavailable,
    UnsupportedCapability,
    Siwc(SiwcFailure),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HttpFailureMapping {
    pub status: u16,
    pub error_type: &'static str,
    pub code: &'static str,
    pub message: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SiwcFailure {
    UsageLimit,
    UsageUnavailable,
    UserUnavailable,
    UserNotEligible,
    UnsupportedCapability,
    RouteNotSupported,
    InvalidUser,
    ScopeNotAuthorized,
    InvalidAuthorizationContext,
}

impl SiwcFailure {
    pub(crate) fn from_code(code: &str) -> Option<Self> {
        Some(match code {
            "subscription_sharing_usage_limit_exceeded" => Self::UsageLimit,
            "subscription_sharing_usage_unavailable" => Self::UsageUnavailable,
            "subscription_sharing_user_unavailable" => Self::UserUnavailable,
            "subscription_sharing_user_not_eligible" => Self::UserNotEligible,
            "subscription_sharing_unsupported_capability" => Self::UnsupportedCapability,
            "subscription_sharing_route_not_supported" => Self::RouteNotSupported,
            "subscription_sharing_invalid_user" => Self::InvalidUser,
            "chatpass_v2_scope_not_authorized" => Self::ScopeNotAuthorized,
            "chatpass_v2_invalid_authorization_context" => Self::InvalidAuthorizationContext,
            _ => return None,
        })
    }

    pub(crate) fn mapping(self) -> HttpFailureMapping {
        match self {
            Self::UsageLimit => map(
                429,
                "rate_limit_error",
                "subscription_sharing_usage_limit_exceeded",
                "ChatGPT plan usage limit reached. See https://chatgpt.com/settings/usage.",
            ),
            Self::UsageUnavailable => map(
                503,
                "api_error",
                "subscription_sharing_usage_unavailable",
                "ChatGPT plan usage is temporarily unavailable.",
            ),
            Self::UserUnavailable => map(
                503,
                "api_error",
                "subscription_sharing_user_unavailable",
                "The ChatGPT subscriber is temporarily unavailable.",
            ),
            Self::UserNotEligible => map(
                403,
                "permission_error",
                "subscription_sharing_user_not_eligible",
                "This ChatGPT plan is not eligible for Sign in with ChatGPT.",
            ),
            Self::UnsupportedCapability => map(
                400,
                "invalid_request_error",
                "subscription_sharing_unsupported_capability",
                "This capability is unavailable with Sign in with ChatGPT.",
            ),
            Self::RouteNotSupported => map(
                403,
                "permission_error",
                "subscription_sharing_route_not_supported",
                "This API route is unavailable with Sign in with ChatGPT.",
            ),
            Self::InvalidUser => map(
                401,
                "authentication_error",
                "subscription_sharing_invalid_user",
                "The ChatGPT subscriber could not be verified.",
            ),
            Self::ScopeNotAuthorized => map(
                403,
                "permission_error",
                "chatpass_v2_scope_not_authorized",
                "Sign in with ChatGPT did not grant the required permissions.",
            ),
            Self::InvalidAuthorizationContext => map(
                403,
                "permission_error",
                "chatpass_v2_invalid_authorization_context",
                "Sign in with ChatGPT did not grant this authorization context.",
            ),
        }
    }
}

/// Maps an HTTP status to a safe failure category without inspecting the body.
pub fn classify_http_status(status: u16) -> ProviderFailure {
    match status {
        400 => ProviderFailure::InvalidRequest,
        401 => ProviderFailure::Authentication,
        402 => ProviderFailure::PlanUnavailable,
        403 => ProviderFailure::Permission,
        404 => ProviderFailure::UnknownModel,
        413 => ProviderFailure::InboundTooLarge,
        429 => ProviderFailure::RateLimited { retry_after: None },
        408 | 504 => ProviderFailure::Timeout,
        502 => ProviderFailure::UpstreamTransport,
        503 => ProviderFailure::UpstreamUnavailable,
        500 | 529 | 505..=599 => ProviderFailure::Overloaded,
        501 => ProviderFailure::ProtocolViolation,
        _ => ProviderFailure::ProtocolViolation,
    }
}

impl ProviderFailure {
    pub fn http_mapping(&self) -> HttpFailureMapping {
        use ProviderFailure as F;
        match self {
            F::InboundTooLarge => map(
                413,
                "request_too_large",
                "request_too_large",
                "Request body is too large.",
            ),
            F::OutboundTooLarge => map(
                413,
                "request_too_large",
                "request_too_large",
                "Request body is too large.",
            ),
            F::ContextOverflow => map(
                400,
                "invalid_request_error",
                "context_overflow",
                "prompt is too long",
            ),
            F::InvalidRequest => map(
                400,
                "invalid_request_error",
                "invalid_request",
                "Invalid request.",
            ),
            F::UnknownModel => map(
                404,
                "not_found_error",
                "model_not_found",
                "The requested model was not found.",
            ),
            F::Authentication => map(
                401,
                "authentication_error",
                "authentication_error",
                "Authentication failed.",
            ),
            F::Permission => map(
                403,
                "permission_error",
                "permission_error",
                "Permission denied.",
            ),
            F::PlanUnavailable => map(
                403,
                "permission_error",
                "plan_unavailable",
                "The requested capability is unavailable for this plan.",
            ),
            F::RateLimited { .. } => map(
                429,
                "rate_limit_error",
                "rate_limit_error",
                "Rate limit exceeded.",
            ),
            F::Overloaded => map(
                529,
                "overloaded_error",
                "overloaded_error",
                "The provider is temporarily overloaded.",
            ),
            F::Timeout => map(
                504,
                "api_error",
                "timeout",
                "The provider request timed out.",
            ),
            F::UpstreamTransport => map(
                502,
                "api_error",
                "upstream_transport",
                "The provider connection failed.",
            ),
            F::ProtocolViolation => map(
                502,
                "api_error",
                "upstream_protocol",
                "The provider returned an invalid response.",
            ),
            F::UpstreamUnavailable => map(
                503,
                "api_error",
                "upstream_unavailable",
                "The provider is unavailable.",
            ),
            F::UnsupportedCapability => map(
                400,
                "invalid_request_error",
                "unsupported_capability",
                "The requested capability is unsupported.",
            ),
            F::Siwc(issue) => issue.mapping(),
        }
    }

    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::Siwc(SiwcFailure::UsageUnavailable | SiwcFailure::UserUnavailable)
                | Self::RateLimited { .. }
                | Self::Overloaded
                | Self::Timeout
                | Self::UpstreamTransport
                | Self::UpstreamUnavailable
        )
    }

    /// Builds a safe Anthropic Messages API error JSON body.
    pub fn anthropic_error(&self) -> Value {
        let mapping = self.http_mapping();
        json!({
            "type": "error",
            "error": {
                "type": mapping.error_type,
                "message": mapping.message,
                "code": mapping.code,
            }
        })
    }

    /// Creates an Anthropic SSE error event without embedding input values.
    pub fn anthropic_error_sse(&self) -> Vec<u8> {
        let data = self.anthropic_error().to_string();
        format!("event: error\ndata: {data}\n\n").into_bytes()
    }
}

fn map(
    status: u16,
    error_type: &'static str,
    code: &'static str,
    message: &'static str,
) -> HttpFailureMapping {
    HttpFailureMapping {
        status,
        error_type,
        code,
        message,
    }
}

/// Maps common Anthropic error codes to safe internal categories.
pub fn classify_anthropic_error(
    error_type: Option<&str>,
    code: Option<&str>,
    message: Option<&str>,
) -> ProviderFailure {
    if let Some(issue) = code.and_then(SiwcFailure::from_code) {
        return ProviderFailure::Siwc(issue);
    }
    let token = code.or(error_type).unwrap_or("").to_ascii_lowercase();
    let text = message.unwrap_or("").to_ascii_lowercase();
    if token.contains("request_too_large") || token.contains("payload_too_large") {
        ProviderFailure::InboundTooLarge
    } else if token.contains("context")
        || token.contains("prompt_too_long")
        || text.contains("prompt is too long")
        || text.contains("context length")
    {
        ProviderFailure::ContextOverflow
    } else if token.contains("billing")
        || token.contains("quota")
        || token == "plan_unavailable"
        || token == "1311"
    {
        ProviderFailure::PlanUnavailable
    } else if token.contains("rate_limit") || token.contains("rate limit") {
        ProviderFailure::RateLimited { retry_after: None }
    } else if token.contains("overload") || token.contains("overloaded") {
        ProviderFailure::Overloaded
    } else if token.contains("authentication") || token.contains("unauthorized") {
        ProviderFailure::Authentication
    } else if token.contains("permission") || token.contains("forbidden") {
        ProviderFailure::Permission
    } else if token.contains("not_found") || token.contains("model_not_found") {
        ProviderFailure::UnknownModel
    } else if text.contains("prompt is too long") || text.contains("context length") {
        ProviderFailure::ContextOverflow
    } else {
        ProviderFailure::UpstreamUnavailable
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_size_and_context_sentinel_are_distinct() {
        assert_eq!(ProviderFailure::InboundTooLarge.http_mapping().status, 413);
        let context = ProviderFailure::ContextOverflow.http_mapping();
        assert_eq!(context.status, 400);
        assert_eq!(context.message, "prompt is too long");
        assert_eq!(classify_http_status(413), ProviderFailure::InboundTooLarge);
    }

    #[test]
    fn terminal_failures_do_not_trip_breakers() {
        assert!(!ProviderFailure::InvalidRequest.is_transient());
        assert!(!ProviderFailure::Authentication.is_transient());
        assert!(ProviderFailure::UpstreamUnavailable.is_transient());
    }

    #[test]
    fn error_payload_does_not_copy_upstream_message() {
        let failure =
            classify_anthropic_error(Some("invalid_request_error"), None, Some("private prompt"));
        assert!(
            !failure
                .anthropic_error()
                .to_string()
                .contains("private prompt")
        );
    }
}
