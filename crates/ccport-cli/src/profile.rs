use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use ccport_proxy::{
    CredentialBinding, CredentialProfileId, CredentialSource, ImagePruning, OwnedBackend,
    ProfileName, ProfileRoutingPolicy, ProviderId, ProxyRuntime, PublicModelId,
    ReasoningPortability, RoutingMode, RuntimeConfig, SecretString, StatePaths,
};
use serde::{Deserialize, Serialize};

use crate::{
    config::{self, Config},
    diagnostic::{CliError, Result},
    dispatch::{Launch, RESERVED},
    platform::{Environment, Paths},
};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, Eq, PartialEq, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ConfigMode {
    #[default]
    Isolated,
    Ephemeral,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum LaunchMode {
    #[default]
    Proxy,
    Direct,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Source {
    Auto,
    Keychain,
    File,
    Env,
    CodexCli,
    Opencode,
    ClaudeCli,
}

impl Source {
    pub(crate) fn compatible(self, provider: ProviderId) -> bool {
        match self {
            Self::Auto | Self::Keychain | Self::File => {
                matches!(provider, ProviderId::Codex | ProviderId::Glm)
            }
            Self::Env | Self::Opencode => provider == ProviderId::Glm,
            Self::CodexCli => provider == ProviderId::Codex,
            Self::ClaudeCli => provider == ProviderId::Claude,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Credential {
    provider: String,
    source: Source,
    auth_file: Option<PathBuf>,
    env_var: Option<String>,
}

impl Credential {
    pub(crate) fn validate(&self) -> Result<()> {
        let provider = parse_provider(&self.provider)?;
        if !self.source.compatible(provider)
            || (self.auth_file.is_some()
                && !matches!(self.source, Source::CodexCli | Source::Opencode))
            || self
                .auth_file
                .as_ref()
                .is_some_and(|path| path.as_os_str().is_empty())
            || (self.env_var.is_some() && self.source != Source::Env)
            || self
                .env_var
                .as_deref()
                .is_some_and(|name| !valid_glm_env(name))
        {
            return Err(CliError::invalid(
                "invalid_credential_source",
                "The credential method does not match the provider",
            ));
        }
        Ok(())
    }

    fn binding(
        &self,
        id: CredentialProfileId,
        provider: ProviderId,
        override_source: Option<Source>,
        paths: &Paths,
        env: &Environment,
    ) -> Result<CredentialBinding> {
        let source = override_source.unwrap_or(self.source);
        if !source.compatible(provider) {
            return Err(CliError::invalid(
                "invalid_credential_source",
                "This credential source is not supported by the selected provider",
            ));
        }
        let auth_file = |default: PathBuf| {
            self.auth_file
                .as_ref()
                .filter(|_| source == self.source)
                .map_or(default, |p| config::file_path(p, &paths.home, &paths.cwd))
        };
        let resolved = match source {
            // Unsigned rebuilds can trigger repeated Keychain prompts.
            // Use the file store by default on every OS and require explicit Keychain selection.
            Source::Auto | Source::File => CredentialSource::Owned {
                backend: OwnedBackend::File,
            },
            Source::Keychain => CredentialSource::Owned {
                backend: OwnedBackend::Keychain,
            },
            Source::Env => {
                let name = self
                    .env_var
                    .as_deref()
                    .filter(|_| source == self.source)
                    .unwrap_or("CCPORT_GLM_API_KEY");
                let key = env.text(name)?.filter(|key| !key.is_empty());
                if key.is_some_and(|key| {
                    key.len() > 4096 || !key.bytes().all(|b| b.is_ascii_graphic())
                }) {
                    return Err(CliError::invalid(
                        "invalid_glm_bearer",
                        "Invalid GLM credential format",
                    ));
                }
                CredentialSource::EphemeralGlm {
                    key: key.map(|key| SecretString::from(key.to_owned())),
                }
            }
            Source::CodexCli => CredentialSource::CodexCliReadOnly {
                auth_file: auth_file(paths.home.join(".codex/auth.json")),
            },
            Source::Opencode => {
                let data = env
                    .get("XDG_DATA_HOME")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .unwrap_or_else(|| paths.home.join(".local/share"));
                CredentialSource::OpenCodeGlmReadOnly {
                    auth_file: auth_file(data.join("opencode/auth.json")),
                }
            }
            Source::ClaudeCli => CredentialSource::ClaudeClient,
        };
        Ok(CredentialBinding {
            profile: id,
            provider,
            source: resolved,
        })
    }
}

pub(crate) fn valid_glm_env(name: &str) -> bool {
    name == "ZAI_API_KEY"
        || (name
            .strip_prefix("CCPORT_GLM_")
            .is_some_and(|rest| !rest.is_empty())
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'))
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Slots {
    pub(crate) main: String,
    pub(crate) subagent: String,
    pub(crate) small: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) fable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) opus: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sonnet: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) haiku: Option<String>,
}

impl Slots {
    pub(crate) fn named(&self) -> [(&'static str, Option<&str>); 4] {
        [
            ("fable", self.fable.as_deref()),
            ("opus", self.opus.as_deref()),
            ("sonnet", self.sonnet.as_deref()),
            ("haiku", self.haiku.as_deref()),
        ]
    }

    fn apply_named_env(&mut self, env: &Environment) -> Result<()> {
        for (key, slot) in [
            ("CCPORT_DEFAULT_FABLE_MODEL", &mut self.fable),
            ("CCPORT_DEFAULT_OPUS_MODEL", &mut self.opus),
            ("CCPORT_DEFAULT_SONNET_MODEL", &mut self.sonnet),
            ("CCPORT_DEFAULT_HAIKU_MODEL", &mut self.haiku),
        ] {
            if let Some(value) = env.text(key)? {
                *slot = Some(value.to_owned());
            }
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Profile {
    providers: Vec<String>,
    #[serde(default)]
    launch_mode: LaunchMode,
    #[serde(default)]
    config_mode: ConfigMode,
    credentials: BTreeMap<String, String>,
    #[serde(default)]
    aliases: BTreeMap<String, String>,
    claude_models: Option<Vec<String>>,
    slots: Slots,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bash_import: Option<BashLaunch>,
    #[serde(default)]
    allow_cross_provider: bool,
    #[serde(default)]
    carry_portable_summary: bool,
}

#[derive(Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct BashLaunch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) small_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) subagent_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_context_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) compact_window: Option<u32>,
}

fn parse_provider(value: &str) -> Result<ProviderId> {
    value.parse().map_err(|_| {
        CliError::invalid("invalid_provider", "Provider must be codex, glm, or claude")
    })
}

impl Profile {
    pub(crate) fn is_mixed(&self) -> bool {
        self.providers.len() > 1
    }

    pub(crate) fn slots(&self) -> &Slots {
        &self.slots
    }

    pub(crate) fn set_bash_import(&mut self, launch: BashLaunch, env: &Environment) -> Result<()> {
        // Save named slots in the regular slots table so they remain editable after migration.
        self.slots.apply_named_env(env)?;
        validate_slots(&self.slots)?;
        if launch.model.is_none()
            && launch.small_model.is_none()
            && launch.subagent_model.is_none()
            && launch.effort.is_none()
            && launch.max_context_tokens.is_none()
            && launch.compact_window.is_none()
        {
            return Ok(());
        }
        let slots = Slots {
            main: launch
                .model
                .clone()
                .unwrap_or_else(|| self.slots.main.clone()),
            small: launch
                .small_model
                .clone()
                .unwrap_or_else(|| self.slots.small.clone()),
            subagent: launch
                .subagent_model
                .clone()
                .unwrap_or_else(|| self.slots.subagent.clone()),
            ..self.slots.clone()
        };
        validate_slots(&slots)?;
        if launch
            .effort
            .as_deref()
            .is_some_and(|value| value != "none" && ccport_proxy::EffortId::new(value).is_err())
        {
            return Err(CliError::invalid("invalid_effort", "Invalid effort value"));
        }
        if launch.max_context_tokens == Some(0) || launch.compact_window == Some(0) {
            return Err(CliError::invalid(
                "invalid_context_limit",
                "Context and compaction limits must be positive integers",
            ));
        }
        self.bash_import = Some(launch);
        Ok(())
    }

    pub(crate) fn bash_import(&self) -> Option<&BashLaunch> {
        self.bash_import.as_ref()
    }

    pub(crate) fn validate(&self, credentials: &BTreeMap<String, Credential>) -> Result<()> {
        let providers: BTreeSet<_> = self
            .providers
            .iter()
            .map(|p| parse_provider(p))
            .collect::<Result<_>>()?;
        if providers.is_empty()
            || providers.len() != self.providers.len()
            || self.credentials.len() != providers.len()
        {
            return Err(CliError::invalid(
                "invalid_provider_bindings",
                "List each provider only once and supply a credential binding for each",
            ));
        }
        if self.allow_cross_provider != self.is_mixed()
            || (self.is_mixed() && self.config_mode != ConfigMode::Isolated)
            || (self.carry_portable_summary && !self.is_mixed())
        {
            return Err(CliError::invalid(
                "invalid_mixed_profile",
                "Mixed profiles require allow_cross_provider = true and isolated mode",
            ));
        }
        if self.launch_mode == LaunchMode::Direct && providers != BTreeSet::from([ProviderId::Glm])
        {
            return Err(CliError::invalid(
                "direct_requires_glm_only",
                "Direct mode is available only for single-provider GLM profiles",
            ));
        }
        for p in &providers {
            let valid = self
                .credentials
                .get(p.as_str())
                .and_then(|id| credentials.get(id))
                .is_some_and(|binding| binding.provider == p.as_str());
            if !valid {
                return Err(CliError::invalid(
                    "invalid_credential_binding",
                    "The credential binding must match the provider",
                ));
            }
        }
        if self.claude_models.is_some() {
            if !providers.contains(&ProviderId::Claude) {
                return Err(invalid_claude_models());
            }
            self.claude_model_ids()?;
        }
        validate_slots(&self.slots)?;
        if let Some(imported) = &self.bash_import {
            let slots = Slots {
                main: imported
                    .model
                    .clone()
                    .unwrap_or_else(|| self.slots.main.clone()),
                small: imported
                    .small_model
                    .clone()
                    .unwrap_or_else(|| self.slots.small.clone()),
                subagent: imported
                    .subagent_model
                    .clone()
                    .unwrap_or_else(|| self.slots.subagent.clone()),
                ..self.slots.clone()
            };
            validate_slots(&slots)?;
            if imported
                .effort
                .as_deref()
                .is_some_and(|value| value != "none" && ccport_proxy::EffortId::new(value).is_err())
                || imported.max_context_tokens == Some(0)
                || imported.compact_window == Some(0)
            {
                return Err(CliError::invalid(
                    "invalid_bash_import",
                    "Invalid migrated launch settings in profiles",
                ));
            }
        }
        Ok(())
    }

    fn claude_model_ids(&self) -> Result<Option<BTreeSet<PublicModelId>>> {
        self.claude_models
            .as_ref()
            .map(|values| {
                let ids: BTreeSet<_> = values
                    .iter()
                    .map(PublicModelId::new)
                    .collect::<std::result::Result<_, _>>()?;
                if ids.is_empty()
                    || ids.len() != values.len()
                    || ids.iter().any(|id| id.provider() != ProviderId::Claude)
                {
                    return Err(invalid_claude_models());
                }
                Ok(ids)
            })
            .transpose()
    }

    pub(crate) fn configure_runtime(&self, runtime: ProxyRuntime) -> Result<ProxyRuntime> {
        if let Some(ids) = self.claude_model_ids()? {
            Ok(runtime.with_claude_models(ids)?)
        } else {
            Ok(runtime)
        }
    }

    pub(crate) fn launch_mode(&self) -> LaunchMode {
        self.launch_mode
    }

    pub(crate) fn require_writable_auth(
        &self,
        config: &Config,
        provider: ProviderId,
        override_source: Option<Source>,
    ) -> Result<()> {
        let binding = self
            .credentials
            .get(provider.as_str())
            .and_then(|id| config.credentials.get(id))
            .ok_or_else(|| {
                CliError::invalid(
                    "provider_not_in_profile",
                    "The requested provider is not part of this profile",
                )
            })?;
        let source = override_source.unwrap_or(binding.source);
        if !source.compatible(provider) {
            return Err(CliError::invalid(
                "invalid_credential_source",
                "This credential source is not supported by the selected provider",
            ));
        }
        let detail = match source {
            Source::Auto | Source::Keychain | Source::File => return Ok(()),
            Source::CodexCli => {
                "codex-cli credentials are read-only. Manage authentication with the official CLI"
            }
            Source::Opencode => {
                "OpenCode credentials are read-only. Manage authentication in OpenCode"
            }
            Source::Env => "Credentials from environment variables cannot be changed here",
            Source::ClaudeCli => "Manage Claude Code authentication in Claude Code",
        };
        Err(CliError::invalid("credential_source_read_only", detail))
    }

    pub(crate) fn policy(&self, name: &str) -> Result<ProfileRoutingPolicy> {
        let allowed: BTreeSet<_> = self
            .providers
            .iter()
            .map(|p| parse_provider(p))
            .collect::<Result<_>>()?;
        let mode = if self.is_mixed() {
            RoutingMode::Mixed
        } else {
            RoutingMode::Single(*allowed.first().ok_or_else(|| {
                CliError::invalid("invalid_provider_bindings", "No provider was specified")
            })?)
        };
        let bindings = self
            .credentials
            .iter()
            .map(|(p, id)| Ok((parse_provider(p)?, CredentialProfileId::new(id)?)))
            .collect::<Result<_>>()?;
        Ok(ProfileRoutingPolicy {
            name: ProfileName::new(name)?,
            mode,
            allowed,
            bindings,
            aliases: self
                .aliases
                .iter()
                .map(|(alias, id)| Ok((alias.clone(), PublicModelId::new(id)?)))
                .collect::<Result<_>>()?,
            reasoning: if self.carry_portable_summary {
                ReasoningPortability::VerifiedProviderSummary
            } else {
                ReasoningPortability::Off
            },
            images: ImagePruning::Off,
            openai_surface: false,
        })
    }
}

fn invalid_claude_models() -> CliError {
    CliError::invalid(
        "invalid_claude_models",
        "claude_models requires a profile that includes Claude and a list of unique canonical model IDs",
    )
}

pub(crate) fn validate_name(name: &str) -> Result<()> {
    let valid = (1..=32).contains(&name.len())
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        && !RESERVED.contains(&name);
    if valid {
        Ok(())
    } else {
        Err(CliError::invalid(
            "invalid_profile_name",
            "Profile names must start with a lowercase ASCII letter and contain only lowercase ASCII letters, digits, hyphens, or underscores. Reserved names are not allowed",
        ))
    }
}

fn validate_slots(slots: &Slots) -> Result<()> {
    let valid = |s: &str| {
        !s.is_empty()
            && s.len() <= 128
            && s.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || [b'@', b'/', b':', b'.', b'_', b'-', b'[', b']'].contains(&b)
            })
    };
    if slots.main == "inherit"
        || slots.small == "inherit"
        || ![&slots.main, &slots.small, &slots.subagent]
            .into_iter()
            .all(|s| valid(s))
    {
        return Err(CliError::invalid(
            "invalid_model_slot",
            "Invalid model slot. Only subagent can use inherit",
        ));
    }
    for (name, model) in slots.named() {
        if model.is_some_and(|id| id == "inherit" || !valid(id)) {
            return Err(CliError::invalid(
                "invalid_model_slot",
                "Invalid model slot. Only subagent can use inherit",
            )
            .with_safe_detail(name));
        }
    }
    Ok(())
}

pub(crate) fn initialize_from_bash(path: &Path, env: &Environment, cwd: &Path) -> Result<()> {
    let launch = BashLaunch {
        model: env.text("CCPORT_MODEL")?.map(str::to_owned),
        small_model: env.text("CCPORT_SMALL_MODEL")?.map(str::to_owned),
        subagent_model: env.text("CCPORT_SUBAGENT_MODEL")?.map(str::to_owned),
        effort: env.text("CCPORT_EFFORT")?.map(str::to_owned),
        compact_window: parse_imported_limit(env, "CCPORT_COMPACT_WINDOW")?,
        max_context_tokens: parse_imported_limit(env, "CCPORT_MAX_CONTEXT_TOKENS")?,
    };
    let claude_root = env
        .text("CCPORT_CONFIG_DIR")?
        .map(|value| {
            if value.is_empty() {
                return Err(CliError::invalid(
                    "invalid_config_dir",
                    "CCPORT_CONFIG_DIR must not be empty",
                ));
            }
            let candidate = PathBuf::from(value);
            Ok(if candidate.is_absolute() {
                candidate
            } else {
                cwd.join(candidate)
            })
        })
        .transpose()?;
    config::initialize_from_bash(path, launch, claude_root, env)
}

fn parse_imported_limit(env: &Environment, key: &str) -> Result<Option<u32>> {
    env.text(key)?
        .map(|value| {
            value
                .parse::<u32>()
                .ok()
                .filter(|number| *number > 0)
                .ok_or_else(|| {
                    CliError::invalid(
                        "invalid_context_limit",
                        "Context and compaction limits must be positive integers",
                    )
                })
        })
        .transpose()
}

pub(crate) fn select<'a>(
    config: &'a Config,
    env: &Environment,
    cli: Option<&str>,
) -> Result<(&'a str, &'a Profile)> {
    // Return the canonical configuration key even when the name comes from the environment.
    let chosen = if let Some(cli) = cli {
        cli
    } else {
        env.text("CCPORT_PROFILE")?
            .unwrap_or(&config.default_profile)
    };
    config.get(chosen)?;
    Ok(config
        .profiles
        .get_key_value(chosen)
        .map(|(name, item)| (name.as_str(), item))
        .expect("validated profile"))
}

pub(crate) struct ResolvedLaunch {
    pub(crate) mode: LaunchMode,
    pub(crate) config_mode: ConfigMode,
    pub(crate) slots: Slots,
    pub(crate) effort: Option<String>,
    pub(crate) context: Option<u32>,
    pub(crate) compact: Option<u32>,
    pub(crate) share_sessions: Option<bool>,
}

pub(crate) fn launch_options(
    profile: &Profile,
    env: &Environment,
    launch: &Launch,
    args: &crate::launch::argv::ClaudeArgs,
) -> Result<ResolvedLaunch> {
    let mode = if launch.direct {
        LaunchMode::Direct
    } else {
        profile.launch_mode
    };
    if mode == LaunchMode::Direct && profile.providers.as_slice() != ["glm"] {
        return Err(CliError::invalid(
            "direct_requires_glm_only",
            "--direct requires a single-provider GLM profile",
        ));
    }
    let config_mode = if let Some(value) = launch.config_mode {
        value
    } else {
        match env.text("CCPORT_CONFIG_MODE")? {
            Some("isolated") => ConfigMode::Isolated,
            Some("ephemeral") => ConfigMode::Ephemeral,
            None => profile.config_mode,
            _ => {
                return Err(CliError::invalid(
                    "invalid_config_mode",
                    "Configuration mode must be isolated or ephemeral",
                ));
            }
        }
    };
    if profile.is_mixed() && config_mode != ConfigMode::Isolated {
        return Err(CliError::invalid(
            "mixed_requires_isolated",
            "Mixed launches require isolated mode",
        ));
    }
    let imported = profile.bash_import();
    let mut slots = Slots {
        main: match &args.model {
            Some(value) => value.clone(),
            None => env
                .text("CCPORT_MODEL")?
                .map(str::to_owned)
                .or_else(|| imported.and_then(|values| values.model.clone()))
                .unwrap_or_else(|| profile.slots.main.clone()),
        },
        small: env
            .text("CCPORT_SMALL_MODEL")?
            .map(str::to_owned)
            .or_else(|| imported.and_then(|values| values.small_model.clone()))
            .unwrap_or_else(|| profile.slots.small.clone()),
        subagent: env
            .text("CCPORT_SUBAGENT_MODEL")?
            .map(str::to_owned)
            .or_else(|| imported.and_then(|values| values.subagent_model.clone()))
            .unwrap_or_else(|| profile.slots.subagent.clone()),
        ..profile.slots.clone()
    };
    slots.apply_named_env(env)?;
    validate_slots(&slots)?;
    let positive = |name, fallback: Option<u32>| -> Result<Option<u32>> {
        match env.text(name)? {
            Some(value) => value
                .parse::<u32>()
                .ok()
                .filter(|value| *value > 0)
                .map(Some)
                .ok_or_else(|| {
                    CliError::invalid(
                        "invalid_context_limit",
                        "Context and compaction limits must be positive integers",
                    )
                }),
            None => Ok(fallback),
        }
    };
    let effort = match &args.effort {
        Some(value) => Some(value.clone()),
        None => env
            .text("CCPORT_EFFORT")?
            .map(str::to_owned)
            .or_else(|| imported.and_then(|values| values.effort.clone())),
    };
    if effort
        .as_deref()
        .is_some_and(|value| value != "none" && ccport_proxy::EffortId::new(value).is_err())
    {
        return Err(CliError::invalid("invalid_effort", "Invalid effort value"));
    }
    let share_sessions = match env.text("CCPORT_SHARE_SESSIONS")? {
        Some("0") => Some(false),
        Some("1") => Some(true),
        None => None,
        _ => {
            return Err(CliError::invalid(
                "invalid_sharing_value",
                "CCPORT_SHARE_SESSIONS must be 0 or 1",
            ));
        }
    };
    Ok(ResolvedLaunch {
        mode,
        config_mode,
        slots,
        effort,
        context: positive(
            "CCPORT_MAX_CONTEXT_TOKENS",
            imported.and_then(|values| values.max_context_tokens),
        )?,
        compact: positive(
            "CCPORT_COMPACT_WINDOW",
            imported.and_then(|values| values.compact_window),
        )?,
        share_sessions,
    })
}

pub(crate) fn runtime_config(
    config: &Config,
    policy: &ProfileRoutingPolicy,
    paths: &Paths,
    env: &Environment,
    auth_override: Option<(ProviderId, Source)>,
) -> Result<RuntimeConfig> {
    let mut runtime = RuntimeConfig::new(StatePaths {
        state_dir: paths.state.clone(),
        diagnostics_dir: paths.state.join("diagnostics"),
        codex_models_cache: Some(paths.cache.join("models_cache.json")),
    });
    if let Some(raw) = env.text("CCP_CODEX_MAX_CONCURRENT")? {
        runtime.codex.max_concurrent = raw.parse::<usize>().map_err(|_| {
            CliError::invalid(
                "invalid_codex_concurrency",
                "CCP_CODEX_MAX_CONCURRENT must be a nonnegative integer",
            )
        })?;
    }
    if auth_override.is_some_and(|(p, _)| !policy.bindings.contains_key(&p)) {
        return Err(CliError::invalid(
            "provider_not_in_profile",
            "The requested provider is not part of this profile",
        ));
    }
    for (&p, id) in &policy.bindings {
        let credential = config.credentials.get(id.as_str()).ok_or_else(|| {
            CliError::invalid("invalid_credential_binding", "Missing credential binding")
        })?;
        runtime.credentials.push(
            credential.binding(
                id.clone(),
                p,
                auth_override
                    .filter(|(provider, _)| *provider == p)
                    .map(|(_, source)| source),
                paths,
                env,
            )?,
        );
    }
    Ok(runtime)
}

pub(crate) fn claude_dir(root: &Path, name: &str) -> PathBuf {
    root.join("profiles").join(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ccport_proxy::CredentialMode;

    #[test]
    fn keychain_is_selected_only_when_explicitly_requested() {
        let temp = tempfile::tempdir().unwrap();
        let env = Environment::fixture(&[("HOME", temp.path().as_os_str())]);
        let paths = Paths::resolve(&env, temp.path().to_owned()).unwrap();
        for provider in [ProviderId::Codex, ProviderId::Glm] {
            for (source, expected) in [
                (Source::Auto, OwnedBackend::File),
                (Source::File, OwnedBackend::File),
                (Source::Keychain, OwnedBackend::Keychain),
            ] {
                let credential = Credential {
                    provider: provider.as_str().into(),
                    source,
                    auth_file: None,
                    env_var: None,
                };
                let resolve = |override_source| {
                    credential
                        .binding(
                            CredentialProfileId::new("fixture").unwrap(),
                            provider,
                            override_source,
                            &paths,
                            &env,
                        )
                        .unwrap()
                        .source
                        .mode()
                };
                assert_eq!(resolve(None), CredentialMode::Owned(expected));
                assert_eq!(
                    resolve(Some(Source::Auto)),
                    CredentialMode::Owned(OwnedBackend::File)
                );
                assert_eq!(
                    resolve(Some(Source::Keychain)),
                    CredentialMode::Owned(OwnedBackend::Keychain)
                );
            }
        }
        // Check only which store is selected without opening files or the macOS Keychain.
        assert!(!paths.state.exists());
    }
}
