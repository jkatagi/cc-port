---
name: ccport-agents
description: Inspect ccport profiles and model assignments, then create and place Claude Code custom agent definitions while preserving safety boundaries.
---

# ccport-agents

Create and place Claude Code custom agent definitions that match the current ccport configuration. First confirm the target profile, agent role, required tools, and destination with the user. Always inspect existing files and never overwrite without explicit approval. Do not include authentication keys, tokens, `x-ccport-key`, or real conversation logs in definitions or examples. Do not perform authentication or connect to live services.

## 1. Inspect current state (offline)

After confirming the target profile with the user, run:

```sh
ccport profiles show <profile> --json
ccport models --profile <profile> --json
ccport doctor --profile <profile> --json
```

These offline checks display local settings; they are not intended to request or reveal secret values. Use the output to inspect profile settings, available providers, and model assignments. If output contains anything that appears secret or real user data, stop without copying or recording it. Remove secrets before sharing any results.

## 2. Choose a mode

### A. Use the four `mixed` slots

Claude Code's built-in `Agent` tool supports four model-selection slots: `fable`, `opus`, `sonnet`, and `haiku`. It does not directly accept arbitrary model IDs. Check the actual assignment for each slot with `ccport models --profile mixed --json` and `ccport profiles show mixed --json`, then design the role, input scope, and output format to fit the assigned model (such as OpenAI, GLM, or Claude). The v2 default profile is `openai`; its source is `siwc`. Managed launch does not fetch OpenAI models implicitly: run `ccport models --profile openai --refresh` before first model selection, and refresh the relevant profile before selecting OpenAI in Mixed. Mixed examples use static GLM roles only as an initial fallback, with OpenAI selected dynamically when models are available.

Only when necessary, and after obtaining user confirmation, update `[profiles.mixed.slots]` in `~/.config/cc-port/config.toml`. Check values against the available local model list. Do not bypass existing confirmation or permission requirements for enabling `mixed` or sharing data across providers.

Minimal agent definition example. Replace `<name>` and other placeholders with specific values, and list only the tools required.

```markdown
---
name: <name>
description: <when and what work this agent is for>
model: sonnet
tools: Read, Grep
---

<Describe the role, scope, steps, expected deliverable, and prohibitions concretely.>
```

Do not indent the beginning of the `tools:` line. Replace the example `sonnet` with the slot you actually choose (`fable`, `opus`, `sonnet`, or `haiku`). Each agent uses the model currently assigned to that Claude Code model slot.

### B. Use vanilla Claude with `ccport mcp`

You can keep the parent Claude Code session on a vanilla connection and delegate only individual tasks through `ccport_delegate`. Divide roles according to the work and delegate only tasks the user has confirmed. Use a standalone profile such as `openai` or `glm` for the delegate, with an optional `model`. Before selecting an OpenAI model, make sure the user has refreshed the selected profile catalog with `ccport models --profile <profile> --refresh`. SIWC (`openai` or a configured `mixed` profile) is allowed only through MCP managed execution (`ManagedLaunch`); standalone `ccport serve` rejects SIWC. MCP remains stdio-only, keeps normal permission checks, uses a session-specific ingress key, and never passes SIWC tokens to child processes. Account or registration changes invalidate prior MCP session IDs. These technical safeguards do not establish provider permission or approval. `direct: true` is available only for GLM. Always select a profile explicitly. A mixed profile also needs saved consent from a prior interactive launch.

Respect MCP constraints:

- `cwd` must be an absolute path to a real directory under the MCP startup directory.
- Retain Claude Code's normal tool permission constraints; do not direct or implement permission bypasses.
- Each MCP connection handles requests serially. Do not assume parallel delegation.
- Resuming history with `session_id` is limited to the same MCP process and the same profile/cwd combination. Do not assume history persists across processes.
- Confirm that prompts and target files may be sent to the selected provider.

Register the `ccport` MCP server with Claude Code and verify the actual tool name in the tool list. Example agent definition when the registration name is `ccport`:

```markdown
---
name: delegated-review
description: Delegate review of user-approved documents to a specified provider
model: sonnet
tools: mcp__ccport__ccport_delegate
---

Confirm the scope and destination before delegating, and pass only approved input.
For example, set profile to glm and prompt to "Identify inconsistent terminology in the document provided."
If using OpenAI SIWC, confirm the user explicitly selected the profile. If it is mixed, check that the user previously confirmed it in an interactive launch. If direct GLM is selected, set profile to glm and direct to true.
Add model and cwd only when their values have been confirmed.
For follow-up, use the same profile and cwd and provide the most recently returned session_id.
Report only the key results to the user.
```

## 3. Choose a destination and verify reload

Confirm the destination with the user and explain the scope differences.

- **Project:** A definition for normal project-specific Claude Code use can go in `<project>/.claude/agents/<name>.md`. Normal Claude Code reads project settings, but ccport managed launches use isolated settings and may disable project settings sources. Therefore, do not present project agents as a reliably loaded destination for managed launches.
- **Profile:** The default location for use with ccport managed launches is `agents/<name>.md` inside the isolated settings directory identified by `profile_dir` in `ccport profiles show <profile> --json`. If the output does not confirm the exact profile directory, do not guess; stop and ask the user.
- **User-wide:** `~/.claude/agents/<name>.md` is shared across projects. Even if a ccport managed launch imports shared user agents, selectively share only the definitions needed to avoid importing unnecessary ones. If using shared user agents, verify the target settings and actual loading with the user.

Inspect the existing destination, same-name files, and permissions. Before writing, show the content and proposed changes to the user and obtain approval. `ccport skills install` installs a skill, not an agent definition. After adding or updating the skill, verify that Claude Code recognizes `/ccport-agents`. The agent definition must be loaded by the target Claude Code session. After placing or editing it, start a new Claude Code session (or ccport managed launch) and verify that it loads; do not assume the current session has reloaded it.

## Safety boundaries

- Do not read real credentials, conversation history, or other real credential material, or copy them into agent definitions.
- Do not perform real authentication, `auth login`, remote model refreshes, `doctor --live`, or connections to live providers to create a definition.
- Do not bypass other profiles' settings or disable project/user settings. Do not suggest or perform actions that weaken safety restrictions.
- Do not implement or claim unverified ccport/Claude Code functionality. Ask the user when the loading destination or whether to overwrite is unclear.
