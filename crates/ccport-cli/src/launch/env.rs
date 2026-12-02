use std::{collections::BTreeMap, ffi::OsString, net::SocketAddr, path::Path};

use ccport_proxy::{INGRESS_HEADER, IngressKey};

use super::compat::ModelPlan;
use crate::{
    diagnostic::{CliError, Result},
    platform::Environment,
    profile::valid_glm_env,
};

use super::settings::reserved_env;

pub(crate) fn inherited(parent: &Environment) -> BTreeMap<OsString, OsString> {
    parent
        .iter()
        .filter(|(key, _)| {
            !key.to_str().is_some_and(|key| {
                let upper = key.to_ascii_uppercase();
                reserved_env(&upper)
                    || upper.starts_with("CCPORT_")
                    || upper.starts_with("CLAUDE_CODEX_")
                    || upper.starts_with("CCP_")
                    || valid_glm_env(&upper)
            })
        })
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

pub(crate) fn isolated(parent: &Environment, config: &Path) -> BTreeMap<OsString, OsString> {
    let mut env = inherited(parent);
    env.insert("CLAUDE_CONFIG_DIR".into(), config.as_os_str().to_owned());
    env
}

pub(crate) fn restrict_for_delegation(env: &mut BTreeMap<OsString, OsString>) {
    env.retain(|key, _| {
        matches!(
            key.to_str(),
            Some("PATH" | "HOME" | "TMPDIR" | "LANG" | "LC_ALL" | "TERM" | "CLAUDE_CONFIG_DIR")
        )
    });
    let path = env
        .get(std::ffi::OsStr::new("PATH"))
        .and_then(|path| {
            std::env::join_paths(std::env::split_paths(path).filter(|part| part.is_absolute())).ok()
        })
        .filter(|path| !path.is_empty())
        // An empty PATH can cause a lookup in the delegated working directory.
        .unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
    env.insert("PATH".into(), path);
}

pub(crate) const LOCAL_PROXY_AUTH_PLACEHOLDER: &str = "ccport-local-proxy";

pub(crate) fn gateway(
    parent: &Environment,
    env: &mut BTreeMap<OsString, OsString>,
    addr: SocketAddr,
    ingress: &IngressKey,
    uses_claude: bool,
) -> Result<()> {
    if !matches!(addr.ip(), std::net::IpAddr::V4(ip) if ip == std::net::Ipv4Addr::LOCALHOST) {
        return Err(CliError::failure(
            "invalid_listener",
            "The local proxy is not listening on loopback",
        ));
    }
    validate_custom_headers(parent)?;
    env.insert("ANTHROPIC_BASE_URL".into(), format!("http://{addr}").into());
    env.insert(
        "ANTHROPIC_CUSTOM_HEADERS".into(),
        format!("{INGRESS_HEADER}: {}", ingress.expose_secret()).into(),
    );
    if !uses_claude {
        // Non-Claude standalone profiles do not require a Claude.ai login; a non-secret
        // placeholder satisfies Claude Code's startup check and is never forwarded upstream.
        env.insert(
            "ANTHROPIC_AUTH_TOKEN".into(),
            LOCAL_PROXY_AUTH_PLACEHOLDER.into(),
        );
    }
    env.insert(
        "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY".into(),
        "1".into(),
    );
    let mut no_proxy = vec!["127.0.0.1".to_owned(), "localhost".to_owned()];
    for name in ["NO_PROXY", "no_proxy"] {
        if let Some(value) = parent.text(name)? {
            for segment in value
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                if !no_proxy
                    .iter()
                    .any(|seen| seen.eq_ignore_ascii_case(segment))
                {
                    no_proxy.push(segment.to_owned());
                }
            }
        }
    }
    let no_proxy = no_proxy.join(",");
    env.insert("NO_PROXY".into(), no_proxy.clone().into());
    env.insert("no_proxy".into(), no_proxy.into());
    Ok(())
}

pub(crate) fn validate_custom_headers(parent: &Environment) -> Result<()> {
    if parent
        .text("ANTHROPIC_CUSTOM_HEADERS")?
        .is_some_and(|headers| {
            headers.lines().any(|line| {
                line.split_once(':')
                    .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case(INGRESS_HEADER))
            })
        })
    {
        return Err(CliError::invalid(
            "duplicate_ingress_header",
            "Remove the reserved ccport header from ANTHROPIC_CUSTOM_HEADERS before launching",
        ));
    }
    Ok(())
}

pub(crate) fn select_models(env: &mut BTreeMap<OsString, OsString>, plan: &ModelPlan) {
    for (key, value) in [
        ("ANTHROPIC_MODEL", &plan.main),
        ("ANTHROPIC_SMALL_FAST_MODEL", &plan.small),
        ("ANTHROPIC_DEFAULT_FABLE_MODEL", &plan.fable),
        ("ANTHROPIC_DEFAULT_OPUS_MODEL", &plan.opus),
        ("ANTHROPIC_DEFAULT_SONNET_MODEL", &plan.sonnet),
        ("ANTHROPIC_DEFAULT_HAIKU_MODEL", &plan.haiku),
    ] {
        env.insert(key.into(), value.into());
    }
    if let Some(model) = &plan.subagent {
        env.insert("CLAUDE_CODE_SUBAGENT_MODEL".into(), model.into());
    }
    if let Some(tokens) = plan.context {
        env.insert(
            "CLAUDE_CODE_MAX_CONTEXT_TOKENS".into(),
            tokens.to_string().into(),
        );
        env.insert(
            "CCPORT_STATUSLINE_CONTEXT".into(),
            tokens.to_string().into(),
        );
    }
    if let Some(tokens) = plan.compact {
        env.insert(
            "CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(),
            tokens.to_string().into(),
        );
        env.insert(
            "CCPORT_STATUSLINE_COMPACT".into(),
            tokens.to_string().into(),
        );
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn does_not_forward_provider_credentials_or_parent_config() {
        let input = Environment::fixture(&[
            ("PATH", OsStr::new("/bin")),
            ("ANTHROPIC_API_KEY", OsStr::new("auth-secret")),
            ("ANTHROPIC_BASE_URL", OsStr::new("https://fixture.invalid")),
            ("CLAUDE_CODE_OAUTH_TOKEN", OsStr::new("oauth-secret")),
            ("CCPORT_GLM_API_KEY", OsStr::new("glm-secret")),
            ("ZAI_API_KEY", OsStr::new("key-secret")),
            ("CLAUDE_CONFIG_DIR", OsStr::new("/old")),
            ("_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL", OsStr::new("1")),
        ]);
        let env = isolated(&input, Path::new("/fixture"));
        assert_eq!(
            env,
            BTreeMap::from([
                ("PATH".into(), "/bin".into()),
                ("CLAUDE_CONFIG_DIR".into(), "/fixture".into())
            ])
        );
    }
}
