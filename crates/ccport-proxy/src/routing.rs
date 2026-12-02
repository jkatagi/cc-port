use std::collections::{BTreeMap, BTreeSet};

use crate::{CredentialProfileId, ProfileName, ProviderId, ProxyError, PublicModelId};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RoutingMode {
    Single(ProviderId),
    Mixed,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReasoningPortability {
    #[default]
    Off,
    VerifiedProviderSummary,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ImagePruning {
    #[default]
    Off,
    OldImagesToFit,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProfileRoutingPolicy {
    pub name: ProfileName,
    pub mode: RoutingMode,
    pub allowed: BTreeSet<ProviderId>,
    pub bindings: BTreeMap<ProviderId, CredentialProfileId>,
    pub aliases: BTreeMap<String, PublicModelId>,
    pub reasoning: ReasoningPortability,
    pub images: ImagePruning,
    pub openai_surface: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolveOptions {
    pub routing: ProfileRoutingPolicy,
}

impl ProfileRoutingPolicy {
    pub fn validate(&self) -> Result<(), ProxyError> {
        let allowed = &self.allowed;
        match self.mode {
            RoutingMode::Single(provider) if allowed.len() != 1 || !allowed.contains(&provider) => {
                return Err(ProxyError::InvalidConfiguration("invalid_single_policy"));
            }
            RoutingMode::Mixed if allowed.len() < 2 => {
                return Err(ProxyError::InvalidConfiguration("invalid_mixed_policy"));
            }
            _ => {}
        }
        if self.bindings.len() != allowed.len()
            || self.bindings.keys().any(|p| !allowed.contains(p))
        {
            return Err(ProxyError::InvalidConfiguration(
                "provider_binding_mismatch",
            ));
        }
        if self.openai_surface && self.mode != RoutingMode::Single(ProviderId::Codex) {
            return Err(ProxyError::InvalidConfiguration(
                "openai_requires_codex_only",
            ));
        }
        if self.reasoning != ReasoningPortability::Off && self.mode != RoutingMode::Mixed {
            return Err(ProxyError::InvalidConfiguration(
                "portability_requires_mixed",
            ));
        }
        if self.images != ImagePruning::Off && self.mode == RoutingMode::Single(ProviderId::Claude)
        {
            return Err(ProxyError::InvalidConfiguration(
                "pruning_requires_translation",
            ));
        }
        for (alias, model) in &self.aliases {
            validate_alias(alias, model)?;
            if !allowed.contains(&model.provider()) {
                return Err(ProxyError::InvalidConfiguration(
                    "alias_provider_not_allowed",
                ));
            }
        }
        Ok(())
    }
}

pub(crate) fn validate_alias(alias: &str, target: &PublicModelId) -> Result<(), ProxyError> {
    if !crate::ids::model_slug(alias)
        || alias.starts_with("claude-")
        || matches!(alias, "inherit" | "default")
    {
        return Err(ProxyError::InvalidConfiguration("invalid_model_alias"));
    }
    if (alias.starts_with("gpt-") && target.provider() != ProviderId::Codex)
        || (alias.starts_with("glm-") && target.provider() != ProviderId::Glm)
    {
        return Err(ProxyError::InvalidConfiguration("alias_provider_mismatch"));
    }
    Ok(())
}
