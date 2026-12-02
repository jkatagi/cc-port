use serde_json::Value;

use crate::{ImagePruning, ModelEntry, ProfileRoutingPolicy, RoutingMode};

use super::{
    compaction::{ContextBudget, preflight_adapted_request},
    errors::ProviderFailure,
    media::prune_old_images_to_fit,
};

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RequestChecks {
    window: Option<u64>,
    max_input: Option<u64>,
    max_output: Option<u64>,
    prune_images: bool,
}

impl RequestChecks {
    pub(crate) fn new(model: &ModelEntry, policy: &ProfileRoutingPolicy) -> Self {
        let context_enabled = policy.mode == RoutingMode::Mixed;
        let bound = |value: Option<std::num::NonZeroU32>| {
            value
                .filter(|_| context_enabled)
                .map(|v| u64::from(v.get()))
        };
        Self {
            window: bound(model.capabilities.max_context_tokens),
            max_input: bound(model.capabilities.max_input_tokens),
            max_output: bound(model.capabilities.max_output_tokens),
            prune_images: policy.images == ImagePruning::OldImagesToFit,
        }
    }

    pub(crate) fn needs_context(&self) -> bool {
        self.window.is_some() || self.max_input.is_some()
    }
    pub(crate) fn wants_pruning(&self) -> bool {
        self.prune_images
    }

    pub(crate) fn context(
        &self,
        input: u64,
        requested_output: Option<u64>,
    ) -> Result<(), ProviderFailure> {
        if self.max_input.is_some_and(|limit| input > limit) {
            return Err(ProviderFailure::ContextOverflow);
        }
        if let Some(context_window) = self.window {
            let max_output_tokens = match (requested_output, self.max_output) {
                (Some(requested), Some(max)) => requested.min(max),
                (Some(requested), None) => requested,
                (None, Some(max)) => max,
                (None, None) => 0,
            };
            preflight_adapted_request(
                input,
                ContextBudget {
                    context_window,
                    max_output_tokens,
                    reserve_tokens: 0,
                },
            )
            .map_err(|_| ProviderFailure::ContextOverflow)?;
        }
        Ok(())
    }

    pub(crate) fn fit_serialized(
        &self,
        body: &mut Value,
        budget: usize,
    ) -> Result<(), ProviderFailure> {
        let wire_size = |value: &Value| serde_json::to_vec(value).map(|bytes| bytes.len());
        if wire_size(body).map_err(|_| ProviderFailure::InvalidRequest)? <= budget {
            return Ok(());
        }
        if !self.prune_images {
            return Err(ProviderFailure::OutboundTooLarge);
        }
        prune_old_images_to_fit(body, budget, wire_size)
            .map_err(|_| ProviderFailure::OutboundTooLarge)?;
        Ok(())
    }
}

pub(crate) fn estimate_json(body: &Value) -> u64 {
    let Ok(body) = serde_json::to_string(body) else {
        return u64::MAX;
    };
    // This is an estimate, not an exact token count; it includes adapted system text and tool schemas.
    tiktoken_rs::o200k_base_singleton()
        .encode_ordinary(&body)
        .len() as u64
}

/// Do not forward attachment file IDs to another upstream without proof of the issuing account.
pub(crate) fn has_unverified_file(body: &Value) -> bool {
    fn walk(value: &Value) -> bool {
        match value {
            Value::Array(items) => items.iter().any(walk),
            Value::Object(object) => {
                let kind = object.get("type").and_then(Value::as_str);
                if kind == Some("input_file") && object.contains_key("file_id") {
                    return true;
                }
                if kind == Some("document")
                    && object.get("source").is_some_and(|source| {
                        source.get("type").and_then(Value::as_str) == Some("file")
                            || source.get("file_id").is_some()
                    })
                {
                    return true;
                }
                object.get("content").is_some_and(walk)
            }
            _ => false,
        }
    }
    ["messages", "input", "system"]
        .iter()
        .any(|field| body.get(field).is_some_and(walk))
}
