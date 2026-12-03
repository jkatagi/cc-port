use ccport_proxy::{
    CatalogSnapshot, EffortCapabilities, ModelAvailability, ModelEntry, ModelVisibility,
    ProfileRoutingPolicy,
};

use super::argv::ClaudeArgs;
use crate::{
    diagnostic::{CliError, Result},
    profile::ResolvedLaunch,
};

pub(crate) struct ModelPlan {
    pub(crate) main: String,
    pub(crate) small: String,
    pub(crate) subagent: Option<String>,
    pub(crate) fable: String,
    pub(crate) opus: String,
    pub(crate) sonnet: String,
    pub(crate) haiku: String,
    pub(crate) fallback: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) context: Option<u32>,
    pub(crate) compact: Option<u32>,
}

pub(crate) fn resolve(
    policy: &ProfileRoutingPolicy,
    catalog: &CatalogSnapshot,
    options: &ResolvedLaunch,
    args: &ClaudeArgs,
) -> Result<ModelPlan> {
    let resolve = |id: &str| -> Result<&ModelEntry> {
        let usable = |entry: &ModelEntry| {
            policy.allowed.contains(&entry.provider)
                && policy.bindings.get(&entry.provider) == Some(&entry.credential_profile)
                && entry.availability != ModelAvailability::Unavailable
        };
        if id == "auto" {
            return catalog.entries().iter().find(|entry| {
                entry.provider == ccport_proxy::ProviderId::OpenAi
                    && entry.visibility == ModelVisibility::Listed
                    && usable(entry)
            }).ok_or_else(|| CliError::invalid(
                "no_openai_models",
                "No eligible OpenAI model is available. Sign in with ChatGPT and refresh the model list with ccport models --refresh",
            ));
        }
        let entry = catalog.resolve(id).map_err(|_| {
            let has_openai_models = catalog.entries().iter().any(|entry| {
                entry.provider == ccport_proxy::ProviderId::OpenAi
                    && entry.visibility == ModelVisibility::Listed
                    && usable(entry)
            });
            if id.starts_with("openai:") && !has_openai_models {
                CliError::invalid(
                    "no_openai_models",
                    "No cached OpenAI models are available. Sign in with ChatGPT or run 'ccport models --refresh'",
                )
            } else {
                CliError::invalid(
                    "unknown_model",
                    "The selected slot’s model is not in the local catalog",
                )
            }
        })?;
        if !usable(entry) {
            return Err(CliError::invalid(
                "model_not_available",
                "The model is not available on the selected profile’s route",
            ));
        }
        Ok(entry)
    };
    let main = resolve(&options.slots.main)?;
    let small = resolve(&options.slots.small)?;
    let subagent = (options.slots.subagent != "inherit")
        .then(|| resolve(&options.slots.subagent))
        .transpose()?;
    let [fable, opus, sonnet, haiku] = options.slots.named();
    let resolve_named = |(name, model): (&'static str, Option<&str>)| {
        model
            .map(|id| resolve(id).map_err(|error| error.with_safe_detail(name)))
            .transpose()
    };
    let fable = resolve_named(fable)?.unwrap_or(main);
    let opus = resolve_named(opus)?.unwrap_or(main);
    let sonnet = resolve_named(sonnet)?.unwrap_or(subagent.unwrap_or(main));
    let haiku = resolve_named(haiku)?.unwrap_or(small);
    let fallback = args.fallback.as_deref().map(resolve).transpose()?;
    if fallback.is_some_and(|entry| {
        entry.provider != main.provider || entry.credential_profile != main.credential_profile
    }) {
        return Err(CliError::invalid(
            "cross_provider_fallback",
            "A fallback cannot change the provider or credential binding",
        ));
    }
    let selected = [
        Some(main),
        Some(small),
        subagent,
        fallback,
        Some(fable),
        Some(opus),
        Some(sonnet),
        Some(haiku),
    ];
    let effort = options
        .effort
        .as_deref()
        .or((options.mode == crate::profile::LaunchMode::Direct).then_some("high"))
        .filter(|value| *value != "none");
    if let Some(effort) = effort {
        let supports = |entry: &ModelEntry| matches!(&entry.capabilities.effort, EffortCapabilities::Levels { supported, .. } if supported.iter().any(|item| item.id.as_str() == effort));
        if !selected.into_iter().flatten().all(supports) {
            return Err(CliError::invalid(
                "unsupported_effort",
                "This effort level is not supported by the selected slots. Choose compatible models or use --effort none",
            ));
        }
    }
    // Consider every selectable model because the child settings apply to the entire process.
    let active = catalog
        .entries()
        .iter()
        .filter(|entry| {
            entry.visibility == ModelVisibility::Listed
                && entry.availability != ModelAvailability::Unavailable
                && policy.bindings.get(&entry.provider) == Some(&entry.credential_profile)
        })
        .chain(selected.into_iter().flatten());
    let mut context = None;
    let mut compact = None;
    let mut unknown_window = false;
    for entry in active {
        let capabilities = &entry.capabilities;
        let Some(max_context) = capabilities.max_context_tokens.map(|n| n.get()) else {
            unknown_window = true;
            continue;
        };
        let reserve = capabilities
            .max_output_tokens
            .map_or_else(|| max_context.div_ceil(5), |n| n.get());
        let safe_input = max_context
            .checked_sub(reserve)
            .filter(|n| *n > 0)
            .ok_or_else(invalid_window)?;
        let input = capabilities
            .max_input_tokens
            .map_or(safe_input, |n| n.get().min(safe_input));
        let recommended = capabilities
            .auto_compact_window
            .map_or_else(|| max_context.saturating_sub(max_context / 5), |n| n.get())
            .min(input);
        context = Some(context.map_or(max_context, |prior: u32| prior.min(max_context)));
        compact = Some(compact.map_or(recommended, |prior: u32| prior.min(recommended)));
    }
    if unknown_window {
        // Do not fabricate a narrow window (e.g. 128k/100k) when models such as Claude or
        // OpenAI SIWC do not publish an exact context limit; let Claude Code manage the window
        // unless the user sets an explicit override.
        context = None;
        compact = None;
    }
    if let Some(value) = options.context {
        context = Some(match context {
            Some(known) if value > known => return Err(invalid_window()),
            _ => value,
        });
        compact = compact.map(|known| known.min(value));
    }
    if let Some(value) = options.compact {
        let bound = compact.or(context);
        compact = Some(match bound {
            Some(known) if value > known => return Err(invalid_window()),
            _ => value,
        });
    }
    let id = |entry: &ModelEntry| {
        if options.mode == crate::profile::LaunchMode::Direct {
            entry.upstream_id.clone()
        } else {
            entry.public_id.as_str().to_owned()
        }
    };
    Ok(ModelPlan {
        main: id(main),
        small: id(small),
        subagent: subagent.map(id),
        fable: id(fable),
        opus: id(opus),
        sonnet: id(sonnet),
        haiku: id(haiku),
        fallback: fallback.map(id),
        effort: effort.map(str::to_owned),
        context,
        compact,
    })
}

fn invalid_window() -> CliError {
    CliError::invalid(
        "unsafe_context_window",
        "The requested window exceeds the safe limit in the local catalog",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config,
        launch::argv,
        profile::{ConfigMode, LaunchMode},
    };
    use ccport_proxy::{
        EffortLevel, Freshness, ModelCapabilities, ModelLane, ModelSource, PublicModelId,
    };
    use std::{collections::BTreeMap, num::NonZeroU32};

    #[test]
    fn falls_back_to_the_legacy_roles_and_checks_the_named_slots_effort_and_limits() {
        let root = tempfile::tempdir().unwrap();
        let loaded = config::load(&root.path().join("config.toml")).unwrap();
        let profile = loaded.config.get("mixed").unwrap();
        let policy = profile.policy("mixed").unwrap();
        let entries = [
            ("openai:gpt-6.2-sol", 300_000, 40_000, true),
            ("openai:gpt-6-luna", 250_000, 30_000, true),
            ("claude-opus-5-5", 200_000, 32_000, true),
            ("glm:glm-5-turbo", 90_000, 25_000, false),
        ]
        .into_iter()
        .map(|(name, context, max_output, high)| {
            let id = PublicModelId::new(name).unwrap();
            let provider = id.provider();
            ModelEntry {
                public_id: id,
                provider,
                upstream_id: name.split_once(':').map_or(name, |(_, id)| id).to_owned(),
                credential_profile: policy.bindings[&provider].clone(),
                availability: ModelAvailability::Ready,
                lane: ModelLane::Native,
                service_tier: None,
                source: ModelSource::BuiltIn,
                freshness: Freshness::BuiltIn,
                visibility: ModelVisibility::Listed,
                capabilities: ModelCapabilities {
                    max_context_tokens: NonZeroU32::new(context),
                    max_output_tokens: NonZeroU32::new(max_output),
                    effort: if high {
                        EffortCapabilities::Levels {
                            default: None,
                            supported: vec![EffortLevel {
                                id: "high".parse().unwrap(),
                                description: None,
                            }],
                        }
                    } else {
                        EffortCapabilities::Unsupported
                    },
                    ..ModelCapabilities::default()
                },
            }
        })
        .collect();
        let catalog = CatalogSnapshot::new(1, entries, BTreeMap::new()).unwrap();
        let mut options = ResolvedLaunch {
            mode: LaunchMode::Proxy,
            config_mode: ConfigMode::Isolated,
            slots: crate::profile::Slots {
                main: "auto".into(),
                small: "openai:gpt-6-luna".into(),
                ..profile.slots().clone()
            },
            effort: Some("high".to_owned()),
            context: None,
            compact: None,
            share_sessions: None,
        };
        let args = argv::inspect(vec![], root.path(), false).unwrap();
        let plan = resolve(&policy, &catalog, &options, &args).unwrap();
        assert_eq!(plan.main, "openai:gpt-6.2-sol");
        assert_eq!(plan.fable, plan.main);
        assert_eq!(plan.opus, plan.main);
        assert_eq!(plan.sonnet, plan.main);
        assert_eq!(plan.haiku, plan.small);
        assert!(plan.subagent.is_none());
        options.slots.subagent = "claude-opus-5-5".into();
        let plan = resolve(&policy, &catalog, &options, &args).unwrap();
        assert_eq!(plan.sonnet, "claude-opus-5-5");
        options.slots.haiku = Some("glm:glm-5-turbo".into());
        let error = resolve(&policy, &catalog, &options, &args)
            .err()
            .expect("named slot must support high");
        assert_eq!(error.document()["error"]["code"], "unsupported_effort");
        options.effort = Some("none".into());
        let plan = resolve(&policy, &catalog, &options, &args).unwrap();
        assert_eq!(plan.haiku, "glm:glm-5-turbo");
        assert_eq!((plan.context, plan.compact), (Some(90_000), Some(65_000)));
    }

    #[test]
    fn mixed_with_unpublished_windows_does_not_inject_artificial_clamp() {
        let root = tempfile::tempdir().unwrap();
        let loaded = config::load(&root.path().join("config.toml")).unwrap();
        let profile = loaded.config.get("mixed").unwrap();
        let policy = profile.policy("mixed").unwrap();
        let make_entry = |name: &str, max_context: Option<u32>| {
            let id = PublicModelId::new(name).unwrap();
            let provider = id.provider();
            ModelEntry {
                public_id: id,
                provider,
                upstream_id: name.split_once(':').map_or(name, |(_, id)| id).to_owned(),
                credential_profile: policy.bindings[&provider].clone(),
                availability: ModelAvailability::Ready,
                lane: ModelLane::Native,
                service_tier: None,
                source: ModelSource::BuiltIn,
                freshness: Freshness::BuiltIn,
                visibility: ModelVisibility::Listed,
                capabilities: ModelCapabilities {
                    max_context_tokens: max_context.and_then(NonZeroU32::new),
                    ..ModelCapabilities::default()
                },
            }
        };
        let catalog = CatalogSnapshot::new(
            1,
            vec![
                make_entry("claude-opus-5-5", None),
                make_entry("openai:gpt-6.2-sol", None),
                make_entry("glm:glm-5.4", Some(200_000)),
            ],
            BTreeMap::new(),
        )
        .unwrap();
        let mut options = ResolvedLaunch {
            mode: LaunchMode::Proxy,
            config_mode: ConfigMode::Isolated,
            slots: crate::profile::Slots {
                main: "claude-opus-5-5".into(),
                small: "glm:glm-5.4".into(),
                ..profile.slots().clone()
            },
            effort: None,
            context: None,
            compact: None,
            share_sessions: None,
        };
        let args = argv::inspect(vec![], root.path(), false).unwrap();
        let plan = resolve(&policy, &catalog, &options, &args).unwrap();
        assert_eq!((plan.context, plan.compact), (None, None));

        options.context = Some(256_000);
        options.compact = Some(200_000);
        let plan = resolve(&policy, &catalog, &options, &args).unwrap();
        assert_eq!((plan.context, plan.compact), (Some(256_000), Some(200_000)));

        options.compact = Some(300_000);
        assert!(resolve(&policy, &catalog, &options, &args).is_err());
    }
}
