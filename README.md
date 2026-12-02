# cc-port

[日本語 (Japanese)](README.ja.md)

`ccport` is an unofficial tool for managing Claude Code launches, profiles, and a local proxy. It separates Codex, GLM, and Claude connection paths into profiles and uses only the path you select. It is not an official tool from Anthropic or any provider.

## Quick install

Install the `ccport` binary for your OS and CPU from GitHub Releases. The installer verifies its SHA-256 checksum and installs it to `~/.local/bin`.

```sh
curl -fsSL https://raw.githubusercontent.com/t3ta/cc-port/main/install.sh | bash
```

The installer does not modify shell configuration or credentials. It replaces an existing regular `ccport` file only in a directory you own that is not writable by other users. It also checks parent directories. If the install directory is not on `PATH`, it prints instructions for adding it. To pin a release tag or install directory, pass options such as `| bash -s -- --version vX.Y.Z --install-dir "$HOME/.local/bin"`. `--dry-run` does not download, build, or install anything.

If a release is not available, or the Linux glibc on your system is incompatible with the prebuilt binary, install from source:

```sh
git clone https://github.com/t3ta/cc-port.git && cd cc-port && ./install.sh
```

You can also install directly with Cargo:

```sh
cargo install --git https://github.com/t3ta/cc-port ccport-cli --locked
```

## Usage

| Path | Purpose and data flow |
| --- | --- |
| Standalone profile (Codex or GLM) | Connect Claude Code to one selected provider. `launch --profile glm --direct` connects directly to GLM's official Anthropic-compatible endpoint and passes GLM credentials to the Claude child process. Normal Codex/GLM launches use the local proxy. |
| Vanilla Claude + `ccport mcp` | Keep Claude Code connected directly to Anthropic while delegating individual tasks to Codex or GLM through a stdio MCP server. The MCP server listens only on stdio; a delegation communicates with the selected provider. |
| Integrated proxy `mixed` | Switch providers with `/model` in one session containing Claude, Codex, and GLM. This explicitly mixes providers, so conversation history and tool results may be sent to another provider. Initial confirmation and `allow_cross_provider = true` are required. |

These paths have distinct data boundaries. Connectivity does not imply permission under a provider's terms or contractual compliance. Review the terms below.

## Requirements

- Prebuilt binaries are available for macOS (Apple Silicon / Intel) and Linux (x86_64 / ARM64, including WSL). Native Windows is not supported.
- The installer requires `bash`. Release installation requires `curl`, `tar`, and `sha256sum` or `shasum`; source installation requires the Rust toolchain.
- Normal use requires the Claude Code CLI and an account/credentials for the provider you use.

## First-time setup

Once `ccport` is on `PATH`, initialize its configuration. Installation and initialization do not create credentials.

```sh
ccport --version
ccport profiles init
ccport profiles list
ccport doctor
```

Configuration is normally stored at `${XDG_CONFIG_HOME:-$HOME/.config}/cc-port/config.toml`, state at `${XDG_STATE_HOME:-$HOME/.local/state}/cc-port`, and Claude profile settings are isolated in ccport-managed directories. See the configuration file and CLI help for supported environment variables such as `CCPORT_CONFIG_FILE`.

After configuring profiles and credentials, you can use commands such as:

```sh
ccport auth login --provider codex
ccport auth login --provider glm --profile glm
ccport auth status
ccport models
ccport launch --profile codex
ccport launch --profile glm --direct
ccport serve --profile codex
ccport doctor --profile codex
```

Authentication flows vary by provider. Set a GLM API key through a supported secure method such as an interactive prompt; do not put it in command arguments or shell history. By default, `models` and `doctor` inspect local information only. `models --refresh` explicitly fetches remote model information, while `doctor --live` probes the selected provider; both perform network communication beyond the default behavior. `serve` runs a foreground, loopback-only proxy.

## Provider and authentication support

| Provider | Standalone proxy | Direct connection | Mixed profile |
| --- | --- | --- | --- |
| Codex | Supported. Uses ccport-managed credentials or an explicitly selected read-only source. | Not applicable. | Supported, subject to Codex authentication and terms. |
| GLM | Supported. The local proxy uses the selected GLM credential. | Supported with `launch --profile glm --direct`; the key is passed to the child process. | Supported, but review Z.AI Coding Plan terms separately. |
| Claude | Passthrough using the official Claude Code login. | Vanilla Claude connection and `ccport mcp` delegation. | Supported, including passthrough to Claude. |

`ccport auth` manages credentials owned by ccport. The default `source = "auto"` is equivalent to `source = "file"` on both macOS and Linux. Credentials are stored under `${XDG_STATE_HOME:-$HOME/.local/state}/cc-port/credentials/` with directory permissions `0700` and credential-file permissions `0600`. To use the macOS Keychain, explicitly set `source = "keychain"` in the relevant `[credentials.*]` section. Credentials previously saved to Keychain through `auto` are not migrated automatically. To keep using existing credentials, explicitly select `keychain`; to switch to the file store, authenticate again with `ccport auth login`.

`ccport auth` does not copy or retrieve Claude subscription login credentials. External Codex/OpenCode credentials are used read-only only when you explicitly select a supported `source`.

## Delegation through MCP

Register `ccport mcp` from Claude Code as a stdio MCP server:

```sh
claude mcp add --scope user ccport -- ccport mcp
```

The server provides the `ccport_delegate` tool. Specify a standalone profile such as `codex` or `glm`; `mixed` is not allowed. `prompt` is required. The optional `direct` setting is only for GLM, `model` is optional, and `cwd` must be an absolute path to a real directory under the MCP process's startup directory. Resuming with the returned `session_id` is limited to the same MCP process and the same profile/cwd combination.

Delegation runs without an interactive prompt and keeps Claude Code’s normal tool permission constraints. ccport resolves the Claude executable from the MCP server’s startup environment, not the requested `cwd`, and removes relative entries from the child’s `PATH`. The child does not inherit arbitrary environment variables, configured MCP servers, or user hooks. On Unix, ccport stops the delegated process group when the call ends; this is not an OS sandbox. MCP responses do not include raw streams or errors. Confirm that the prompts and files handled by the tool may be sent to the selected provider.

## Custom agent definition skill (`ccport-agents`)

`ccport-agents` checks ccport profiles and model assignments, then creates Claude Code custom agent definitions. Inspect and install the bundled skill with:

```sh
ccport skills list
ccport skills show ccport-agents
ccport skills install ccport-agents --scope project
```

Choose an installation scope for your use case. The default `project` installs into the current project's `.claude/skills/`; `user` installs into `${CCPORT_SHARE_BASE:-$HOME/.claude}/skills/`; `profile` installs into `skills/` in the selected profile's isolated settings directory. If `--profile` is omitted for `profile`, the CLI's normal profile selection applies.

```sh
ccport skills install ccport-agents --scope user
ccport skills install ccport-agents --scope profile --profile codex
```

An existing `SKILL.md` with the same name is normally left untouched. Review it and pass `--force` explicitly only when you intend to replace it.

```sh
ccport skills install ccport-agents --scope project --force
```

After installation, invoke `/ccport-agents` in Claude Code. The skill's installation scope controls where the **skill** is installed, not where the generated agent definition goes. If Claude Code does not recognize the skill, start a new session.

The skill first checks local state using `ccport profiles show <profile> --json`, `ccport models --profile <profile> --json`, and `ccport doctor --profile <profile> --json`. These are offline checks. For `mixed`, it designs agents around the four `fable` / `opus` / `sonnet` / `haiku` assignments. These are built-in Claude Code model slots, not arbitrary model names.

Standard Claude Code project definitions can be placed in `<project>/.claude/agents/<name>.md`, and user-wide definitions in `~/.claude/agents/<name>.md`. However, ccport managed launches use isolated settings and may disable project settings sources, so project agents are not guaranteed to load. The default reliable location for managed launches is `agents/<name>.md` inside the profile's isolated settings directory, identified with `ccport profiles show`. If you use shared user agents, selectively share only the definitions you need and verify they load. After placing or changing definitions, verify reload in a new Claude Code session or managed launch.

When using `ccport_delegate` through `ccport mcp` while vanilla Claude remains directly connected, select a standalone profile such as `codex` or `glm`. `mixed` is not allowed, and `cwd` must be an absolute path to a real directory under the MCP startup directory. Normal tool permission constraints remain in force, and each MCP connection handles requests serially. `session_id` history can only be resumed within the same MCP process and does not persist across processes. Confirm that prompts and target files may be sent to the selected provider.

Do not put secrets or real conversation logs in skills or agent definitions, and do not overwrite existing files without review and approval. This setup does not include real authentication or connecting to live services.

## Mixed profiles and data boundaries

To use `mixed`, the target profile must set `allow_cross_provider = true`. Profile selection priority is `--profile mixed`, `CCPORT_PROFILE=mixed`, then `default_profile` in `config.toml`. The built-in default remains `codex`. You can select a mixed profile for `ccport`, `ccport -p '…'`, and `ccport serve` by changing it with `ccport profiles set-default mixed` (or setting `default_profile = 'mixed'`).

The first interactive launch with a mixed profile displays a confirmation that data may be sent between providers, including when selected through a default or environment variable. Non-interactive launches and `-p` do not display this confirmation. Mixed profiles cannot be used with `ephemeral`, `--direct`, or `ccport mcp` delegation.

With mixed profiles, prompts, conversation history, and permitted tool results may be sent to the selected provider. Transfers of reasoning signatures or opaque data across different providers are restricted, but this does not guarantee that history stays local. Claude passthrough routes Claude requests through the proxy, so ccport is part of the data path. Bind the proxy to loopback only; do not expose it to the internet or LAN.

Claude Code settings isolation is not an OS sandbox. Hooks, MCP servers, agents, skills, and other content imported from shared sources may execute arbitrary code or send data externally; use only trusted content.

### Assigning model slots individually

In `config.toml`, you can assign `fable`, `opus`, `sonnet`, and `haiku` individually while keeping `main`, `subagent`, and `small`. The following is a `mixed` example. Remove the `slots = { ... }` line inside the initial `[profiles.mixed]` section, then append this table to the end of the file:

```toml
[profiles.mixed.slots]
main = '@codex/default'
subagent = 'inherit'
small = '@codex/fast'
fable = 'codex:gpt-6.2-astra'
opus = 'claude-opus-5-5'
sonnet = 'codex:gpt-6.2-sol'
haiku = 'glm:glm-5.4'
```

`CCPORT_DEFAULT_FABLE_MODEL`, `CCPORT_DEFAULT_OPUS_MODEL`, `CCPORT_DEFAULT_SONNET_MODEL`, and `CCPORT_DEFAULT_HAIKU_MODEL` take precedence over the corresponding TOML settings. If neither is set, `fable` / `opus` use `main`, `sonnet` uses `subagent` (`main` when `inherit` is set), and `haiku` uses `small`. Check model IDs with `ccport models --profile mixed`. Unknown IDs and providers not allowed for the profile cause a startup error.

### Optional delegation policy

Set `agent_delegation_policy = true` under `[sharing]` to register `PreToolUse` and `ConfigChange` hooks. Set `CCPORT_DELEGATION_AGENTS` at startup to a comma-separated list to allow only top-level delegations to the named agents. An empty list denies delegation. Calls whose nesting depth cannot be determined and configuration changes during a session are also denied. This does not grant permissions to Claude Code itself.

## Terms and unverified behavior

- **Z.AI Coding Plan:** Coding Plan terms may limit supported tools and use cases. ccport does not claim that using the integrated proxy, direct GLM connection, or third-party delegation is contractually permitted. Check the latest [official tool compatibility information](https://docs.z.ai/devpack/tool/others) and your terms. Technical compatibility does not imply permission, and a `doctor` warning is not proof of permission.
- **Claude:** Use of Claude subscriptions, Claude Code, passthrough, and delegation is subject to applicable terms. ccport does not copy credentials, but passthrough traffic goes through the proxy.
- **Codex:** Before using Codex credentials, review applicable OpenAI terms, account type, and integration method.
- **Live upstream behavior is unverified:** Automated tests use stubs and local fixtures; they do not connect to paid APIs or real accounts. Behavior across all providers and models against live services, provider approval, and contractual compliance have not been verified. Passing tests does not establish live-service behavior or provider approval.

For live testing, use authorized accounts and non-sensitive data. Test separately: (1) login and launch for each standalone profile; (2) models, effort, and effective context window for direct GLM; (3) MCP delegation and resumption while connected directly to Claude; and (4) switching in each direction with `/model` in a mixed profile. Record the Claude Code version and contract plan tested, and state the scope of verified compatibility.

## Migrating from the Bash version

`ccport profiles init --from-bash` converts only explicitly whitelisted `CCPORT_*` environment variables into initial TOML settings. The whitelist includes `CCPORT_MODEL`, `CCPORT_SMALL_MODEL`, `CCPORT_SUBAGENT_MODEL`, `CCPORT_EFFORT`, `CCPORT_COMPACT_WINDOW`, `CCPORT_MAX_CONTEXT_TOKENS`, and `CCPORT_CONFIG_DIR`. It does not migrate or modify conversation JSONL, credentials, settings, or old proxy state. Back up your existing environment and review the migration before using it. Do not use the same mutable credential with the old and new versions at the same time.

## Security and reporting

- Do not share or publish credentials, sessions, conversation history, or configuration. Do not include keys in issues, logs, or command history.
- `auth login` / `logout` update only credentials owned by ccport. External auth files are read-only when explicitly selected. Proxy secrets are excluded from diagnostic output, but risks from local configuration and shared hooks/MCP remain.
- If you suspect a vulnerability, do not include real credentials or data in a reproduction, and do not disclose secrets in a public issue.

## Tests

Run Rust and installer checks with:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
bash -n install.sh
bash tests/install_test.sh
```

Tests use mock upstreams, temporary directories, stub CLIs, and clearly fake credentials; they do not use real accounts or paid APIs. Gitleaks is used for secret scanning.

## License and attribution

ccport is licensed under the [MIT License](LICENSE). See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for the origin, pinned revisions, and MIT license texts of incorporated upstream code. Separately installed Claude Code, provider CLIs and services, and dependency crates are subject to their respective licenses and terms.
