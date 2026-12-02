#[path = "catalog/codex_remote.rs"]
pub(crate) mod codex_remote;
#[path = "catalog/effort.rs"]
pub(crate) mod effort;
#[path = "catalog/sources.rs"]
pub(crate) mod sources;
#[path = "catalog/wire.rs"]
pub(crate) mod wire;

use std::{collections::BTreeMap, num::NonZeroU32, time::Duration};

use thiserror::Error;

use crate::{CredentialProfileId, EffortId, ProviderId, ProxyError, PublicModelId};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ModelLane {
    Native,
    CodexResponsesLite,
    CodexResponsesFull,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ServiceTier {
    Standard,
    Priority,
    Ultrafast,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CapabilitySupport {
    #[default]
    Unknown,
    Unsupported,
    Supported,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MediaCapabilities {
    pub images: CapabilitySupport,
    pub documents: CapabilitySupport,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EffortLevel {
    pub id: EffortId,
    pub description: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum EffortCapabilities {
    #[default]
    Unknown,
    Unsupported,
    Levels {
        default: Option<EffortId>,
        supported: Vec<EffortLevel>,
    },
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModelCapabilities {
    pub effort: EffortCapabilities,
    pub max_context_tokens: Option<NonZeroU32>,
    pub max_input_tokens: Option<NonZeroU32>,
    pub max_output_tokens: Option<NonZeroU32>,
    pub auto_compact_window: Option<NonZeroU32>,
    pub media: MediaCapabilities,
    pub native_count_tokens: CapabilitySupport,
    pub artifact_tools: CapabilitySupport,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ModelAvailability {
    Ready,
    NeedsCredential,
    PlanNotVerified,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ModelSource {
    BuiltIn,
    Profile,
    CodexLocal,
    CodexRemote,
    GlmCapabilityTable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Freshness {
    BuiltIn,
    Fresh { age: Duration },
    Stale { age: Duration },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelVisibility {
    Listed,
    Hidden,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelEntry {
    pub public_id: PublicModelId,
    pub provider: ProviderId,
    pub upstream_id: String,
    pub credential_profile: CredentialProfileId,
    pub lane: ModelLane,
    pub service_tier: Option<ServiceTier>,
    pub capabilities: ModelCapabilities,
    pub availability: ModelAvailability,
    pub source: ModelSource,
    pub freshness: Freshness,
    pub visibility: ModelVisibility,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum ResolveError {
    #[error("The requested model is not available in the catalog.")]
    UnknownModel,
    #[error("The requested model is not allowed by the profile.")]
    ProviderNotAllowed,
}

pub trait ModelResolver {
    fn generation(&self) -> u64;
    fn entries(&self) -> &[ModelEntry];
    fn resolve(&self, requested: &str) -> Result<&ModelEntry, ResolveError>;
}

#[derive(Clone)]
pub struct CatalogSnapshot {
    generation: u64,
    codex_identity: Option<[u8; 32]>,
    entries: Vec<ModelEntry>,
    routes: BTreeMap<String, usize>,
}

impl std::fmt::Debug for CatalogSnapshot {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.debug_struct("CatalogSnapshot")
            .field("generation", &self.generation)
            .field("entries", &self.entries)
            .finish_non_exhaustive()
    }
}

impl CatalogSnapshot {
    /// Pure constructor used by both test fixtures and the production catalog.
    pub fn new(
        generation: u64,
        mut entries: Vec<ModelEntry>,
        aliases: BTreeMap<String, PublicModelId>,
    ) -> Result<Self, ProxyError> {
        entries.sort_unstable_by(|a, b| a.public_id.cmp(&b.public_id));
        let mut positions = BTreeMap::new();
        let mut routes = BTreeMap::new();
        for (index, entry) in entries.iter().enumerate() {
            if entry.public_id.provider() != entry.provider {
                return Err(ProxyError::InvalidConfiguration("model_provider_mismatch"));
            }
            if !crate::ids::model_slug(&entry.upstream_id) {
                return Err(ProxyError::InvalidConfiguration(
                    "invalid_upstream_model_id",
                ));
            }
            if entry.provider == ProviderId::Claude && entry.upstream_id != entry.public_id.as_str()
            {
                return Err(ProxyError::InvalidConfiguration("claude_model_rewrite"));
            }
            if positions.insert(&entry.public_id, index).is_some() {
                return Err(ProxyError::InvalidConfiguration("duplicate_model"));
            }
            if entry.visibility == ModelVisibility::Listed {
                routes.insert(entry.public_id.to_string(), index);
            }
        }
        for (alias, target) in aliases {
            crate::routing::validate_alias(&alias, &target)?;
            let index = positions
                .get(&target)
                .ok_or(ProxyError::InvalidConfiguration("unknown_alias_target"))?;
            if entries[*index].visibility == ModelVisibility::Hidden {
                return Err(ProxyError::InvalidConfiguration("hidden_model_alias"));
            }
            if routes.insert(alias, *index).is_some() {
                return Err(ProxyError::InvalidConfiguration("model_alias_collision"));
            }
        }
        for (role, candidates) in [
            ("@codex/default", ["codex:gpt-6.2-sol", "codex:gpt-6-sol"]),
            ("@codex/fast", ["codex:gpt-6-luna", "codex:gpt-5.6-luna"]),
            ("@glm/main", ["glm:glm-5.4", "glm:glm-5.3"]),
            ("@glm/subagent", ["glm:glm-5.3", "glm:glm-5.4"]),
            ("@glm/small", ["glm:glm-5-turbo", "glm:glm-4.7"]),
        ] {
            if let Some(index) = candidates
                .iter()
                .find_map(|candidate| routes.get(*candidate).copied())
            {
                routes.insert(role.to_owned(), index);
            }
        }
        for (role, alias, family) in [
            ("@claude/main", "opus", "opus"),
            ("@claude/default", "opus", "opus"),
            ("@claude/subagent", "sonnet", "sonnet"),
            ("@claude/small", "haiku", "haiku"),
        ] {
            let prefix = format!("claude-{family}-");
            let index = entries.iter().rposition(|entry| {
                entry.provider == ProviderId::Claude
                    && entry.visibility == ModelVisibility::Listed
                    && entry.upstream_id.starts_with(&prefix)
            });
            if let Some(index) = index {
                routes.insert(role.to_owned(), index);
                routes.entry(alias.to_owned()).or_insert(index);
            }
        }
        Ok(Self {
            generation,
            codex_identity: None,
            entries,
            routes,
        })
    }

    pub(crate) fn same_contents(&self, other: &Self) -> bool {
        self.codex_identity == other.codex_identity
            && self.routes == other.routes
            && self.entries.len() == other.entries.len()
            && self.entries.iter().zip(&other.entries).all(|(old, new)| {
                if old == new {
                    return true;
                }
                // An age increase alone does not change the routing generation.
                std::mem::discriminant(&old.freshness) == std::mem::discriminant(&new.freshness)
                    && {
                        let mut entry = old.clone();
                        entry.freshness = new.freshness;
                        entry == *new
                    }
            })
    }

    pub(crate) fn set_codex_identity(&mut self, identity: [u8; 32]) {
        self.codex_identity = Some(identity);
    }

    pub(crate) fn codex_identity(&self) -> Option<[u8; 32]> {
        self.codex_identity
    }

    pub(crate) fn set_codex_default(&mut self, id: &PublicModelId) {
        if id.provider() == ProviderId::Codex
            && let Some(index) = self.routes.get(id.as_str()).copied()
        {
            self.routes.insert("@codex/default".to_owned(), index);
        }
    }

    pub(crate) fn set_generation(&mut self, generation: u64) {
        self.generation = generation;
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn entries(&self) -> &[ModelEntry] {
        &self.entries
    }

    pub fn resolve(&self, requested: &str) -> Result<&ModelEntry, ResolveError> {
        self.routes
            .get(requested)
            .map(|&index| &self.entries[index])
            .ok_or(ResolveError::UnknownModel)
    }
}

impl ModelResolver for CatalogSnapshot {
    fn generation(&self) -> u64 {
        self.generation()
    }

    fn entries(&self) -> &[ModelEntry] {
        self.entries()
    }

    fn resolve(&self, requested: &str) -> Result<&ModelEntry, ResolveError> {
        self.resolve(requested)
    }
}
