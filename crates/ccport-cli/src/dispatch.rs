use std::{
    ffi::{OsStr, OsString},
    net::Ipv4Addr,
};

use ccport_proxy::ProviderId;
use clap::{Parser, Subcommand, error::ErrorKind};

use crate::{
    diagnostic::CliError,
    profile::{ConfigMode, Source},
};

pub(crate) const RESERVED: &[&str] = &[
    "launch",
    "auth",
    "doctor",
    "profiles",
    "models",
    "serve",
    "mcp",
    "skills",
    "statusline",
    "help",
    "version",
    "__hook",
];

#[derive(Parser)]
#[command(
    name = "ccport",
    version,
    about = "Launch and manage Claude Code with separate profiles"
)]
struct Root {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Launch Claude Code with the selected profile
    Launch(Launch),
    /// Check credential status
    Auth {
        #[command(subcommand)]
        command: Auth,
    },
    /// Diagnose local configuration, dependencies, and credentials
    Doctor {
        #[arg(long)]
        profile: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        live: bool,
    },
    /// Manage profile settings
    Profiles {
        #[command(subcommand)]
        command: Profiles,
    },
    /// List locally available models
    Models {
        #[arg(long)]
        profile: Option<String>,
        #[arg(long)]
        refresh: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run the proxy in the foreground
    Serve {
        #[arg(long)]
        profile: Option<String>,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long, default_value_t = Ipv4Addr::LOCALHOST)]
        bind: Ipv4Addr,
    },
    /// Start the stdio MCP server
    Mcp,
    /// Browse and install bundled skills
    Skills {
        #[command(subcommand)]
        command: Skills,
    },
    #[command(hide = true)]
    Statusline,
    /// Show the ccport version
    Version,
    #[command(name = "__hook", hide = true)]
    Hook {
        #[command(subcommand)]
        command: Hook,
    },
}

#[derive(clap::Args, Default)]
pub(crate) struct Launch {
    #[arg(long)]
    pub(crate) profile: Option<String>,
    #[arg(long)]
    pub(crate) direct: bool,
    #[arg(long)]
    pub(crate) config_mode: Option<ConfigMode>,
    #[arg(last = true, allow_hyphen_values = true)]
    pub(crate) claude_args: Vec<OsString>,
}

#[derive(Subcommand)]
pub(crate) enum Auth {
    Status {
        #[arg(long)]
        provider: Option<ProviderId>,
        #[arg(long, requires = "provider")]
        source: Option<Source>,
        #[arg(long)]
        profile: Option<String>,
        #[arg(long)]
        json: bool,
    },
    Login {
        #[arg(long)]
        provider: ProviderId,
        #[arg(long)]
        source: Option<Source>,
        #[arg(long)]
        profile: Option<String>,
        /// Read a GLM API key from non-terminal stdin
        #[arg(long)]
        stdin: bool,
        /// Fixed IPv4 loopback port (1-65535) for Sign in with ChatGPT OAuth callback
        #[arg(long)]
        callback_port: Option<u16>,
        /// Paste the full redirect URL in the terminal instead of listening for a browser callback
        #[arg(long)]
        manual_callback: bool,
    },
    Logout {
        #[arg(long)]
        provider: ProviderId,
        #[arg(long)]
        source: Option<Source>,
        #[arg(long)]
        profile: Option<String>,
        /// Also remove the local Sign in with ChatGPT registration
        #[arg(long)]
        forget_registration: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum Profiles {
    List,
    Show {
        name: Option<String>,
        #[arg(long)]
        json: bool,
    },
    SetDefault {
        name: String,
    },
    Init,
}

#[derive(Subcommand)]
pub(crate) enum Skills {
    /// List bundled skills
    List {
        #[arg(long)]
        json: bool,
    },
    /// Print the skill definition to stdout
    Show { name: String },
    /// Install a skill to the selected location
    Install {
        name: String,
        #[arg(long, value_enum, default_value = "project")]
        scope: SkillScope,
        #[arg(long)]
        profile: Option<String>,
        /// Explicitly replace an existing regular file
        #[arg(long)]
        force: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
pub(crate) enum SkillScope {
    Project,
    User,
    Profile,
}

#[derive(Subcommand)]
pub(crate) enum Hook {
    Delegation,
}

pub(crate) enum Dispatch {
    Print(String),
    Run(Command),
    Invalid { error: CliError, json: bool },
}

fn raw(args: Vec<OsString>) -> Dispatch {
    Dispatch::Run(Command::Launch(Launch {
        claude_args: args,
        ..Launch::default()
    }))
}

pub(crate) fn parse(mut args: Vec<OsString>) -> Dispatch {
    let Some(first) = args.first() else {
        return raw(args);
    };
    if first == "--" {
        args.remove(0);
        return raw(args);
    }
    let first_text = first.to_str().unwrap_or_default();
    if !RESERVED.contains(&first_text)
        && !matches!(first_text, "--help" | "-h" | "--version" | "-V")
    {
        let option = first_text
            .split_once('=')
            .map_or(first_text, |(flag, _)| flag);
        if matches!(
            option,
            "--profile"
                | "--direct"
                | "--config-mode"
                | "--json"
                | "--live"
                | "--refresh"
                | "--provider"
                | "--source"
                | "--bind"
                | "--port"
        ) {
            return Dispatch::Invalid {
                error: CliError::invalid(
                    "management_option_requires_command",
                    "Management options require a subcommand. Example: ccport launch --profile glm -- -p …",
                ),
                json: false,
            };
        }
        return raw(args);
    }
    let json = matches!(
        first_text,
        "auth" | "doctor" | "models" | "profiles" | "skills"
    ) && args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--json");
    match Root::try_parse_from(std::iter::once(OsStr::new("ccport").to_owned()).chain(args)) {
        Ok(Root {
            command: Command::Version,
        }) => Dispatch::Print(format!("ccport {}\n", env!("CARGO_PKG_VERSION"))),
        Ok(Root { command }) => Dispatch::Run(command),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) =>
        {
            Dispatch::Print(error.to_string())
        }
        Err(_) => Dispatch::Invalid {
            error: CliError::invalid(
                "invalid_arguments",
                "Invalid arguments. Run ccport help or check the subcommand’s --help",
            ),
            json,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(args: &[&str]) -> Dispatch {
        parse(args.iter().map(OsString::from).collect())
    }

    #[test]
    fn dispatch_preserves_only_the_inner_boundary() {
        for (input, expected) in [
            (&["--", "auth"][..], &["auth"][..]),
            (&["launch", "--", "--", "-p"], &["--", "-p"]),
            (&["-p", "prompt with spaces"], &["-p", "prompt with spaces"]),
            (&["--continue"], &["--continue"]),
            (&["a prompt"], &["a prompt"]),
            (&[], &[]),
        ] {
            let Dispatch::Run(Command::Launch(launch)) = parse_str(input) else {
                panic!("launch")
            };
            assert_eq!(launch.claude_args, expected);
        }
    }

    #[test]
    fn management_parse_does_not_fall_back() {
        for args in [
            &["--profile", "glm"][..],
            &["launch", "-p", "hello"],
            &["doctor", "bad"],
        ] {
            assert!(matches!(parse_str(args), Dispatch::Invalid { .. }));
        }
        assert!(matches!(
            parse_str(&["models", "--unknown", "--json"]),
            Dispatch::Invalid { json: true, .. }
        ));
    }

    #[test]
    fn help_version_do_not_dispatch_management_or_launch() {
        for args in [
            &["--help"][..],
            &["-h"],
            &["help", "auth"],
            &["auth", "status", "--help"],
            &["version"],
            &["--version"],
            &["-V"],
        ] {
            assert!(matches!(parse_str(args), Dispatch::Print(_)), "{args:?}");
        }
    }
}
