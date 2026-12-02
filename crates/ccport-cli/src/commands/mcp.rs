use std::{
    collections::{BTreeMap, VecDeque},
    ffi::OsString,
    io::{self, BufRead, Read, Write},
    path::{Path, PathBuf},
};

use ccport_proxy::{
    CredentialMode, CredentialSource, OpenAiRegistrationBinding, ProviderId, ProxyRuntime,
    RoutingMode,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::App;
use crate::{
    config,
    diagnostic::{CliError, Result},
    dispatch::Launch,
    launch::{self, argv, supervise::Signals},
    profile::{self, ConfigMode, LaunchMode},
};

const MESSAGE_LIMIT: u64 = 256 * 1024;
const PROMPT_LIMIT: usize = 128 * 1024;
const SESSION_LIMIT: usize = 128;
const VERSION: &str = "2025-03-26";

pub(crate) async fn run(app: &App<'_>) -> Result<u8> {
    if std::io::IsTerminal::is_terminal(&io::stdin())
        || std::io::IsTerminal::is_terminal(&io::stdout())
    {
        return Err(CliError::invalid(
            "mcp_requires_stdio",
            "Start ccport mcp from an MCP client over stdio",
        ));
    }
    let root = std::fs::canonicalize(&app.paths.cwd).map_err(|_| invalid_cwd())?;
    let (send, mut receive) = tokio::sync::mpsc::channel(4);
    std::thread::Builder::new()
        .name("ccport-mcp-stdin".into())
        .spawn(move || {
            let handle = io::stdin();
            let mut input = io::BufReader::new(handle.lock());
            loop {
                let mut bytes = Vec::new();
                match (&mut input)
                    .take(MESSAGE_LIMIT + 1)
                    .read_until(b'\n', &mut bytes)
                {
                    Ok(0) => break,
                    Ok(_) if bytes.len() as u64 > MESSAGE_LIMIT => {
                        let _ = send.blocking_send(Err(()));
                        break;
                    }
                    Ok(_) => {
                        if send.blocking_send(Ok(bytes)).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .map_err(|_| CliError::failure("mcp_io", "Could not initialize MCP input"))?;
    let mut signals = Signals::new()?;
    let mut state = Server::default();
    loop {
        let packet = tokio::select! {
            biased;
            _ = signals.next() => return Ok(0),
            packet = receive.recv() => packet,
        };
        let Some(packet) = packet else { return Ok(0) };
        let response = match packet {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(message) => state.handle(app, &root, message).await,
                Err(_) => Some(rpc_error(Value::Null, -32700, "Invalid JSON")),
            },
            Err(()) => Some(rpc_error(
                Value::Null,
                -32600,
                "Input exceeds the size limit",
            )),
        };
        if let Some(response) = response {
            let mut out = io::stdout().lock();
            let result = serde_json::to_writer(&mut out, &response)
                .map_err(io::Error::from)
                .and_then(|()| writeln!(out))
                .and_then(|()| out.flush());
            match result {
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Ok(0),
                Err(_) => {
                    return Err(CliError::failure(
                        "mcp_io",
                        "Could not write the MCP response",
                    ));
                }
                Ok(()) => (),
            }
        }
    }
}

#[derive(Default)]
struct Server {
    negotiated: bool,
    initialized: bool,
    sessions: BTreeMap<String, Session>,
    order: VecDeque<String>,
}

#[derive(PartialEq, Eq)]
struct Session {
    profile: String,
    bindings: BTreeMap<ProviderId, SessionBinding>,
    openai_registration: Option<OpenAiRegistrationBinding>,
    cwd: PathBuf,
    config_dir: PathBuf,
    direct: bool,
}

#[derive(PartialEq, Eq)]
struct SessionBinding {
    credential: String,
    mode: CredentialMode,
    external_file: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolCall {
    name: String,
    arguments: Delegate,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delegate {
    profile: String,
    prompt: String,
    #[serde(default)]
    direct: bool,
    cwd: Option<PathBuf>,
    model: Option<String>,
    session_id: Option<String>,
}

impl Server {
    async fn handle(&mut self, app: &App<'_>, root: &Path, message: Value) -> Option<Value> {
        let id = message.get("id");
        let safe_id = id.cloned().filter(valid_id).unwrap_or(Value::Null);
        let method = message.get("method").and_then(Value::as_str);
        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || method.is_none()
            || id.is_some_and(|id| !valid_id(id))
        {
            return Some(rpc_error(safe_id, -32600, "Invalid JSON-RPC request"));
        }
        let method = method.expect("validated method");
        if id.is_none() {
            if method == "notifications/initialized" && self.negotiated {
                self.initialized = true;
            }
            return None;
        }
        let result = match method {
            "initialize" if !self.negotiated => {
                let Some(client_version) = message
                    .pointer("/params/protocolVersion")
                    .and_then(Value::as_str)
                else {
                    return Some(rpc_error(safe_id, -32602, "protocolVersion is required"));
                };
                self.negotiated = true;
                let version = match client_version {
                    "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25" => client_version,
                    _ => VERSION,
                };
                json!({"protocolVersion": version, "capabilities":{"tools":{}}, "serverInfo":{"name":"ccport","version":env!("CARGO_PKG_VERSION")}})
            }
            "ping" => json!({}),
            "tools/list" if self.initialized => json!({"tools":[tool_definition()]}),
            "tools/call" if self.initialized => {
                let Some(params) = message.get("params") else {
                    return Some(rpc_error(safe_id, -32602, "Missing tool arguments"));
                };
                let Ok(call) = serde_json::from_value::<ToolCall>(params.clone()) else {
                    return Some(rpc_error(safe_id, -32602, "Invalid tool arguments"));
                };
                if call.name != "ccport_delegate" {
                    return Some(rpc_error(safe_id, -32602, "Unknown tool"));
                }
                match self.delegate(app, root, call.arguments).await {
                    Ok(payload) => tool_result(payload),
                    Err(error) => tool_result(
                        json!({"exit_code":error.exit,"error":error.document()["error"],"session_id":null,"text":null}),
                    ),
                }
            }
            "tools/list" | "tools/call" => {
                return Some(rpc_error(
                    safe_id,
                    -32000,
                    "MCP initialization is incomplete",
                ));
            }
            _ => {
                return Some(rpc_error(safe_id, -32601, "Unsupported MCP method"));
            }
        };
        Some(json!({"jsonrpc":"2.0", "id": safe_id, "result":result}))
    }

    async fn delegate(&mut self, app: &App<'_>, root: &Path, call: Delegate) -> Result<Value> {
        if call.prompt.trim().is_empty()
            || call.prompt.len() > PROMPT_LIMIT
            || call.prompt.contains('\0')
        {
            return Err(CliError::invalid(
                "invalid_delegation_prompt",
                "prompt must be non-empty, contain no NUL bytes, and fit within the size limit",
            ));
        }
        let loaded = config::load(app.config_file())?;
        let mut paths = app.paths.with_config(app.env, &loaded.config);
        paths.cwd = requested_cwd(root, call.cwd.as_deref())?;
        let (name, selected) = profile::select(&loaded.config, app.env, Some(&call.profile))?;
        let policy = selected.policy(name)?;
        match policy.mode {
            RoutingMode::Single(ProviderId::OpenAi | ProviderId::Glm) | RoutingMode::Mixed => (),
            _ => {
                return Err(CliError::invalid(
                    "invalid_delegation_profile",
                    "Use an OpenAI or GLM profile, or a previously confirmed mixed profile, for delegation",
                ));
            }
        }
        if policy.mode == RoutingMode::Mixed {
            launch::mixed::require_saved_consent(&paths.state, &policy)?;
        }
        let siwc_profile = policy.bindings.get(&ProviderId::OpenAi);
        // MCP does not inherit ephemeral mode or CLI session sharing.
        let flags = Launch {
            profile: Some(name.to_owned()),
            direct: call.direct,
            config_mode: Some(ConfigMode::Isolated),
            ..Launch::default()
        };
        let mut raw: Vec<OsString> = ["-p", "--output-format", "json", "--input-format", "text"]
            .into_iter()
            .map(OsString::from)
            .collect();
        if let Some(model) = call.model {
            raw.extend(["--model".into(), model.into()]);
        }
        let delegation_policy = loaded.config.sharing.delegation_enabled();
        let args = argv::inspect(raw, &paths.cwd, delegation_policy)?;
        let options = profile::launch_options(selected, app.env, &flags, &args)?;
        let runtime_config =
            profile::runtime_config(&loaded.config, &policy, app.paths, app.env, None)?;
        let bindings = runtime_config
            .credentials
            .iter()
            .map(|binding| {
                let source = &binding.source;
                let external_file = match source {
                    CredentialSource::OpenCodeGlmReadOnly { auth_file } => Some(auth_file.clone()),
                    _ => None,
                };
                (
                    binding.provider,
                    SessionBinding {
                        credential: binding.profile.to_string(),
                        mode: source.mode(),
                        external_file,
                    },
                )
            })
            .collect();
        let mut runtime = selected.configure_runtime(ProxyRuntime::new(runtime_config)?)?;
        runtime.validate_policy(&policy)?;
        let mut openai_registration = None;
        if let Some(profile) = siwc_profile {
            openai_registration = runtime.openai_registration_binding(profile).await?;
            if let Some(binding) = &openai_registration {
                runtime =
                    runtime.with_openai_registration_binding(profile.clone(), binding.clone())?;
            } else if call.session_id.is_some()
                || policy.mode == RoutingMode::Single(ProviderId::OpenAi)
            {
                return Err(CliError::invalid(
                    "siwc_delegation_login_required",
                    "Sign in with ChatGPT before delegating through OpenAI",
                ));
            }
        }
        let can_resume = siwc_profile.is_none() || openai_registration.is_some();
        let scope = Session {
            profile: name.to_owned(),
            bindings,
            openai_registration,
            cwd: paths.cwd.clone(),
            config_dir: paths.claude_root.clone(),
            direct: options.mode == LaunchMode::Direct,
        };
        let mut args = args;
        if let Some(session) = call.session_id {
            if !valid_session(&session) || self.sessions.get(&session) != Some(&scope) {
                return Err(CliError::invalid(
                    "unknown_delegation_session",
                    "Resume only a session_id returned on this connection for the same profile and working directory",
                ));
            }
            args.forwarded.extend(["--resume".into(), session.into()]);
            args.resume = true;
        }
        // Do not share sessions, hooks, or tools. Keep the profile’s permission restrictions.
        let mut sharing = loaded.config.sharing.options(Some(false));
        sharing.hooks = false;
        sharing.memory = false;
        sharing.skills = false;
        sharing.agents = false;
        // Resolve executables against the MCP server's startup directory, never the request's cwd.
        let bin = launch::require_claude(app)?;
        let child_app = App {
            env: app.env,
            paths: &paths,
            clock: app.clock,
            child: app.child,
        };
        let request = launch::Request {
            bin,
            options,
            sharing,
            delegation_policy,
            args,
        };
        let outcome = launch::run(
            &child_app,
            &runtime,
            policy,
            request,
            launch::Execution::Delegated(call.prompt),
        )
        .await?;
        let document = outcome
            .output
            .as_deref()
            .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok());
        let document = document
            .as_ref()
            .filter(|value| value.get("type").and_then(Value::as_str) == Some("result"));
        let text = document
            .and_then(|value| value.get("result"))
            .and_then(Value::as_str)
            .map(|text| outcome.redact(text));
        let session = document
            .and_then(|value| value.get("session_id"))
            .and_then(Value::as_str)
            .filter(|_| can_resume)
            .filter(|id| valid_session(id) && !outcome.is_sensitive(id))
            .filter(|id| self.sessions.get(*id).is_none_or(|prior| prior == &scope));
        let success = outcome.code == 0
            && text.is_some()
            && document
                .is_some_and(|value| value.get("is_error").and_then(Value::as_bool) == Some(false));
        if success && let Some(session) = session {
            if !self.sessions.contains_key(session) {
                self.order.push_back(session.to_owned());
            }
            self.sessions.insert(session.to_owned(), scope);
            if self.order.len() > SESSION_LIMIT
                && let Some(expired) = self.order.pop_front()
            {
                self.sessions.remove(&expired);
            }
        }
        if success {
            Ok(json!({"exit_code":outcome.code,"session_id":session,"text":text}))
        } else {
            // Never return raw stderr, stdout, or upstream bodies on failure.
            Ok(
                json!({"exit_code":outcome.code,"session_id":null,"text":null,"error":{"code":"delegation_failed","message":"The delegated process did not return a successful result"}}),
            )
        }
    }
}

fn valid_id(value: &Value) -> bool {
    value.is_i64()
        || value.is_u64()
        || value
            .as_str()
            .is_some_and(|id| id.len() <= 128 && !id.chars().any(char::is_control))
}

fn valid_session(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(idx, byte)| {
            if matches!(idx, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn invalid_cwd() -> CliError {
    CliError::invalid(
        "invalid_delegation_cwd",
        "cwd must be the absolute path of an existing directory at or below the MCP startup directory",
    )
}

fn requested_cwd(root: &Path, requested: Option<&Path>) -> Result<PathBuf> {
    let cwd = requested.unwrap_or(root);
    if !cwd.is_absolute() {
        return Err(invalid_cwd());
    }
    let cwd = std::fs::canonicalize(cwd).map_err(|_| invalid_cwd())?;
    if !cwd.is_dir() || !cwd.starts_with(root) {
        return Err(invalid_cwd());
    }
    Ok(cwd)
}

fn rpc_error(id: Value, code: i32, message: &'static str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn tool_result(payload: Value) -> Value {
    json!({"content":[{"type":"text","text":payload.to_string()}],"isError":payload.get("error").is_some()})
}

fn tool_definition() -> Value {
    json!({"name":"ccport_delegate", "description":"Run a managed Claude Code delegation with a user-selected OpenAI, GLM, or previously confirmed mixed profile. The prompt and task content may be sent to the selected providers.",
    "inputSchema":{"type":"object","additionalProperties":false,"required":["profile","prompt"],"properties":{
        "profile":{"type":"string"},"prompt":{"type":"string","maxLength":PROMPT_LIMIT},"direct":{"type":"boolean","default":false},
        "cwd":{"type":"string","description":"Absolute path at or below the MCP startup directory"},"model":{"type":"string"},
        "session_id":{"type":"string","description":"Session ID returned on this connection for the same working directory and profile"}
    }}})
}
