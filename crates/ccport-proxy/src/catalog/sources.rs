use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, SystemTime},
};

use crate::providers::{glm, openai::storage::PersistedModels};
use crate::{
    CatalogSnapshot, CredentialProfileId, Freshness, ModelAvailability, ModelCapabilities,
    ModelEntry, ModelLane, ModelSource, ModelVisibility, ProfileRoutingPolicy, ProviderId,
    ProxyError, PublicModelId,
};

pub(crate) const CLAUDE_MODELS: &[&str] = &[
    "claude-fable-5-1",
    "claude-opus-5-5",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
];

pub(crate) fn build(
    policy: &ProfileRoutingPolicy,
    statuses: &BTreeMap<ProviderId, ModelAvailability>,
    claude_models: Option<&BTreeSet<PublicModelId>>,
    openai: Option<(&crate::OpenAiRegistrationBinding, &PersistedModels)>,
) -> Result<CatalogSnapshot, ProxyError> {
    let mut aliases = policy.aliases.clone();
    let mut entries = Vec::new();
    for (&provider, profile) in &policy.bindings {
        let status = statuses[&provider];
        match provider {
            ProviderId::OpenAi => {
                if let Some((_, cache)) = openai {
                    let age = SystemTime::now()
                        .duration_since(cache.observed_at)
                        .unwrap_or_default();
                    let freshness = if age > Duration::from_secs(24 * 60 * 60) {
                        Freshness::Stale { age }
                    } else {
                        Freshness::Fresh { age }
                    };
                    for row in &cache.models {
                        let id = PublicModelId::new(format!("openai:{}", row.slug))?;
                        entries.push(ModelEntry {
                            public_id: id,
                            provider,
                            upstream_id: row.slug.clone(),
                            credential_profile: profile.clone(),
                            lane: ModelLane::OpenAiResponses,
                            service_tier: None,
                            capabilities: ModelCapabilities::default(),
                            availability: status,
                            source: ModelSource::OpenAiCache,
                            freshness,
                            visibility: ModelVisibility::Listed,
                        });
                    }
                }
            }
            ProviderId::Claude => {
                claude_entries(&mut entries, profile, status, policy, claude_models)?
            }
            ProviderId::Glm => {
                let highspeed = policy
                    .aliases
                    .values()
                    .any(|id| id.as_str() == "glm:glm-5.2-highspeed");
                let models = glm::catalog_entries(profile, status, highspeed)?;
                for entry in &models {
                    if entry.visibility == ModelVisibility::Listed {
                        add_alias(&mut aliases, &entry.upstream_id, entry.public_id.clone())?;
                    }
                }
                entries.extend(models);
            }
        }
    }
    // A configured OpenAI alias cannot extend the server's published model list.
    aliases.retain(|_, id| {
        id.provider() != ProviderId::OpenAi || entries.iter().any(|row| &row.public_id == id)
    });
    let mut snapshot = CatalogSnapshot::new(0, entries, aliases)?;
    if let Some((binding, cache)) = openai {
        let names = cache
            .models
            .iter()
            .map(|row| {
                Ok((
                    PublicModelId::new(format!("openai:{}", row.slug))?,
                    row.display_name.clone(),
                ))
            })
            .collect::<Result<_, ProxyError>>()?;
        snapshot.set_openai_models(binding.clone(), names);
    }
    Ok(snapshot)
}

fn add_alias(
    aliases: &mut BTreeMap<String, PublicModelId>,
    name: &str,
    id: PublicModelId,
) -> Result<(), ProxyError> {
    use std::collections::btree_map::Entry;
    match aliases.entry(name.to_owned()) {
        Entry::Vacant(entry) => {
            entry.insert(id);
        }
        Entry::Occupied(entry) if *entry.get() == id => (),
        Entry::Occupied(_) => {
            return Err(ProxyError::InvalidConfiguration("model_alias_collision"));
        }
    }
    Ok(())
}

fn claude_entries(
    entries: &mut Vec<ModelEntry>,
    profile: &CredentialProfileId,
    status: ModelAvailability,
    policy: &ProfileRoutingPolicy,
    explicit: Option<&BTreeSet<PublicModelId>>,
) -> Result<(), ProxyError> {
    let mut ids = BTreeMap::new();
    if let Some(explicit) = explicit {
        ids.extend(
            explicit
                .iter()
                .cloned()
                .map(|id| (id, ModelSource::Profile)),
        );
    } else {
        for &id in CLAUDE_MODELS {
            ids.insert(PublicModelId::new(id)?, ModelSource::BuiltIn);
        }
    }
    for target in policy
        .aliases
        .values()
        .filter(|id| id.provider() == ProviderId::Claude)
    {
        if explicit.is_some_and(|ids| !ids.contains(target)) {
            return Err(ProxyError::InvalidConfiguration(
                "claude_model_outside_allowlist",
            ));
        }
        ids.entry(target.clone()).or_insert(ModelSource::Profile);
    }
    entries.extend(ids.into_iter().map(|(id, source)| ModelEntry {
        upstream_id: id.to_string(),
        public_id: id,
        provider: ProviderId::Claude,
        credential_profile: profile.clone(),
        lane: ModelLane::Native,
        service_tier: None,
        capabilities: ModelCapabilities::default(),
        availability: status,
        source,
        freshness: Freshness::BuiltIn,
        visibility: ModelVisibility::Listed,
    }));
    Ok(())
}
