use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use super::codex_remote::{RemoteCatalogSnapshot, RemoteModel};
use crate::providers::{
    codex::translate::{
        model_allowlist::{
            ALLOWED_MODELS, MODEL_ALIASES, split_tier_suffix, tier_model_variants,
            uses_responses_lite_with_full_lane,
        },
        model_catalog::CatalogModel,
        request::ServiceTier as WireTier,
    },
    glm,
};
use crate::{
    CatalogSnapshot, CredentialProfileId, EffortCapabilities, EffortLevel, Freshness,
    ModelAvailability, ModelCapabilities, ModelEntry, ModelLane, ModelSource, ModelVisibility,
    ProfileRoutingPolicy, ProviderId, ProxyError, PublicModelId, ServiceTier,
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
    local: Vec<CatalogModel>,
    local_age: Duration,
    full_lane: bool,
    claude_models: Option<&BTreeSet<PublicModelId>>,
    remote: Option<&RemoteCatalogSnapshot>,
) -> Result<CatalogSnapshot, ProxyError> {
    let mut aliases = policy.aliases.clone();
    let mut entries = Vec::new();
    for (&provider, profile) in &policy.bindings {
        let status = statuses[&provider];
        match provider {
            ProviderId::Codex => codex_entries(
                &mut entries,
                &mut aliases,
                profile,
                status,
                full_lane,
                &local,
                local_age,
            )?,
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
    let mut preferred = None;
    if let Some(remote) = remote
        && let Some(profile) = policy.bindings.get(&ProviderId::Codex)
    {
        preferred = apply_remote(
            &mut entries,
            &mut aliases,
            profile,
            statuses[&ProviderId::Codex],
            remote,
        )?;
    }
    let mut snapshot = CatalogSnapshot::new(0, entries, aliases)?;
    if let Some(preferred) = preferred {
        snapshot.set_codex_default(&preferred);
    }
    Ok(snapshot)
}

fn apply_remote(
    entries: &mut Vec<ModelEntry>,
    aliases: &mut BTreeMap<String, PublicModelId>,
    profile: &CredentialProfileId,
    availability: ModelAvailability,
    remote: &RemoteCatalogSnapshot,
) -> Result<Option<PublicModelId>, ProxyError> {
    let indexed: BTreeMap<_, _> = remote
        .models
        .iter()
        .map(|row| (row.slug.as_str(), row))
        .collect();
    let mut covered = BTreeSet::new();
    for entry in entries
        .iter_mut()
        .filter(|entry| entry.provider == ProviderId::Codex)
    {
        if let Some(row) = indexed.get(entry.upstream_id.as_str()) {
            covered.insert(row.slug.as_str());
            annotate_remote(entry, row, remote);
        }
    }
    for row in remote
        .models
        .iter()
        .filter(|row| !covered.contains(row.slug.as_str()))
    {
        let id = PublicModelId::new(format!("codex:{}", row.slug))?;
        let mut entry = codex_entry(
            id.clone(),
            &row.slug,
            profile,
            availability,
            None,
            row.lane == ModelLane::CodexResponsesLite,
            None,
        );
        annotate_remote(&mut entry, row, remote);
        if row.visibility == ModelVisibility::Listed && !aliases.contains_key(&row.slug) {
            add_alias(aliases, &row.slug, id)?;
        }
        entries.push(entry);
    }
    let hidden = entries
        .iter()
        .filter(|entry| entry.visibility == ModelVisibility::Hidden)
        .map(|entry| &entry.public_id)
        .collect::<BTreeSet<_>>();
    aliases.retain(|_, id| !hidden.contains(id));
    remote
        .models
        .iter()
        .filter(|row| row.visibility == ModelVisibility::Listed)
        .min_by_key(|row| (row.priority, row.slug.as_str()))
        .map(|row| PublicModelId::new(format!("codex:{}", row.slug)))
        .transpose()
}

fn annotate_remote(entry: &mut ModelEntry, row: &RemoteModel, remote: &RemoteCatalogSnapshot) {
    entry.source = remote.source;
    entry.freshness = remote.freshness;
    entry.visibility = row.visibility;
    entry.lane = row.lane;
    if let Some(levels) = &row.supported_efforts {
        entry.capabilities.effort = if levels.is_empty() {
            EffortCapabilities::Unsupported
        } else {
            EffortCapabilities::Levels {
                default: row.default_effort.clone(),
                supported: levels
                    .iter()
                    .map(|item| EffortLevel {
                        id: item.id.clone(),
                        description: item.description.clone(),
                    })
                    .collect(),
            }
        };
    }
    entry.capabilities.max_context_tokens = row
        .context_window
        .or(row.max_context_window)
        .or(entry.capabilities.max_context_tokens);
    entry.capabilities.auto_compact_window = row
        .auto_compact_window
        .or(entry.capabilities.auto_compact_window);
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

#[allow(clippy::too_many_arguments)]
fn codex_entries(
    entries: &mut Vec<ModelEntry>,
    aliases: &mut BTreeMap<String, PublicModelId>,
    profile: &CredentialProfileId,
    status: ModelAvailability,
    full_lane: bool,
    local: &[CatalogModel],
    age: Duration,
) -> Result<(), ProxyError> {
    for &slug in ALLOWED_MODELS {
        for name in std::iter::once(slug.to_owned()).chain(tier_model_variants(slug)) {
            let id = PublicModelId::new(format!("codex:{name}"))?;
            add_alias(aliases, &name, id.clone())?;
            let tier = match split_tier_suffix(&name) {
                Some((_, WireTier::Priority)) => Some(ServiceTier::Priority),
                Some((_, WireTier::Ultrafast)) => Some(ServiceTier::Ultrafast),
                Some(_) => Some(ServiceTier::Standard),
                _ => None,
            };
            entries.push(codex_entry(
                id,
                slug,
                profile,
                status,
                tier,
                uses_responses_lite_with_full_lane(slug, full_lane),
                None,
            ));
        }
    }
    for item in local
        .iter()
        .filter(|item| item.supported_in_api && !ALLOWED_MODELS.contains(&item.slug.as_str()))
    {
        // The local file does not prove availability or change the fixed baseline behavior.
        let id = PublicModelId::new(format!("codex:{}", item.slug))?;
        let mut entry = codex_entry(
            id.clone(),
            &item.slug,
            profile,
            status,
            None,
            item.use_responses_lite,
            Some(age),
        );
        if item.listed {
            add_alias(aliases, &item.slug, id)?;
        } else {
            entry.visibility = ModelVisibility::Hidden;
        }
        entries.push(entry);
    }
    for &(alias, target) in MODEL_ALIASES {
        if !alias.starts_with("claude-") {
            aliases
                .entry(alias.to_owned())
                .or_insert(PublicModelId::new(format!("codex:{target}"))?);
        }
    }
    Ok(())
}

fn codex_entry(
    id: PublicModelId,
    slug: &str,
    profile: &CredentialProfileId,
    availability: ModelAvailability,
    tier: Option<ServiceTier>,
    lite: bool,
    local_age: Option<Duration>,
) -> ModelEntry {
    let (source, freshness) = local_age.map_or((ModelSource::BuiltIn, Freshness::BuiltIn), |age| {
        // Age captured when the update time was read; it does not affect behavior.
        (ModelSource::CodexLocal, Freshness::Fresh { age })
    });
    ModelEntry {
        public_id: id,
        provider: ProviderId::Codex,
        upstream_id: slug.to_owned(),
        credential_profile: profile.clone(),
        lane: if lite {
            ModelLane::CodexResponsesLite
        } else {
            ModelLane::CodexResponsesFull
        },
        service_tier: tier,
        capabilities: ModelCapabilities::default(),
        availability,
        source,
        freshness,
        visibility: ModelVisibility::Listed,
    }
}
