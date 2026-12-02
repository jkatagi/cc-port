use std::fmt::Write;

use serde_json::json;

use super::App;
use crate::{
    config,
    diagnostic::{Response, Result},
    dispatch::Profiles,
    profile,
};

const AGENTS_HINT: &str =
    "To get started creating custom agents, run: ccport skills install ccport-agents\n";

pub(crate) fn run(app: &App<'_>, command: Profiles) -> Result<Response> {
    let path = app.config_file();
    match command {
        Profiles::Init { from_bash: false } => {
            config::initialize(path)?;
            Ok(Response::display(
                false,
                json!(null),
                format!("Created configuration with the default profile.\n{AGENTS_HINT}"),
                0,
            ))
        }
        Profiles::Init { from_bash: true } => {
            profile::initialize_from_bash(path, app.env, &app.paths.cwd)?;
            Ok(Response::display(
                false,
                json!(null),
                format!(
                    "Imported supported environment variables from the public Bash version. Conversations, credentials, and existing settings were not changed.\n{AGENTS_HINT}"
                ),
                0,
            ))
        }
        Profiles::SetDefault { name } => {
            config::set_default(path, &name)?;
            Ok(Response::display(
                false,
                json!(null),
                format!("Set the default profile to {name}.\n"),
                0,
            ))
        }
        Profiles::List => {
            let cfg = config::load(path)?.config;
            let mut text = String::new();
            for (name, profile) in &cfg.profiles {
                let tag = if profile.is_mixed() { " (mixed)" } else { "" };
                let default = if name == &cfg.default_profile {
                    " bundled/default"
                } else {
                    ""
                };
                let _ = writeln!(text, "{name}{tag}{default}");
            }
            Ok(Response::display(false, json!(null), text, 0))
        }
        Profiles::Show { name, json } => {
            let cfg = config::load(path)?.config;
            let (name, selected) = profile::select(&cfg, app.env, name.as_deref())?;
            let policy = selected.policy(name)?;
            let paths = app.paths.with_config(app.env, &cfg);
            let profile_dir = profile::claude_dir(&paths.claude_root, name);
            let providers: Vec<_> = policy
                .allowed
                .iter()
                .map(|provider| provider.as_str())
                .collect();
            let mut text = format!(
                "Profile: {name}\nProviders: {}\nIsolated config directory: {}\n",
                providers.join(", "),
                profile_dir.display()
            );
            for (slot, model) in selected.slots().named() {
                let _ = writeln!(text, "{slot}: {}", model.unwrap_or("unset"));
            }
            Ok(Response::display(
                json,
                json!({
                    "schema_version": 1, "profile": name, "providers": providers, "mixed": selected.is_mixed(), "default": name == cfg.default_profile,
                    "settings": selected,
                    "profile_dir": profile_dir.to_str(),
                }),
                text,
                0,
            ))
        }
    }
}
