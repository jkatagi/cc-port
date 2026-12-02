mod commands;
mod config;
mod diagnostic;
mod dispatch;
mod launch;
mod platform;
mod profile;

use std::{io, process::ExitCode};

use ccport_proxy::{ProfileRoutingPolicy, ProviderId, ProxyRuntime};
use diagnostic::{CliError, Output, Response, Result};
use dispatch::{Auth, Command, Dispatch, Profiles, Skills};

use crate::commands::{App, auth, doctor, hook, mcp, models, profiles, serve, skills, statusline};

fn main() -> ExitCode {
    let code = match dispatch::parse(std::env::args_os().skip(1).collect()) {
        Dispatch::Print(text) => output(Output::Text(text), 0),
        Dispatch::Invalid { error, json } => report(error, json),
        Dispatch::Run(command) => {
            let json = wants_json(&command);
            match run(command) {
                Ok(Response {
                    output: response,
                    exit,
                }) => output(response, exit),
                Err(error) => report(error, json),
            }
        }
    };
    code.into()
}

fn output(response: Output, code: u8) -> u8 {
    match response.write(io::stdout().lock()) {
        Ok(()) => code,
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => code,
        Err(_) => 1,
    }
}

fn report(error: CliError, json: bool) -> u8 {
    if json {
        output(Output::Json(error.document()), error.exit)
    } else {
        eprintln!("ccport: {error}");
        error.exit
    }
}

fn wants_json(command: &Command) -> bool {
    match command {
        Command::Doctor { json, .. }
        | Command::Models { json, .. }
        | Command::Auth {
            command: Auth::Status { json, .. },
        }
        | Command::Profiles {
            command: Profiles::Show { json, .. },
        }
        | Command::Skills {
            command: Skills::List { json },
        } => *json,
        _ => false,
    }
}

fn no_output(exit: u8) -> Response {
    Response {
        output: Output::Text(String::new()),
        exit,
    }
}

fn async_local<T>(future: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    // Do not start the I/O driver for offline commands.
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|_| {
            CliError::failure(
                "runtime_unavailable",
                "Could not initialize the local runtime",
            )
        })?
        .block_on(future)
}

fn async_supervised<T>(future: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| CliError::failure("runtime_unavailable", "Could not initialize the runtime"))?
        .block_on(future)
}

fn run(command: Command) -> Result<Response> {
    match &command {
        Command::Skills {
            command: Skills::List { json },
        } => return Ok(skills::list(*json)),
        Command::Skills {
            command: Skills::Show { name },
        } => return skills::show(name),
        _ => (),
    }
    let parent = platform::Environment::capture();
    let cwd = platform::current_dir()?;
    match command {
        Command::Hook { .. } => return hook::run(io::stdin().lock()),
        Command::Serve { bind, .. } => serve::validate_bind(bind)?,
        Command::Statusline => {
            return statusline::run(&parent, &cwd, io::stdin().lock(), io::stdout()).map(no_output);
        }
        _ => (),
    }
    let paths = platform::Paths::resolve(&parent, cwd)?;
    let app = App {
        env: &parent,
        paths: &paths,
        clock: &platform::SystemClock,
        child: &platform::SystemChild,
    };
    match command {
        Command::Profiles { command } => profiles::run(&app, command),
        Command::Skills {
            command:
                Skills::Install {
                    name,
                    scope,
                    profile,
                    force,
                },
        } => skills::install(&app, &name, scope, profile.as_deref(), force),
        Command::Mcp => async_supervised(mcp::run(&app)).map(no_output),
        Command::Doctor {
            profile,
            json,
            live,
        } => {
            let loaded = config::load(app.config_file())?;
            let configured = paths.with_config(&parent, &loaded.config);
            let app = App {
                paths: &configured,
                ..app
            };
            let (policy, runtime) = for_profile(&app, &loaded.config, profile.as_deref(), None)?;
            let operation = doctor::run(&app, &runtime, &policy, loaded.from_file, live, json);
            if live {
                async_supervised(operation)
            } else {
                async_local(operation)
            }
        }
        Command::Models {
            profile,
            json,
            refresh,
        } => {
            let loaded = config::load(app.config_file())?;
            let (policy, runtime) = for_profile(&app, &loaded.config, profile.as_deref(), None)?;
            let operation = models::run(&runtime, &policy, refresh, json);
            if refresh {
                async_supervised(operation)
            } else {
                async_local(operation)
            }
        }
        Command::Auth {
            command:
                Auth::Status {
                    provider,
                    source,
                    profile,
                    json,
                },
        } => {
            let loaded = config::load(app.config_file())?;
            let (policy, runtime) = for_profile(
                &app,
                &loaded.config,
                profile.as_deref(),
                provider.zip(source),
            )?;
            async_local(auth::run(&runtime, &policy, provider, app.clock, json))
        }
        Command::Auth {
            command:
                Auth::Login {
                    provider,
                    source,
                    profile,
                    stdin,
                    callback_port,
                    manual_callback,
                },
        } => {
            if stdin && provider != ProviderId::Glm {
                return Err(CliError::invalid(
                    "invalid_auth_input_mode",
                    "--stdin is only for GLM",
                ));
            }
            if (callback_port.is_some() || manual_callback) && provider != ProviderId::OpenAi {
                return Err(CliError::invalid(
                    "invalid_auth_option",
                    "--callback-port and --manual-callback are only for Sign in with ChatGPT",
                ));
            }
            if callback_port == Some(0) {
                return Err(CliError::invalid(
                    "invalid_callback_port",
                    "--callback-port must be between 1 and 65535",
                ));
            }
            let loaded = config::load(app.config_file())?;
            let (name, selected) = profile::select(&loaded.config, app.env, profile.as_deref())?;
            selected.require_writable_auth(&loaded.config, provider, source)?;
            let (policy, runtime) = for_profile(
                &app,
                &loaded.config,
                Some(name),
                source.map(|source| (provider, source)),
            )?;
            async_supervised(auth::login(
                &runtime,
                &policy,
                provider,
                stdin,
                callback_port,
                manual_callback,
            ))
        }
        Command::Auth {
            command:
                Auth::Logout {
                    provider,
                    source,
                    profile,
                    forget_registration,
                },
        } => {
            if forget_registration && provider != ProviderId::OpenAi {
                return Err(CliError::invalid(
                    "invalid_forget_registration",
                    "--forget-registration is only for Sign in with ChatGPT",
                ));
            }
            let loaded = config::load(app.config_file())?;
            let (name, selected) = profile::select(&loaded.config, app.env, profile.as_deref())?;
            selected.require_writable_auth(&loaded.config, provider, source)?;
            let (policy, runtime) = for_profile(
                &app,
                &loaded.config,
                Some(name),
                source.map(|source| (provider, source)),
            )?;
            let operation = auth::logout(&runtime, &policy, provider, forget_registration);
            if provider == ProviderId::OpenAi {
                async_supervised(operation)
            } else {
                async_local(operation)
            }
        }
        Command::Serve {
            profile,
            port,
            bind,
        } => {
            let loaded = config::load(app.config_file())?;
            let (name, selected) = profile::select(&loaded.config, app.env, profile.as_deref())?;
            serve::validate_profile(&selected.policy(name)?)?;
            if selected.launch_mode() == profile::LaunchMode::Direct {
                return Err(CliError::invalid(
                    "invalid_serve_profile",
                    "serve requires a proxy-enabled profile",
                ));
            }
            let (policy, runtime) = for_profile(&app, &loaded.config, Some(name), None)?;
            if policy.mode == ccport_proxy::RoutingMode::Mixed {
                launch::mixed::confirm_for_launch(&app.paths.state, &policy, false)?;
            }
            async_supervised(serve::run(&runtime, policy, &app.paths.state, bind, port))
        }
        Command::Launch(mut launch) => {
            if let Some(info) = launch::info(&app, &launch) {
                return info.map(no_output);
            }
            let loaded = config::load(app.config_file())?;
            let configured = paths.with_config(&parent, &loaded.config);
            let app = App {
                paths: &configured,
                ..app
            };
            let (name, selected) =
                profile::select(&loaded.config, app.env, launch.profile.as_deref())?;
            let delegation_policy = loaded.config.sharing.delegation_enabled();
            let args = launch::argv::inspect(
                std::mem::take(&mut launch.claude_args),
                &app.paths.cwd,
                delegation_policy,
            )?;
            let options = profile::launch_options(selected, app.env, &launch, &args)?;
            let sharing = loaded.config.sharing.options(options.share_sessions);
            let bin = launch::require_claude(&app)?;
            let (policy, runtime) = for_profile(&app, &loaded.config, Some(name), None)?;
            let request = launch::Request {
                bin,
                options,
                sharing,
                delegation_policy,
                args,
            };
            async_supervised(launch::run(
                &app,
                &runtime,
                policy,
                request,
                launch::Execution::Attached,
            ))
            .map(|result| no_output(result.code))
        }
        _ => unreachable!("dispatch handled offline-only commands"),
    }
}

fn for_profile(
    app: &App<'_>,
    config: &config::Config,
    name: Option<&str>,
    auth_override: Option<(ccport_proxy::ProviderId, profile::Source)>,
) -> Result<(ProfileRoutingPolicy, ProxyRuntime)> {
    let (name, selected) = profile::select(config, app.env, name)?;
    let policy = selected.policy(name)?;
    let runtime = ProxyRuntime::new(profile::runtime_config(
        config,
        &policy,
        app.paths,
        app.env,
        auth_override,
    )?)?;
    runtime.validate_policy(&policy)?;
    Ok((policy, selected.configure_runtime(runtime)?))
}
