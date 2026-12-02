#![cfg(unix)]

use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use serde_json::Value;
use tempfile::TempDir;

struct Fixture {
    root: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("tmp")).unwrap();
        Self { root }
    }
    fn root(&self) -> &Path {
        self.root.path()
    }
    fn config(&self) -> PathBuf {
        self.root().join("xdg-config/cc-port/config.toml")
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ccport"));
        cmd.env_clear()
            .current_dir(self.root())
            .env("HOME", self.root())
            .env("TMPDIR", self.root().join("tmp"))
            .env("PATH", "/bin:/usr/bin")
            .env("XDG_CONFIG_HOME", self.root().join("xdg-config"))
            .env("XDG_STATE_HOME", self.root().join("xdg-state"))
            .env("XDG_CACHE_HOME", self.root().join("xdg-cache"))
            .env("XDG_DATA_HOME", self.root().join("xdg-data"));
        cmd
    }
    fn exec(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }
    fn init_profiles(&self) {
        status(&self.exec(&["profiles", "init"]), 0);
    }
    fn assert_temp_clean(&self) {
        assert!(
            fs::read_dir(self.root().join("tmp"))
                .unwrap()
                .next()
                .is_none()
        );
    }
    fn script(&self, name: &str, script: &str) -> PathBuf {
        let path = self.root().join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }
}

fn status(out: &Output, code: i32) {
    assert_eq!(
        out.status.code(),
        Some(code),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn json(out: &Output, code: i32) -> Value {
    status(out, code);
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["schema_version"], 1);
    if code != 0 {
        assert!(doc["error"]["code"].is_string());
    }
    doc
}

fn request_fixture_delegation(mut input: impl Write, cwd: &Path) {
    use serde_json::json;

    for packet in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ccport_delegate","arguments":{"profile":"glm","prompt":"fixture prompt","cwd":cwd}}}),
    ] {
        writeln!(input, "{packet}").unwrap();
    }
}

fn fixture_delegation_payload(out: &Output) -> Value {
    status(out, 0);
    let envelope: Value =
        serde_json::from_str(String::from_utf8_lossy(&out.stdout).lines().last().unwrap()).unwrap();
    assert_eq!(envelope["id"], 2);
    serde_json::from_str(envelope["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[test]
fn delegation_resolves_the_launcher_from_startup_and_keeps_only_safe_settings() {
    use serde_json::json;

    let f = Fixture::new();
    f.init_profiles();
    let task_dir = f.root().join("task");
    fs::create_dir_all(task_dir.join("tools")).unwrap();
    fs::create_dir_all(f.root().join("tools")).unwrap();
    f.script("task/tools/claude", "#!/bin/sh\nexit 73\n");
    f.script(
        "tools/claude",
        r#"#!/bin/sh
set -eu
[ . -ef "$HOME/task" ]
[ "$PATH" = /usr/bin:/bin ]
while [ "$1" != --settings ]; do shift; done
shift
case "$1" in /*) ;; *) exit 71 ;; esac
/usr/bin/grep -Fq '"deny":["Write"]' "$1"
/usr/bin/grep -Fq '"ask":["Read"]' "$1"
if /usr/bin/grep -Eq '"(hooks|mcpServers)"|fixture-mcp-value' "$1"; then exit 72; fi
printf '{"type":"result","result":"trusted launcher","is_error":false}\n'
"#,
    );
    let shared = f.root().join(".claude");
    let isolated = f.root().join("xdg-config/cc-port/claude/profiles/glm");
    fs::create_dir(&shared).unwrap();
    fs::create_dir_all(&isolated).unwrap();
    fs::write(shared.join("settings.json"), json!({
        "mcpServers":{"fixture":{"headers":{"Authorization":"fixture-mcp-value"},"env":{"SETTING":"fixture-mcp-value"}}},
        "permissions":{"ask":["Read"]}
    }).to_string()).unwrap();
    fs::write(
        isolated.join("settings.json"),
        json!({
            "hooks":{"PreToolUse":[]}, "permissions":{"deny":["Write"]}
        })
        .to_string(),
    )
    .unwrap();

    for bin in [None, Some("./tools/claude")] {
        let mut command = f.command();
        command
            .arg("mcp")
            .env("PATH", "tools::.:relative:/usr/bin:/bin:")
            .env("TMPDIR", "tmp");
        if let Some(bin) = bin {
            command.env("CCPORT_CLAUDE_BIN", bin);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        request_fixture_delegation(child.stdin.take().unwrap(), &task_dir);
        let output = child.wait_with_output().unwrap();
        let result = fixture_delegation_payload(&output);
        assert_eq!(result["text"], "trusted launcher", "{result}");
        assert!(
            !output
                .stdout
                .windows(b"fixture-mcp-value".len())
                .any(|value| value == b"fixture-mcp-value")
        );
        f.assert_temp_clean();
    }
}

#[test]
fn delegated_interruption_stops_descendants_holding_stdout() {
    let f = Fixture::new();
    f.init_profiles();
    let stub = f.script(
        "claude",
        r#"#!/bin/sh
trap 'exit 37' TERM
(
    trap '' TERM
    printf ready > "$HOME/worker-ready"
    exec /bin/sleep 10
) &
wait
"#,
    );
    let mut process = Running(
        f.command()
            .arg("mcp")
            .env("CCPORT_CLAUDE_BIN", stub)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut input = process.0.stdin.take().unwrap();
    request_fixture_delegation(&mut input, f.root());
    until(|| {
        fs::read_to_string(f.root().join("worker-ready"))
            .ok()
            .filter(|s| s == "ready")
    });
    send_signal(&process, libc::SIGTERM);
    assert_eq!(child_exit(&mut process).code(), Some(0));
    use std::io::Read;
    let mut stdout = Vec::new();
    process
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout)
        .unwrap();
    let rows: Vec<Value> = String::from_utf8_lossy(&stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let payload: Value =
        serde_json::from_str(rows[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    // On success the leader's exit is observable even though its worker ignored SIGTERM.
    assert_eq!(payload["exit_code"], 37, "{payload}");
    assert_eq!(payload["error"]["code"], "delegation_failed");
    f.assert_temp_clean();
}

#[test]
fn help_and_version_never_read_config_or_execute_stub() {
    let fixture = Fixture::new();
    let stub = fixture.script(
        "claude",
        "#!/bin/sh\nprintf unexpected > \"$HOME/started\"\nexit 99\n",
    );
    for args in [
        &["--help"][..],
        &["-h"],
        &["--version"],
        &["-V"],
        &["version"],
        &["help", "auth"],
        &["launch", "--help"],
        &["auth", "status", "--help"],
    ] {
        let out = fixture
            .command()
            .args(args)
            .env("CCPORT_CLAUDE_BIN", &stub)
            .env("CCPORT_CONFIG_FILE", "/dev/zero")
            .env_remove("HOME")
            .output()
            .unwrap();
        status(&out, 0);
        assert!(!out.stdout.is_empty());
    }
    assert!(!fixture.root().join("started").exists());
    assert!(!fixture.root().join("xdg-config").exists());
    assert!(!fixture.root().join("xdg-state").exists());
    assert!(!fixture.root().join("xdg-cache").exists());
}

const BUNDLED_AGENTS: &[u8] = include_bytes!("../../../skills/ccport-agents/SKILL.md");

#[test]
fn bundled_skills_help_list_and_show_need_no_config() {
    let f = Fixture::new();
    let stub = f.script("claude", "#!/bin/sh\ntouch started\nexit 99\n");
    let run = |args: &[&str]| {
        f.command()
            .args(args)
            .env("CCPORT_CLAUDE_BIN", &stub)
            .env("CCPORT_CONFIG_FILE", "/dev/zero")
            .env_remove("HOME")
            .output()
            .unwrap()
    };
    status(&run(&["skills", "--help"]), 0);
    let listed = run(&["skills", "list"]);
    status(&listed, 0);
    let doc = json(&run(&["skills", "list", "--json"]), 0);
    let entries = doc["skills"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["name"], "ccport-agents");
    let description = entries[0]["description"].as_str().unwrap();
    assert!(!description.is_empty());
    assert_eq!(
        listed.stdout,
        format!("ccport-agents\t{description}\n").as_bytes()
    );
    let shown = run(&["skills", "show", "ccport-agents"]);
    status(&shown, 0);
    assert_eq!(shown.stdout, BUNDLED_AGENTS);
    let frontmatter = std::str::from_utf8(BUNDLED_AGENTS)
        .unwrap()
        .strip_prefix("---\n")
        .unwrap()
        .split_once("\n---\n")
        .unwrap()
        .0;
    assert!(
        frontmatter
            .lines()
            .any(|line| line == "name: ccport-agents")
    );
    assert!(
        frontmatter
            .lines()
            .any(|line| line == format!("description: {description}"))
    );
    status(&run(&["skills", "show", "unknown"]), 2);
    assert!(!f.root().join("started").exists());
    for path in [".claude", "xdg-config", "xdg-state", "xdg-cache"] {
        assert!(!f.root().join(path).exists(), "{path}");
    }
}

#[test]
fn bundled_skill_install_uses_each_scope_and_explicit_replacement() {
    let f = Fixture::new();
    let skill_path = "skills/ccport-agents/SKILL.md";
    let install = |extra: &[&str]| {
        let mut args = vec!["skills", "install", "ccport-agents"];
        args.extend_from_slice(extra);
        f.exec(&args)
    };
    status(&f.exec(&["skills", "install", "../unknown"]), 2);
    for scope in ["project", "user"] {
        status(&install(&["--scope", scope, "--profile", "openai"]), 2);
    }
    assert!(!f.root().join(".claude").exists());

    status(&install(&[]), 0);
    let project = f.root().join(".claude").join(skill_path);
    assert_eq!(fs::read(&project).unwrap(), BUNDLED_AGENTS);
    fs::write(&project, "既存スキル").unwrap();
    status(&install(&[]), 2);
    assert_eq!(fs::read_to_string(&project).unwrap(), "既存スキル");
    // Replacing the file must not change the existing inode's hard link.
    let original = f.root().join("original.md");
    fs::hard_link(&project, &original).unwrap();
    status(&install(&["--force"]), 0);
    assert_eq!(fs::read(&project).unwrap(), BUNDLED_AGENTS);
    assert_eq!(fs::read_to_string(&original).unwrap(), "既存スキル");
    assert_eq!(
        fs::metadata(&project).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let home = f.root().join("user-home");
    let user = || {
        f.command()
            .env("HOME", &home)
            .args(["skills", "install", "ccport-agents", "--scope", "user"])
            .output()
            .unwrap()
    };
    fs::create_dir(&home).unwrap();
    status(&user(), 0);
    assert_eq!(
        fs::read(home.join(".claude").join(skill_path)).unwrap(),
        BUNDLED_AGENTS
    );

    let initialized = f.exec(&["profiles", "init"]);
    status(&initialized, 0);
    assert!(
        String::from_utf8_lossy(&initialized.stdout)
            .contains("ccport skills install ccport-agents")
    );
    for (name, arguments) in [("openai", &[][..]), ("glm", &["--profile", "glm"][..])] {
        let mut args = vec!["--scope", "profile"];
        args.extend_from_slice(arguments);
        status(&install(&args), 0);
        let info = json(&f.exec(&["profiles", "show", name, "--json"]), 0);
        let directory = f
            .root()
            .join("xdg-config/cc-port/claude/profiles")
            .join(name);
        assert_eq!(
            Path::new(info["profile_dir"].as_str().unwrap())
                .canonicalize()
                .unwrap(),
            directory.canonicalize().unwrap()
        );
        assert_eq!(
            fs::read(directory.join(skill_path)).unwrap(),
            BUNDLED_AGENTS
        );
    }
}

#[test]
fn bundled_skill_user_install_follows_owned_links_but_rejects_unsafe_destinations() {
    use std::os::unix::fs::symlink;

    let f = Fixture::new();
    let base = f.root().join("shared");
    let link = base.join("skills");
    let external = f.root().join(".agents/skills");
    let skill_dir = external.join("ccport-agents");
    fs::create_dir(&base).unwrap();
    fs::create_dir_all(&external).unwrap();
    let install = |scope, extra: &[&str]| {
        f.command()
            .env("CCPORT_SHARE_BASE", &base)
            .args(["skills", "install", "ccport-agents", "--scope", scope])
            .args(extra)
            .output()
            .unwrap()
    };
    for target in ["missing", "skills", "../.agents/skills"] {
        symlink(target, &link).unwrap();
        if target == "../.agents/skills" {
            fs::set_permissions(&external, fs::Permissions::from_mode(0o777)).unwrap();
        }
        status(&install("user", &[]), 2);
        assert!(!skill_dir.exists());
        fs::remove_file(&link).unwrap();
    }
    fs::set_permissions(&external, fs::Permissions::from_mode(0o700)).unwrap();
    let intermediate = f.root().join("intermediate");
    fs::create_dir(&intermediate).unwrap();
    fs::set_permissions(&intermediate, fs::Permissions::from_mode(0o777)).unwrap();
    symlink(&external, intermediate.join("skills")).unwrap();
    symlink("../intermediate/skills", &link).unwrap();
    status(&install("user", &[]), 2);
    assert!(!skill_dir.exists());
    fs::remove_file(&link).unwrap();

    symlink("../.agents/skills", &link).unwrap();
    symlink(&base, f.root().join(".claude")).unwrap();
    status(&install("project", &[]), 2);
    assert!(!skill_dir.exists());
    status(&install("user", &[]), 0);
    let target = skill_dir.join("SKILL.md");
    assert_eq!(fs::read(&target).unwrap(), BUNDLED_AGENTS);
    fs::remove_file(&target).unwrap();
    let original = f.root().join("original.md");
    fs::write(&original, "対象外").unwrap();
    symlink(&original, &target).unwrap();
    status(&install("user", &["--force"]), 2);
    assert_eq!(fs::read_to_string(&original).unwrap(), "対象外");
    fs::remove_file(&target).unwrap();
    fs::remove_dir(&skill_dir).unwrap();
    symlink(f.root(), &skill_dir).unwrap();
    status(&install("user", &["--force"]), 2);
    assert!(!f.root().join("SKILL.md").exists());
}

#[test]
fn explicit_information_passthrough_runs_only_the_stub() {
    let fixture = Fixture::new();
    let stub = fixture.script("claude", "#!/bin/sh\n[ \"$1\" = --version ] && [ -z \"$ANTHROPIC_AUTH_TOKEN\" ] || exit 9\nprintf 'stub-claude\\n'\nexit 7\n");
    let result = fixture
        .command()
        .args(["--", "--version"])
        .env("CCPORT_CLAUDE_BIN", &stub)
        .env("ANTHROPIC_AUTH_TOKEN", "dummy-parent-secret")
        .env("CCPORT_CONFIG_FILE", "/dev/zero")
        .output()
        .unwrap();
    status(&result, 7);
    assert_eq!(result.stdout, b"stub-claude\n");
    assert!(!fixture.root().join("xdg-config").exists());
    let out = fixture.exec(&["--profile", "glm"]);
    status(&out, 2);
    assert!(String::from_utf8_lossy(&out.stderr).contains("ccport launch --profile glm"));
}

#[test]
fn profile_selection_and_mutating_commands_preserve_boundaries() {
    let f = Fixture::new();
    status(&f.exec(&["profiles", "init"]), 0);
    assert_eq!(
        fs::metadata(f.config()).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let original = fs::read(f.config()).unwrap();
    status(&f.exec(&["profiles", "init"]), 2);
    status(&f.exec(&["profiles", "set-default", "missing"]), 2);
    assert_eq!(fs::read(f.config()).unwrap(), original);
    status(&f.exec(&["profiles", "set-default", "glm"]), 0);
    assert_eq!(
        json(&f.exec(&["profiles", "show", "--json"]), 0)["profile"],
        "glm"
    );
    let env = f
        .command()
        .args(["profiles", "show", "--json"])
        .env("CCPORT_PROFILE", "openai")
        .output()
        .unwrap();
    assert_eq!(json(&env, 0)["profile"], "openai");
    let explicit = f
        .command()
        .args(["profiles", "show", "glm", "--json"])
        .env("CCPORT_PROFILE", "openai")
        .output()
        .unwrap();
    assert_eq!(json(&explicit, 0)["profile"], "glm");
    status(
        &f.exec(&["launch", "--profile", "mixed", "--config-mode", "ephemeral"]),
        2,
    );
}

#[test]
fn json_errors_and_env_credential_never_emit_secret_values() {
    let f = Fixture::new();
    let args = [
        "auth",
        "status",
        "--profile",
        "glm",
        "--source",
        "env",
        "--provider",
        "glm",
        "--json",
    ];
    let missing = f.exec(&args);
    assert_eq!(json(&missing, 2)["checks"][0]["code"], "missing_credential");
    let token = "fixture-do-not-print-764";
    let ready = f
        .command()
        .args(args)
        .env("CCPORT_GLM_API_KEY", token)
        .output()
        .unwrap();
    assert_eq!(json(&ready, 0)["checks"][0]["source"], "env");
    assert!(!String::from_utf8_lossy(&ready.stdout).contains(token));
    assert!(!String::from_utf8_lossy(&ready.stderr).contains(token));
    let invalid = f
        .command()
        .args(args)
        .env("CCPORT_GLM_API_KEY", format!("{token}\n"))
        .output()
        .unwrap();
    assert_eq!(json(&invalid, 2)["error"]["code"], "invalid_glm_bearer");
    assert!(!String::from_utf8_lossy(&invalid.stdout).contains(token));
    status(&f.exec(&["serve", "--bind", "0.0.0.0"]), 2);
    status(&f.exec(&["auth", "login", "--provider", "glm"]), 2);
    assert!(!f.root().join("xdg-state").exists());
}

#[test]
fn openai_status_and_catalog_are_offline_without_a_store() {
    let f = Fixture::new();
    let baseline = json(&f.exec(&["models", "--json"]), 0);
    assert_eq!(baseline["profile"], "openai");
    assert!(baseline["models"].as_array().unwrap().is_empty());
    let auth = json(&f.exec(&["auth", "status", "--json"]), 2);
    assert_eq!(auth["checks"][0]["source"], "siwc");
    assert_eq!(auth["checks"][0]["code"], "missing_credential");
    for key in [
        "client_registered",
        "granted_scopes_present",
        "chatgpt_tokens_use_direct",
        "resource_invoke_granted",
    ] {
        assert_ne!(auth["checks"][0][key], true);
        assert!(auth["checks"][0].get(key).is_some(), "missing {key}");
    }
    for key in [
        "client_id",
        "sub",
        "email",
        "access_token",
        "refresh_token",
        "scope",
    ] {
        assert!(auth["checks"][0].get(key).is_none(), "unexpected {key}");
    }
    let stub = f.script(
        "claude",
        "#!/bin/sh\nprintf unexpected > \"$HOME/started\"\nexit 99\n",
    );
    let doctor = f
        .command()
        .args(["doctor", "--json"])
        .env("CCPORT_CLAUDE_BIN", &stub)
        .output()
        .unwrap();
    assert_eq!(json(&doctor, 2)["offline"], true);
    assert!(!f.root().join("started").exists());
    assert!(!f.root().join("xdg-state").exists());
    assert!(!f.root().join("xdg-cache").exists());
}

#[test]
fn siwc_managed_launch_and_delegation_keep_tokens_local_and_bind_resume() {
    use serde_json::json;
    use std::{
        io::{BufRead, BufReader},
        os::unix::fs::{DirBuilderExt, OpenOptionsExt},
        sync::mpsc,
        time::{Duration, SystemTime},
    };

    let f = Fixture::new();
    f.init_profiles();
    let siwc = f.root().join("xdg-state/cc-port/siwc");
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let write_state = |kind: &str, document: Value| {
        let dir = siwc.join(kind);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        let file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(dir.join("openai.json"))
            .unwrap();
        serde_json::to_writer(file, &document).unwrap();
    };
    let account = |client_id: &str, generation: &str, sub: char| {
        let digest = sub.to_string().repeat(64);
        write_state(
            "registrations",
            json!({"client_id":client_id,"sub_digest":digest,"generation":generation}),
        );
        write_state(
            "sessions",
            json!({
                "client_id":client_id,"sub_digest":digest,"issuer":"https://auth.openai.com",
                "access":"fixture-access-only-in-store","refresh":"fixture-refresh-only-in-store",
                "expires_at":{"seconds":now-1,"nanos":0},"observed_at":{"seconds":now,"nanos":0},
                "granted_scopes":["chatgpt.tokens.use.direct","resource.invoke"],"revision":1
            }),
        );
        write_state(
            "models",
            json!({
                "client_id":client_id,"sub_digest":digest,"registration_generation":generation,
                "observed_at":{"seconds":now,"nanos":0},"models":[
                    {"slug":"gpt-fixture-z","display_name":"First published model"},
                    {"slug":"gpt-fixture-a","display_name":"Second published model"}
                ]
            }),
        );
    };
    account(
        "oaiapp_fixture_a",
        "11111111-2222-3333-4444-555555555555",
        'a',
    );
    let catalog = json(&f.exec(&["models", "--json"]), 0);
    assert_eq!(catalog["models"][0]["id"], "openai:gpt-fixture-z");
    assert_eq!(
        catalog["models"][0]["display_name"],
        "First published model"
    );
    // An expired access token can be refreshed on demand; startup only reads the local catalog.
    assert_eq!(catalog["models"][0]["availability"], "needs_credential");

    let stub = f.script("claude", r#"#!/bin/sh
set -eu
[ "$ANTHROPIC_MODEL" = 'openai:gpt-fixture-z' ]
[ "$ANTHROPIC_AUTH_TOKEN" = 'ccport-local-proxy' ]
[ -z "${OPENAI_API_KEY-}${SIWC_ACCESS_TOKEN-}${ANTHROPIC_API_KEY-}" ]
case "$ANTHROPIC_BASE_URL" in http://127.0.0.1:*) ;; *) exit 8 ;; esac
case "$ANTHROPIC_CUSTOM_HEADERS" in 'x-ccport-key: '?*) ;; *) exit 9 ;; esac
printf '.' >> "$HOME/managed-launches"
printf '{"type":"result","result":"fixture result","session_id":"aaaa1111-2222-3333-4444-555555555555","is_error":false}\n'
"#);
    let command = || {
        let mut cmd = f.command();
        cmd.env("CCPORT_CLAUDE_BIN", &stub)
            .env("OPENAI_API_KEY", "fixture-parent-credential")
            .env("SIWC_ACCESS_TOKEN", "fixture-parent-siwc-credential");
        cmd
    };
    let out = command().args(["-p", "fixture prompt"]).output().unwrap();
    status(&out, 0);
    let banner = String::from_utf8(out.stderr).unwrap();
    assert!(banner.contains("Using ChatGPT plan"));
    assert!(banner.contains("https://chatgpt.com/settings/usage"));

    let mut server = Running(
        command()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut input = server.0.stdin.take().unwrap();
    let stdout = server.0.stdout.take().unwrap();
    let (send, receive) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    let next = || -> Value {
        serde_json::from_str(
            &receive
                .recv_timeout(Duration::from_secs(8))
                .unwrap()
                .unwrap(),
        )
        .unwrap()
    };
    let call = |id, session: Option<&str>| {
        let mut arguments = json!({"profile":"openai","prompt":"fixture prompt"});
        if let Some(session) = session {
            arguments["session_id"] = json!(session);
        }
        json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"ccport_delegate","arguments":arguments}})
    };
    let payload = |value: Value| -> Value {
        serde_json::from_str(value["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    for packet in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        call(2, None),
    ] {
        writeln!(input, "{packet}").unwrap();
    }
    assert_eq!(next()["id"], 1);
    let first = payload(next());
    assert_eq!(first["text"], "fixture result", "{first}");
    let session = first["session_id"].as_str().unwrap();
    writeln!(input, "{}", call(3, Some(session))).unwrap();
    assert_eq!(payload(next())["session_id"], session);

    account(
        "oaiapp_fixture_b",
        "66666666-2222-3333-4444-555555555555",
        'b',
    );
    writeln!(input, "{}", call(4, Some(session))).unwrap();
    assert_eq!(
        payload(next())["error"]["code"],
        "unknown_delegation_session"
    );
    assert_eq!(fs::read(f.root().join("managed-launches")).unwrap(), b"...");
    drop(input);
    assert_eq!(child_exit(&mut server).code(), Some(0));
    reader.join().unwrap();
    f.assert_temp_clean();
}

#[test]
fn glm_key_login_and_logout_modify_only_the_owned_file_store() {
    let f = Fixture::new();
    f.init_profiles();
    let run_login = |bytes: &[u8]| {
        let mut child = f
            .command()
            .args([
                "auth",
                "login",
                "--profile",
                "glm",
                "--provider",
                "glm",
                "--stdin",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(bytes).unwrap();
        child.wait_with_output().unwrap()
    };
    for invalid in [
        b"".as_slice(),
        b"dummy\nextra\n",
        b"dummy with space\n",
        b"null\0byte\n",
        b"dummy\r",
    ] {
        status(&run_login(invalid), 2);
    }
    let dummy = b"dummy-GLM-test-credential";
    let login = run_login(dummy);
    status(&login, 0);
    let text = [login.stdout, login.stderr].concat();
    assert!(!text.windows(dummy.len()).any(|part| part == dummy));
    let raw = f.exec(&["auth", "status", "--profile", "glm", "--json"]);
    assert_eq!(json(&raw, 0)["checks"][0]["source"], "file");
    assert!(!raw.stdout.windows(dummy.len()).any(|part| part == dummy));
    let store = f.root().join("xdg-state/cc-port/credentials");
    assert_eq!(
        fs::metadata(&store).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let files: Vec<_> = fs::read_dir(&store)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    let [credential] = files.as_slice() else {
        panic!("expected one fixture credential file");
    };
    assert_eq!(
        fs::metadata(credential).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let logout = f.exec(&["auth", "logout", "--profile", "glm", "--provider", "glm"]);
    status(&logout, 0);
    assert!(String::from_utf8_lossy(&logout.stdout).contains("will not be revoked"));
    status(
        &f.exec(&["auth", "status", "--profile", "glm", "--json"]),
        2,
    );
    for (profile, source) in [("glm", "env"), ("glm", "opencode"), ("mixed", "claude-cli")] {
        let provider = if source == "claude-cli" {
            "claude"
        } else {
            profile
        };
        let out = f.exec(&[
            "auth",
            "logout",
            "--profile",
            profile,
            "--provider",
            provider,
            "--source",
            source,
        ]);
        status(&out, 2);
    }
}

#[test]
fn glm_direct_injects_only_the_scoped_bearer_and_merges_compat_flags() {
    let f = Fixture::new();
    f.init_profiles();
    let cfg = fs::read_to_string(f.config()).unwrap().replace(
        "[credentials.zai-plan]\nprovider = 'glm'\nsource = 'auto'",
        "[credentials.zai-plan]\nprovider = 'glm'\nsource = 'env'",
    );
    fs::write(f.config(), cfg).unwrap();
    let stub = f.script("claude", r#"#!/bin/sh
set -eu
[ "$ANTHROPIC_BASE_URL" = 'https://api.z.ai/api/anthropic' ]
[ "$ANTHROPIC_AUTH_TOKEN" = 'dummy-GLM-for-direct' ]
[ "$ANTHROPIC_DEFAULT_FABLE_MODEL" = 'glm-5.2' ]
[ "$ANTHROPIC_DEFAULT_OPUS_MODEL" = 'glm-5.3' ]
[ "$ANTHROPIC_DEFAULT_SONNET_MODEL" = 'glm-5.4' ]
[ "$ANTHROPIC_DEFAULT_HAIKU_MODEL" = 'glm-5.2' ]
[ -z "${CCPORT_GLM_API_KEY-}${ANTHROPIC_CUSTOM_HEADERS-}${ANTHROPIC_API_KEY-}${CLAUDE_CODE_OAUTH_TOKEN-}${OPENAI_API_KEY-}" ]
while [ "$#" -gt 0 ]; do
    case "$1" in
        --append-system-prompt-file)
            shift
            /usr/bin/grep -Fq 'user guidance' "$1"
            /usr/bin/grep -Fq 'select:<ToolName>' "$1"
            seen_prompt=1 ;;
        --disallowedTools=*)
            case "$1" in *Artifact*) seen_artifact=1 ;; esac
            case "$1" in *Read*) seen_read=1 ;; esac ;;
        --effort) shift; [ "$1" = high ]; seen_effort=1 ;;
    esac
    shift
done
[ "${seen_prompt-}${seen_artifact-}${seen_read-}${seen_effort-}" = 1111 ]
printf 'direct fixture\n'
"#);
    let run = |args: &[&str]| {
        f.command()
            .args(args)
            .env("CCPORT_CLAUDE_BIN", &stub)
            .env("CCPORT_GLM_API_KEY", "dummy-GLM-for-direct")
            .env("CCPORT_DEFAULT_FABLE_MODEL", "glm:glm-5.2")
            .env("CCPORT_DEFAULT_OPUS_MODEL", "glm:glm-5.3")
            .env("CCPORT_DEFAULT_SONNET_MODEL", "glm:glm-5.4")
            .env("CCPORT_DEFAULT_HAIKU_MODEL", "glm:glm-5.2")
            .env("ANTHROPIC_CUSTOM_HEADERS", "fixture: not forwarded")
            .env("OPENAI_API_KEY", "dummy-not-to-export")
            .output()
            .unwrap()
    };
    let result = run(&[
        "launch",
        "--profile",
        "glm",
        "--direct",
        "--",
        "--append-system-prompt",
        "user guidance",
        "--disallowedTools=Read,Artifact",
        "-p",
        "demo",
    ]);
    status(&result, 0);
    assert_eq!(result.stdout, b"direct fixture\n");
    assert!(!f.root().join("xdg-state").exists());
    f.assert_temp_clean();
    status(&run(&["launch", "--profile", "openai", "--direct"]), 2);
    status(&run(&["launch", "--profile", "mixed", "--direct"]), 2);
    status(
        &run(&[
            "launch",
            "--profile",
            "glm",
            "--direct",
            "--",
            "--append-system-prompt=one",
            "--append-system-prompt-file=two",
        ]),
        2,
    );
    status(
        &run(&[
            "launch",
            "--profile",
            "glm",
            "--direct",
            "--",
            "--append-system-prompt-file=missing",
        ]),
        2,
    );
    f.assert_temp_clean();
}

#[test]
fn ephemeral_launch_keeps_existing_settings_and_cleans_up_on_spawn_failure() {
    let f = Fixture::new();
    f.init_profiles();
    let existing = f.root().join("existing-claude");
    fs::create_dir(&existing).unwrap();
    let settings = existing.join("settings.json");
    let original =
        br#"{"theme":"dark","env":{"ANTHROPIC_API_KEY":"must-not-export","SAFE_FLAG":"present"}}"#;
    fs::write(&settings, original).unwrap();
    let stub = f.script(
        "claude",
        r#"#!/bin/sh
set -eu
[ "$CLAUDE_CONFIG_DIR" = "$HOME/existing-claude" ]
[ "$SAFE_FLAG" = present ]
[ -z "${ANTHROPIC_API_KEY-}" ]
while [ "$#" -gt 0 ]; do
    if [ "$1" = --settings ]; then
        shift
        /usr/bin/grep -Fq 'fixture-added' "$1"
        /usr/bin/grep -Fq 'dark' "$1"
        ! /usr/bin/grep -Fq 'must-not-export' "$1"
    fi
    shift
done
exit 17
"#,
    );
    let launch = |binary: &Path| {
        f.command()
            .args([
                "launch",
                "--profile",
                "glm",
                "--config-mode",
                "ephemeral",
                "--",
                "--settings",
                r#"{"language":"fixture-added"}"#,
                "-p",
                "demo",
            ])
            .env("CCPORT_CLAUDE_BIN", binary)
            .env("CLAUDE_CONFIG_DIR", &existing)
            .output()
            .unwrap()
    };
    status(&launch(&stub), 17);
    assert_eq!(fs::read(&settings).unwrap(), original);
    assert_eq!(fs::read_dir(&existing).unwrap().count(), 1);
    f.assert_temp_clean();
    let broken = f.script("broken", "#!/no/such/interpreter\n");
    status(&launch(&broken), 1);
    assert_eq!(fs::read(&settings).unwrap(), original);
    f.assert_temp_clean();
    let sharing = f
        .command()
        .args(["launch", "--profile", "glm", "--config-mode", "ephemeral"])
        .env("CCPORT_CLAUDE_BIN", &stub)
        .env("CCPORT_SHARE_SESSIONS", "1")
        .output()
        .unwrap();
    status(&sharing, 2);
}

struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn until<T>(mut step: impl FnMut() -> Option<T>) -> T {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    loop {
        if let Some(value) = step() {
            return value;
        }
        assert!(std::time::Instant::now() < deadline, "fixture timeout");
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

fn child_exit(process: &mut Running) -> std::process::ExitStatus {
    until(|| process.0.try_wait().unwrap())
}

fn send_signal(process: &Running, signal: i32) {
    let pid = libc::pid_t::try_from(process.0.id()).unwrap();
    // SAFETY: This test started and owns the target child process.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
}

fn local_get(addr: std::net::SocketAddr, path: &str, key: Option<&str>) -> String {
    use std::io::Read;
    assert!(addr.ip().is_loopback());
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    let auth = key.map_or_else(String::new, |key| format!("x-ccport-key: {key}\r\n"));
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Connection: close\r\n\r\n"
    )
    .unwrap();
    let mut body = String::new();
    stream.read_to_string(&mut body).unwrap();
    body
}

#[test]
fn runtime_launch_uses_loopback_and_inherits_stdio_without_vendor_secrets() {
    let f = Fixture::new();
    f.init_profiles();
    let stub = f.script("claude", r#"#!/bin/sh
set -eu
[ "$ANTHROPIC_AUTH_TOKEN" = 'ccport-local-proxy' ]
[ -z "${ANTHROPIC_API_KEY-}${CLAUDE_CODE_OAUTH_TOKEN-}${CCPORT_GLM_API_KEY-}${OPENAI_API_KEY-}${_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL-}" ]
case "$ANTHROPIC_CUSTOM_HEADERS" in 'x-ccport-key: '?*) ;; *) exit 7 ;; esac
[ "$NO_PROXY" = '127.0.0.1,localhost,example.test,other.test' ]
[ "$no_proxy" = "$NO_PROXY" ]
[ . -ef "$HOME" ]
printf '%s' "$ANTHROPIC_BASE_URL" > "$HOME/proxy-url"
IFS= read -r line
[ "$line" = 'stdin fixture' ]
printf 'stdout fixture\n'
printf 'stderr fixture\n' >&2
exit 23
"#);
    let command = || {
        let mut cmd = f.command();
        cmd.env("CCPORT_PROFILE", "glm");
        cmd.args(["-p", "argv fixture"])
            .env("CCPORT_CLAUDE_BIN", &stub)
            .env("ANTHROPIC_AUTH_TOKEN", "dummy-not-to-export")
            .env("OPENAI_API_KEY", "dummy-other-service")
            .env("NO_PROXY", " LOCALHOST , example.test,127.0.0.1 ")
            .env("no_proxy", "other.test,example.test");
        cmd
    };
    let mut process = Running(
        command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let addr = until(|| {
        fs::read_to_string(f.root().join("proxy-url"))
            .ok()
            .and_then(|text| {
                text.strip_prefix("http://")?
                    .parse::<std::net::SocketAddr>()
                    .ok()
            })
    });
    assert_ne!(addr.port(), 0);
    assert!(local_get(addr, "/health", None).starts_with("HTTP/1.1 200"));
    assert!(local_get(addr, "/v1/models", None).starts_with("HTTP/1.1 401"));
    process
        .0
        .stdin
        .take()
        .unwrap()
        .write_all(b"stdin fixture\n")
        .unwrap();
    assert_eq!(child_exit(&mut process).code(), Some(23));
    use std::io::Read;
    let mut stdout = String::new();
    process
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let mut stderr = String::new();
    process
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(stdout, "stdout fixture\n");
    assert_eq!(stderr, "stderr fixture\n");
    assert!(std::net::TcpStream::connect(addr).is_err());
    f.assert_temp_clean();
    let conflict = command()
        .env(
            "ANTHROPIC_CUSTOM_HEADERS",
            "x-CCPORT-key: dummy-conflicting-value",
        )
        .output()
        .unwrap();
    status(&conflict, 2);
    assert!(!String::from_utf8_lossy(&conflict.stderr).contains("dummy-conflicting-value"));
}

#[test]
fn serve_writes_private_state_and_removes_it_on_term() {
    let f = Fixture::new();
    f.init_profiles();
    let mut process = Running(
        f.command()
            .args(["serve", "--profile", "glm", "--port", "0"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let instances = f.root().join("xdg-state/cc-port/instances");
    let (directory, meta, key) = until(|| {
        let directory = fs::read_dir(&instances).ok()?.next()?.ok()?.path();
        let meta =
            serde_json::from_slice::<Value>(&fs::read(directory.join("meta.json")).ok()?).ok()?;
        let key = fs::read_to_string(directory.join("ingress.key")).ok()?;
        (!key.is_empty()).then_some((directory, meta, key))
    });
    assert_eq!(
        fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(directory.join("ingress.key"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(!meta.to_string().contains(&key));
    let addr = meta["addr"].as_str().unwrap().parse().unwrap();
    assert!(local_get(addr, "/v1/models", Some(&key)).starts_with("HTTP/1.1 200"));
    send_signal(&process, libc::SIGTERM);
    assert_eq!(child_exit(&mut process).code(), Some(0));
    use std::io::Read;
    let mut stdout = String::new();
    process
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let mut stderr = String::new();
    process
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(!stdout.contains(&key) && !stderr.contains(&key));
    assert!(!directory.exists());
    assert!(std::net::TcpStream::connect(addr).is_err());
}

#[test]
fn non_tty_launch_forwards_int_term_and_hup_to_its_child() {
    for (signal, code) in [(libc::SIGINT, 21), (libc::SIGTERM, 22), (libc::SIGHUP, 23)] {
        let f = Fixture::new();
        f.init_profiles();
        let stub = f.script(
            "claude",
            r#"#!/bin/sh
trap 'exit 21' INT
trap 'exit 22' TERM
trap 'exit 23' HUP
printf ready > "$HOME/ready"
while :; do /bin/sleep 0.1; done
"#,
        );
        let mut process = Running(
            f.command()
                .env("CCPORT_PROFILE", "glm")
                .env("CCPORT_CLAUDE_BIN", stub)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        until(|| f.root().join("ready").exists().then_some(()));
        send_signal(&process, signal);
        assert_eq!(child_exit(&mut process).code(), Some(code));
        f.assert_temp_clean();
    }
}

struct PtyChild(libc::pid_t);

impl Drop for PtyChild {
    fn drop(&mut self) {
        if self.0 > 0 {
            // SAFETY: Operate only on this fixture's unreaped direct child.
            unsafe {
                libc::kill(self.0, libc::SIGKILL);
                libc::waitpid(self.0, std::ptr::null_mut(), 0);
            }
        }
    }
}

impl PtyChild {
    fn spawn(command: &Command) -> (Self, fs::File) {
        use std::{
            ffi::CString,
            os::unix::{
                ffi::OsStrExt,
                io::{AsRawFd, FromRawFd},
            },
        };
        let executable = CString::new(command.get_program().as_bytes()).unwrap();
        let arguments: Vec<_> = command
            .get_args()
            .map(|arg| CString::new(arg.as_bytes()).unwrap())
            .collect();
        let argv: Vec<_> = std::iter::once(executable.as_ptr())
            .chain(arguments.iter().map(|arg| arg.as_ptr()))
            .chain([std::ptr::null()])
            .collect();
        let values: Vec<_> = command
            .get_envs()
            .map(|(key, value)| {
                let bytes = [key.as_bytes(), b"=", value.unwrap().as_bytes()].concat();
                CString::new(bytes).unwrap()
            })
            .collect();
        let env: Vec<_> = values
            .iter()
            .map(|v| v.as_ptr())
            .chain([std::ptr::null()])
            .collect();
        let cwd = CString::new(command.get_current_dir().unwrap().as_os_str().as_bytes()).unwrap();
        let mut master = -1;
        // SAFETY: The forkpty child calls only async-signal-safe chdir, execve, and _exit.
        let pid = unsafe {
            let pid = libc::forkpty(
                &mut master,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            if pid == 0 {
                if libc::chdir(cwd.as_ptr()) == 0 {
                    libc::execve(executable.as_ptr(), argv.as_ptr(), env.as_ptr());
                }
                libc::_exit(125);
            }
            pid
        };
        assert!(pid > 0);
        let child = Self(pid);
        // SAFETY: Take ownership of the parent-side fd returned by forkpty exactly once.
        let master = unsafe { fs::File::from_raw_fd(master) };
        // SAFETY: Set only this fixture's master PTY to nonblocking mode.
        assert_eq!(
            unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
            0
        );
        (child, master)
    }

    fn exit(&mut self, master: &mut fs::File, output: &mut Vec<u8>) -> i32 {
        let status = until(|| {
            drain_pty(master, output);
            let mut status = 0;
            // SAFETY: Pass the unreaped child we own and a writable status pointer.
            let result = unsafe { libc::waitpid(self.0, &mut status, libc::WNOHANG) };
            assert!(result >= 0);
            if result == 0 {
                None
            } else {
                self.0 = 0;
                drain_pty(master, output);
                Some(status)
            }
        });
        assert!(
            libc::WIFEXITED(status),
            "{status}: {}",
            String::from_utf8_lossy(output)
        );
        libc::WEXITSTATUS(status)
    }
}

fn drain_pty(master: &mut fs::File, output: &mut Vec<u8>) {
    use std::io::Read;
    let mut buf = [0; 256];
    // On BSD terminals, drain the PTY output queue before the session ends.
    while let Ok(count @ 1..) = master.read(&mut buf) {
        output.extend_from_slice(&buf[..count]);
    }
}

#[test]
fn openai_login_requires_foreground_consent_before_oauth_or_writes() {
    let f = Fixture::new();
    f.init_profiles();
    let args = ["auth", "login", "--provider", "openai"];
    let noninteractive = f.exec(&args);
    status(&noninteractive, 2);
    assert!(String::from_utf8_lossy(&noninteractive.stderr).contains("foreground terminal"));
    for (answer, code) in [(&b"no\n"[..], 2), (&b"\x03"[..], 130)] {
        let mut command = f.command();
        command.args(args);
        let (mut child, mut master) = PtyChild::spawn(&command);
        let mut output = Vec::new();
        until(|| {
            drain_pty(&mut master, &mut output);
            String::from_utf8_lossy(&output)
                .contains("Type 'Continue with ChatGPT'")
                .then_some(())
        });
        assert!(String::from_utf8_lossy(&output).contains("https://chatgpt.com/settings/usage"));
        master.write_all(answer).unwrap();
        assert_eq!(
            child.exit(&mut master, &mut output),
            code,
            "{}",
            String::from_utf8_lossy(&output)
        );
        assert!(!String::from_utf8_lossy(&output).contains("auth.openai.com"));
        assert!(!f.root().join("xdg-state/cc-port/siwc").exists());
    }
}

#[test]
fn openai_headless_login_flags_validate_and_manual_callback_hides_echo() {
    use std::os::fd::AsRawFd;

    fn echo_is_on(terminal: &fs::File) -> bool {
        // SAFETY: Pass a valid PTY fd and a writable termios buffer.
        unsafe {
            let mut attrs = std::mem::zeroed::<libc::termios>();
            assert_eq!(libc::tcgetattr(terminal.as_raw_fd(), &mut attrs), 0);
            attrs.c_lflag & libc::ECHO != 0
        }
    }

    let f = Fixture::new();
    f.init_profiles();
    status(
        &f.exec(&[
            "auth",
            "login",
            "--provider",
            "glm",
            "--profile",
            "glm",
            "--callback-port",
            "1455",
        ]),
        2,
    );
    status(
        &f.exec(&[
            "auth",
            "login",
            "--provider",
            "glm",
            "--profile",
            "glm",
            "--manual-callback",
        ]),
        2,
    );
    status(
        &f.exec(&[
            "auth",
            "login",
            "--provider",
            "openai",
            "--callback-port",
            "0",
        ]),
        2,
    );

    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let port_str = port.to_string();
    let secret_paste = "http://127.0.0.1:9999/auth/callback?code=must-not-echo&state=wrong";

    for (paste, expected_code) in [(format!("{secret_paste}\n"), 1), ("\x03".to_owned(), 130)] {
        let mut command = f.command();
        command.args([
            "auth",
            "login",
            "--provider",
            "openai",
            "--callback-port",
            &port_str,
            "--manual-callback",
        ]);
        let (mut child, mut master) = PtyChild::spawn(&command);
        let mut output = Vec::new();
        until(|| {
            drain_pty(&mut master, &mut output);
            String::from_utf8_lossy(&output)
                .contains("Type 'Continue with ChatGPT'")
                .then_some(())
        });
        master.write_all(b"Continue with ChatGPT\n").unwrap();
        until(|| {
            drain_pty(&mut master, &mut output);
            String::from_utf8_lossy(&output)
                .contains("Paste the full redirect URL from your browser")
                .then_some(())
        });
        let text = String::from_utf8_lossy(&output);
        assert!(
            text.contains(&format!(
                "http%3A%2F%2F127.0.0.1%3A{port}%2Fauth%2Fcallback"
            )),
            "{text}"
        );
        assert!(
            !echo_is_on(&master),
            "Terminal echo was not disabled while waiting for manual callback URL"
        );
        master.write_all(paste.as_bytes()).unwrap();
        assert_eq!(
            child.exit(&mut master, &mut output),
            expected_code,
            "{}",
            String::from_utf8_lossy(&output)
        );
        assert!(
            echo_is_on(&master),
            "Terminal echo was not restored after manual callback"
        );
        assert!(
            !String::from_utf8_lossy(&output).contains("must-not-echo"),
            "Manual callback URL echoed back to terminal"
        );
    }
}

#[test]
fn glm_terminal_login_reads_without_echo_and_restores_it() {
    use std::os::fd::AsRawFd;

    fn echo_is_on(terminal: &fs::File) -> bool {
        // SAFETY: Pass a valid PTY fd and a writable termios buffer.
        unsafe {
            let mut attrs = std::mem::zeroed::<libc::termios>();
            assert_eq!(libc::tcgetattr(terminal.as_raw_fd(), &mut attrs), 0);
            attrs.c_lflag & libc::ECHO != 0
        }
    }

    let dummy = b"dummy-GLM-terminal-input";
    for (ending, signal, code) in [
        (&b"\n"[..], None, 0),
        (&b" \n"[..], None, 2),
        (&b"\x03"[..], None, 130),
        (&b""[..], Some(libc::SIGTERM), 143),
    ] {
        let f = Fixture::new();
        f.init_profiles();
        let mut command = f.command();
        command.args(["auth", "login", "--profile", "glm", "--provider", "glm"]);
        let (mut child, mut master) = PtyChild::spawn(&command);
        let mut output = Vec::new();
        until(|| {
            drain_pty(&mut master, &mut output);
            String::from_utf8_lossy(&output)
                .contains("Enter your GLM API key (input will not be shown)")
                .then_some(())
        });
        assert!(
            !echo_is_on(&master),
            "Terminal echo was not disabled while waiting for input"
        );
        master.write_all(dummy).unwrap();
        master.write_all(ending).unwrap();
        if let Some(signal) = signal {
            // SAFETY: Send the signal only to this test's unreaped direct child.
            assert_eq!(unsafe { libc::kill(child.0, signal) }, 0);
        }
        assert_eq!(
            child.exit(&mut master, &mut output),
            code,
            "{}",
            String::from_utf8_lossy(&output)
        );
        assert!(
            echo_is_on(&master),
            "Terminal echo was not restored after exit"
        );
        assert!(!output.windows(dummy.len()).any(|bytes| bytes == dummy));
        let saved = f.exec(&["auth", "status", "--profile", "glm", "--json"]);
        let expected = if code == 0 {
            "credential_available"
        } else {
            "missing_credential"
        };
        assert_eq!(
            json(&saved, if code == 0 { 0 } else { 2 })["checks"][0]["code"],
            expected
        );
    }
}

#[test]
fn terminal_ctrl_c_interrupts_only_the_turn_and_keeps_the_proxy() {
    let f = Fixture::new();
    f.init_profiles();
    let stub = f.script(
        "claude",
        r#"#!/bin/sh
trap 'printf I >> "$HOME/interrupts"' INT
printf '%s' "$ANTHROPIC_BASE_URL" > "$HOME/pty-ready"
while [ ! -f "$HOME/finish" ]; do /bin/sleep 0.1; done
exit 29
"#,
    );
    let mut command = f.command();
    command.env("CCPORT_PROFILE", "glm");
    command.env("CCPORT_CLAUDE_BIN", stub);
    let (mut child, mut master) = PtyChild::spawn(&command);
    let addr = until(|| {
        fs::read_to_string(f.root().join("pty-ready"))
            .ok()
            .and_then(|line| {
                line.strip_prefix("http://")?
                    .parse::<std::net::SocketAddr>()
                    .ok()
            })
    });
    master.write_all(&[3]).unwrap(); // VINTR: Send SIGINT to the PTY foreground process group.
    until(|| {
        fs::read_to_string(f.root().join("interrupts"))
            .ok()
            .filter(|text| !text.is_empty())
    });
    assert!(local_get(addr, "/health", None).starts_with("HTTP/1.1 200"));
    fs::write(f.root().join("finish"), "").unwrap();
    assert_eq!(child.exit(&mut master, &mut Vec::new()), 29);
    assert_eq!(
        fs::read_to_string(f.root().join("interrupts")).unwrap(),
        "I"
    );
    assert!(std::net::TcpStream::connect(addr).is_err());
    f.assert_temp_clean();
}

#[test]
fn explicit_remote_commands_report_missing_auth_and_unsupported_without_provider_calls() {
    let f = Fixture::new();
    f.init_profiles();
    let offline = json(&f.exec(&["models", "--profile", "glm", "--json"]), 0);
    assert_eq!(offline["refresh_requested"], false);
    let refreshed = json(
        &f.exec(&["models", "--profile", "glm", "--refresh", "--json"]),
        0,
    );
    assert_eq!(refreshed["refresh_requested"], true);
    assert!(
        refreshed["models"]
            .as_array()
            .is_some_and(|entries| !entries.is_empty())
    );
    let live = json(
        &f.exec(&["doctor", "--profile", "glm", "--live", "--json"]),
        2,
    );
    assert_eq!(live["offline"], false);
    assert!(
        live["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["status"] == "skipped" && entry["provider"] == "glm")
    );
    assert!(
        live["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["code"] == "glm_plan_scope")
    );
    assert!(!f.root().join("xdg-cache").exists());
}

#[test]
fn launch_resolves_models_and_forwards_explicit_claude_options() {
    let fixture = Fixture::new();
    fixture.init_profiles();
    let stub = fixture.script("claude", "#!/bin/sh\nprintf '%s\\n' \"$@\"\n");
    let launch = |args: &[&str]| {
        fixture
            .command()
            .env("CCPORT_PROFILE", "glm")
            .args(args)
            .env("CCPORT_CLAUDE_BIN", &stub)
            .output()
            .unwrap()
    };
    let result = launch(&["--model", "glm:glm-5.4", "--dangerously-skip-permissions"]);
    status(&result, 0);
    let output = String::from_utf8(result.stdout).unwrap();
    let argv: Vec<_> = output.lines().collect();
    assert!(
        argv.windows(2)
            .any(|pair| pair == ["--model", "glm:glm-5.4"])
    );
    assert_eq!(argv.last(), Some(&"--dangerously-skip-permissions"));

    let native = [
        "--permission-mode",
        "bypassPermissions",
        "--add-dir",
        "/some/path",
        "--worktree",
        "--name",
        "my-session",
        "--future-mode",
        "explicit",
        "--",
        "--setting-sources",
        "literal",
    ];
    let mut wrapped = vec!["launch", "--"];
    wrapped.extend(native);
    let result = launch(&wrapped);
    status(&result, 0);
    let output = String::from_utf8(result.stdout).unwrap();
    assert!(output.lines().collect::<Vec<_>>().ends_with(&native));

    let result = launch(&[
        "-p",
        "--allowedTools",
        "Read",
        "--model",
        "glm:glm-5.4",
        "Bash",
    ]);
    status(&result, 0);
    let output = String::from_utf8(result.stdout).unwrap();
    assert!(output.lines().collect::<Vec<_>>().ends_with(&[
        "--allowedTools",
        "Read",
        "--model=glm:glm-5.4",
        "Bash"
    ]));
    assert!(!output.contains("skip-permissions"));
}

#[test]
fn delegated_mcp_scopes_session_and_does_not_return_ingress_secret() {
    use serde_json::json;
    let f = Fixture::new();
    f.init_profiles();
    let stub = f.script("claude", r#"#!/bin/sh
set -eu
[ -z "${OPENAI_API_KEY-}${CCPORT_GLM_API_KEY-}${UNRELATED_PRIVATE_KEY-}" ]
header=${ANTHROPIC_CUSTOM_HEADERS#*: }
for arg in "$@"; do
    case "$arg" in --dangerously-skip-permissions*|--allow-dangerously-skip-permissions*|--permission-mode*|--disable-sandbox*) exit 41 ;; esac
done
case "$ANTHROPIC_BASE_URL" in http://127.0.0.1:*) ;; *) exit 42 ;; esac
case "$*" in *--resume*) marker=resumed ;; *) marker=first ;; esac
prompt=$(/bin/cat)
[ "$prompt" = 'fixture prompt' ]
printf 'non-protocol test stderr %s\n' "$header" >&2
printf '{"type":"result","result":"%s %s","session_id":"11111111-2222-3333-4444-555555555555","is_error":false}\n' "$marker" "$header"
printf '%s' "$header" > "$HOME/fixture-only-ingress"
"#);
    let session = "11111111-2222-3333-4444-555555555555";
    let call = |id, arguments: Value| json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"ccport_delegate","arguments":arguments}});
    let packets = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        call(3, json!({"profile":"mixed","prompt":"fixture prompt"})),
        call(
            4,
            json!({"profile":"glm","prompt":"fixture prompt","cwd":"/"}),
        ),
        call(
            5,
            json!({"profile":"glm","prompt":"fixture prompt","session_id":session}),
        ),
        call(6, json!({"profile":"glm","prompt":"fixture prompt"})),
        call(
            7,
            json!({"profile":"glm","prompt":"fixture prompt","session_id":session}),
        ),
        call(
            8,
            json!({"profile":"glm","prompt":"fixture prompt","dangerously_skip_permissions":true}),
        ),
        call(
            9,
            json!({"profile":"glm","prompt":"fixture prompt","model":"--dangerously-skip-permissions"}),
        ),
    ];
    let mut child = f
        .command()
        .arg("mcp")
        .env("CCPORT_CLAUDE_BIN", stub)
        .env("UNRELATED_PRIVATE_KEY", "dummy-never-inherit-private-key")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for packet in packets {
        writeln!(input, "{packet}").unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    status(&output, 0);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    let ingress = fs::read_to_string(f.root().join("fixture-only-ingress")).unwrap();
    assert!(!stdout.contains(&ingress) && !stderr.contains(&ingress));
    assert!(!stderr.contains("non-protocol test stderr"));
    let envelopes: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(envelopes.len(), 9);
    assert_eq!(envelopes[0]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(
        envelopes[1]["result"]["tools"][0]["name"],
        "ccport_delegate"
    );
    let payload = |i: usize| {
        serde_json::from_str::<Value>(
            envelopes[i]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap()
    };
    assert_eq!(payload(2)["error"]["code"], "mixed_consent_required");
    assert_eq!(payload(3)["error"]["code"], "invalid_delegation_cwd");
    assert_eq!(payload(4)["error"]["code"], "unknown_delegation_session");
    assert_eq!(payload(5)["text"], "first [redacted]");
    assert_eq!(payload(6)["text"], "resumed [redacted]");
    assert_eq!(payload(6)["session_id"], session);
    assert_eq!(envelopes[7]["error"]["code"], -32602);
    assert_eq!(payload(8)["error"]["code"], "invalid_claude_arguments");
    f.assert_temp_clean();
}

#[test]
fn legacy_config_is_rejected_without_migrating_credentials() {
    let f = Fixture::new();
    f.init_profiles();
    let original = "schema_version = 1\ndefault_profile = 'codex'\n";
    fs::write(f.config(), original).unwrap();
    let old = f.root().join(".codex/auth.json");
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    fs::write(&old, "unusable legacy fixture").unwrap();
    let observed = json(&f.exec(&["auth", "status", "--json"]), 2);
    assert_eq!(observed["error"]["code"], "config_migration_required");
    assert_eq!(fs::read_to_string(&old).unwrap(), "unusable legacy fixture");
    assert_eq!(fs::read_to_string(f.config()).unwrap(), original);
    assert!(!f.root().join("xdg-state").exists());
    status(&f.exec(&["profiles", "init", "--from-bash"]), 2);
    status(
        &f.exec(&["auth", "login", "--provider", "openai", "--device"]),
        2,
    );
    status(
        &f.exec(&[
            "auth",
            "status",
            "--provider",
            "openai",
            "--source",
            "codex-cli",
        ]),
        2,
    );
}

#[test]
fn mixed_launch_accepts_env_and_saved_default_with_conservative_context() {
    let f = Fixture::new();
    f.init_profiles();
    let contents = fs::read_to_string(f.config()).unwrap().replace(
        "[credentials.zai-plan]\nprovider = 'glm'\nsource = 'auto'",
        "[credentials.zai-plan]\nprovider = 'glm'\nsource = 'env'",
    );
    fs::write(f.config(), contents).unwrap();
    let stub = f.script(
        "claude",
        r#"#!/bin/sh
set -eu
[ -z "${ANTHROPIC_AUTH_TOKEN-}${ANTHROPIC_API_KEY-}${CCPORT_GLM_API_KEY-}" ]
[ "$CLAUDE_CODE_AUTO_COMPACT_WINDOW" -le "$CLAUDE_CODE_MAX_CONTEXT_TOKENS" ]
[ "$CLAUDE_CODE_MAX_CONTEXT_TOKENS" -le 200000 ]
[ "${CLAUDE_CONFIG_DIR##*/}" = mixed ]
printf 'mixed fixture\n'
for arg in "$@"; do
    if [ "$arg" = --dangerously-skip-permissions ]; then printf '%s\n' "$arg"; fi
done
"#,
    );
    let command = || {
        let mut command = f.command();
        command
            .env("CCPORT_CLAUDE_BIN", &stub)
            .env("CCPORT_GLM_API_KEY", "dummy-mixed-glm-credential");
        command
    };
    let from_env = command()
        .env("CCPORT_PROFILE", "mixed")
        .args(["-p", "fixture mixed"])
        .output()
        .unwrap();
    status(&from_env, 0);
    assert_eq!(from_env.stdout, b"mixed fixture\n");

    status(&f.exec(&["profiles", "set-default", "mixed"]), 0);
    let config = fs::read_to_string(f.config()).unwrap();
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(parsed["default_profile"].as_str(), Some("mixed"));
    let default = command().output().unwrap();
    status(&default, 0);
    assert_eq!(default.stdout, b"mixed fixture\n");
    let explicit_skip = command()
        .arg("--dangerously-skip-permissions")
        .output()
        .unwrap();
    status(&explicit_skip, 0);
    assert_eq!(
        explicit_skip.stdout,
        b"mixed fixture\n--dangerously-skip-permissions\n"
    );
    for args in [
        &["launch", "--config-mode", "ephemeral"][..],
        &["launch", "--direct"],
    ] {
        let rejected = command().args(args).output().unwrap();
        status(&rejected, 2);
        assert!(rejected.stdout.is_empty());
    }

    for (profile, args) in [
        (None, &["serve", "--port", "0"][..]),
        (Some("mixed"), &["serve"][..]),
        (None, &["serve", "--profile", "openai"][..]),
    ] {
        let mut server = command();
        server.args(args);
        if let Some(profile) = profile {
            server.env("CCPORT_PROFILE", profile);
        }
        let rejected = server.output().unwrap();
        status(&rejected, 2);
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("ccport serve"));
        assert!(!f.root().join("xdg-state/cc-port/instances").exists());
    }

    let mut blocked_config = parsed;
    blocked_config["profiles"]["mixed"]["allow_cross_provider"] = toml::Value::Boolean(false);
    fs::write(f.config(), toml::to_string(&blocked_config).unwrap()).unwrap();
    let rejected = command().output().unwrap();
    status(&rejected, 2);
    assert!(rejected.stdout.is_empty());
    assert!(!f.root().join("xdg-state/cc-port/mixed-consent").exists());
    f.assert_temp_clean();
}

#[test]
fn mixed_saved_default_prompts_before_launch_and_remembers_consent() {
    let f = Fixture::new();
    f.init_profiles();
    status(&f.exec(&["profiles", "set-default", "mixed"]), 0);
    let stub = f.script(
        "claude",
        "#!/bin/sh\nprintf started > \"$HOME/started\"\nexit 29\n",
    );
    let mut command = f.command();
    command.env("CCPORT_CLAUDE_BIN", stub);
    let marker = f.root().join("xdg-state/cc-port/mixed-consent/mixed.json");
    for (answer, code) in [(&b"\n"[..], 2), (&b"y\n"[..], 29)] {
        let (mut child, mut master) = PtyChild::spawn(&command);
        let mut output = Vec::new();
        until(|| {
            drain_pty(&mut master, &mut output);
            String::from_utf8_lossy(&output)
                .contains("[y/N]")
                .then_some(())
        });
        assert!(!marker.exists());
        assert!(!f.root().join("started").exists());
        master.write_all(answer).unwrap();
        assert_eq!(
            child.exit(&mut master, &mut output),
            code,
            "{}",
            String::from_utf8_lossy(&output)
        );
    }
    assert!(marker.is_file());
    assert!(f.root().join("started").exists());
    let (mut child, mut master) = PtyChild::spawn(&command);
    let mut output = Vec::new();
    assert_eq!(
        child.exit(&mut master, &mut output),
        29,
        "{}",
        String::from_utf8_lossy(&output)
    );
    assert!(!String::from_utf8_lossy(&output).contains("[y/N]"));
}

#[test]
fn mixed_named_slots_reach_the_child_and_allow_only_catalog_models() {
    let f = Fixture::new();
    f.init_profiles();
    let assigned = [
        ("fable", "glm:glm-5.3"),
        ("opus", "claude-opus-5-5"),
        ("sonnet", "glm:glm-5.4"),
        ("haiku", "glm:glm-5.4"),
    ];
    let mut config: toml::Value = toml::from_str(&fs::read_to_string(f.config()).unwrap()).unwrap();
    let slots = config["profiles"]["mixed"]["slots"].as_table_mut().unwrap();
    for (key, value) in assigned {
        slots.insert(key.to_owned(), toml::Value::String(value.to_owned()));
    }
    fs::write(f.config(), toml::to_string(&config).unwrap()).unwrap();
    let printed = f.exec(&["profiles", "show", "mixed"]);
    status(&printed, 0);
    let text = String::from_utf8(printed.stdout).unwrap();
    let rendered = json(&f.exec(&["profiles", "show", "mixed", "--json"]), 0);
    for (key, value) in assigned {
        assert!(text.contains(&format!("{key}: {value}")));
        assert_eq!(rendered["settings"]["slots"][key], value);
    }

    let stub = f.script("claude", r#"#!/bin/sh
set -eu
[ "$ANTHROPIC_MODEL" = 'glm:glm-5.4' ]
[ "$ANTHROPIC_SMALL_FAST_MODEL" = 'glm:glm-5.3' ]
[ -z "${CLAUDE_CODE_SUBAGENT_MODEL-}${CCPORT_DEFAULT_FABLE_MODEL-}" ]
printf '%s\n' "$ANTHROPIC_DEFAULT_FABLE_MODEL" "$ANTHROPIC_DEFAULT_OPUS_MODEL" "$ANTHROPIC_DEFAULT_SONNET_MODEL" "$ANTHROPIC_DEFAULT_HAIKU_MODEL" "$CLAUDE_CODE_MAX_CONTEXT_TOKENS" "$CLAUDE_CODE_AUTO_COMPACT_WINDOW"
"#);
    let command = |profile: &str| {
        let mut command = f.command();
        command
            .args(["launch", "--profile", profile, "--", "-p", "fixture slots"])
            .env("CCPORT_CLAUDE_BIN", &stub);
        command
    };
    let check_output = |out: Output, expected: [&str; 4]| {
        status(&out, 0);
        let output = String::from_utf8(out.stdout).unwrap();
        let fields: Vec<_> = output.lines().collect();
        assert_eq!(fields[..4], expected);
        let context: u32 = fields[4].parse().unwrap();
        let compact: u32 = fields[5].parse().unwrap();
        assert!(context <= 200_000);
        assert!(compact > 0 && compact <= context);
    };
    check_output(
        command("mixed").output().unwrap(),
        assigned.map(|(_, value)| value),
    );
    check_output(
        command("mixed")
            .env("CCPORT_DEFAULT_FABLE_MODEL", "glm:glm-5.4")
            .env("CCPORT_DEFAULT_OPUS_MODEL", "glm:glm-5.4")
            .env("CCPORT_DEFAULT_SONNET_MODEL", "claude-opus-5-5")
            .env("CCPORT_DEFAULT_HAIKU_MODEL", "glm:glm-5.3")
            .output()
            .unwrap(),
        [
            "glm:glm-5.4",
            "glm:glm-5.4",
            "claude-opus-5-5",
            "glm:glm-5.3",
        ],
    );
    for (profile, env, id, slot) in [
        (
            "glm",
            "CCPORT_DEFAULT_OPUS_MODEL",
            "claude-opus-5-5",
            "opus",
        ),
        (
            "mixed",
            "CCPORT_DEFAULT_HAIKU_MODEL",
            "glm:model-not-in-fixture",
            "haiku",
        ),
    ] {
        let rejected = command(profile).env(env, id).output().unwrap();
        status(&rejected, 2);
        assert!(rejected.stdout.is_empty());
        assert!(String::from_utf8_lossy(&rejected.stderr).contains(slot));
    }
    f.assert_temp_clean();
}

#[test]
fn installed_delegation_hook_preserves_restrictions_and_fails_closed() {
    let f = Fixture::new();
    f.init_profiles();
    let content = fs::read_to_string(f.config()).unwrap().replace(
        "agent_delegation_policy = false",
        "agent_delegation_policy = true",
    );
    fs::write(f.config(), content).unwrap();
    let stub = f.script(
        "claude",
        r#"#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
    if [ "$1" = --settings ]; then shift; /bin/cp "$1" "$HOME/fixture-settings.json"; fi
    shift
done
"#,
    );
    let launch = f
        .command()
        .env("CCPORT_PROFILE", "glm")
        .args(["-p", "fixture hook"])
        .env("CCPORT_CLAUDE_BIN", stub)
        .env("CCPORT_DELEGATION_AGENTS", "worker")
        .output()
        .unwrap();
    status(&launch, 0);
    let settings: Value =
        serde_json::from_slice(&fs::read(f.root().join("fixture-settings.json")).unwrap()).unwrap();
    let command = settings["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(command.contains("CCPORT_DELEGATION_POLICY=1"));
    assert!(command.contains("__hook delegation"));
    assert!(settings["hooks"]["ConfigChange"].is_array());
    let invoke = |bytes: &[u8]| {
        let mut child = f
            .command()
            .env("CCPORT_PROFILE", "glm")
            .args(["__hook", "delegation"])
            .env("CCPORT_DELEGATION_POLICY", "1")
            .env("CCPORT_DELEGATION_AGENTS", "worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(bytes).unwrap();
        child.wait_with_output().unwrap()
    };
    let allow = invoke(br#"{"hook_event_name":"PreToolUse","tool_name":"Agent","tool_input":{"subagent_type":"worker"}}"#);
    status(&allow, 0);
    assert_eq!(
        serde_json::from_slice::<Value>(&allow.stdout).unwrap()["continue"],
        true
    );
    let deny = invoke(br#"{"hook_event_name":"PreToolUse","tool_name":"Agent","tool_input":{"subagent_type":"other"}}"#);
    status(&deny, 0);
    assert_eq!(
        serde_json::from_slice::<Value>(&deny.stdout).unwrap()["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );
    let malformed = invoke(b"dummy-should-not-appear");
    status(&malformed, 2);
    assert!(!String::from_utf8_lossy(&malformed.stderr).contains("dummy-should-not-appear"));
}

#[test]
fn launch_diagnoses_invalid_shared_dotfile_without_leaking_its_path_or_contents() {
    let fixture = Fixture::new();
    fixture.init_profiles();
    let shared = fixture.root().join(".claude");
    let dotfiles = fixture.root().join("fixture-private-dotfiles");
    fs::create_dir(&shared).unwrap();
    fs::create_dir(&dotfiles).unwrap();
    fs::write(
        dotfiles.join("settings.json"),
        "dummy-private-config-content",
    )
    .unwrap();
    std::os::unix::fs::symlink(
        "../fixture-private-dotfiles/settings.json",
        shared.join("settings.json"),
    )
    .unwrap();
    let stub = fixture.script("claude", "#!/bin/sh\nexit 89\n");
    let output = fixture
        .command()
        .env("CCPORT_PROFILE", "glm")
        .args(["-p", "fixture"])
        .env("CCPORT_CLAUDE_BIN", stub)
        .output()
        .unwrap();
    status(&output, 2);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("shared settings.json"));
    assert!(stderr.contains("JSON"));
    assert!(!stderr.contains("dummy-private-config-content"));
    assert!(!stderr.contains("fixture-private-dotfiles"));
    fixture.assert_temp_clean();
}

#[test]
fn distribution_includes_upstream_attribution() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    assert!(
        fs::read_to_string(root.join("LICENSE"))
            .unwrap()
            .contains("MIT License")
    );
    let notices = fs::read_to_string(root.join("THIRD_PARTY_NOTICES.md")).unwrap();
    for attribution in ["Raine Virta", "Cobra Projects", "StringKe", "f668c61"] {
        assert!(notices.contains(attribution));
    }
}

#[test]
fn statusline_output_and_renderer_fallback_work_over_pipes() {
    let f = Fixture::new();
    let renderer = f.script("renderer", "#!/bin/sh\nexec /bin/cat\n");
    let run = |bytes: &[u8]| {
        let mut child = f
            .command()
            .arg("statusline")
            .env("CCPORT_STATUSLINE_CONTEXT", "1000")
            .env("CCPORT_STATUSLINE_COMPACT", "500")
            .env("CCPORT_STATUSLINE_RENDERER", &renderer)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(bytes).unwrap();
        child.wait_with_output().unwrap()
    };
    let original = b"not valid JSON\n";
    let fallback = run(original);
    status(&fallback, 0);
    assert_eq!(fallback.stdout, original);
    let rendered = run(br#"{"context_window":{"current_usage":{"input_tokens":100}}}"#);
    status(&rendered, 0);
    let doc: Value = serde_json::from_slice(&rendered.stdout).unwrap();
    assert_eq!(doc["context_window"]["used_percentage"], 20.0);
    assert_eq!(doc["context_window"]["context_window_size"], 1000);
    assert_eq!(doc["context_window"]["auto_compact_window"], 500);
}
