# saddler

saddler is a Rust SDK for apps that drive local coding agents. It runs Claude
Code, Codex, Cursor, ACP agents (OpenCode, Antigravity, Grok) and
OpenAI-compatible endpoints behind one `Provider` trait. It also serves the
app's own tools to those agents over MCP, limits each turn to an allowlist of
tools, streams normalized events, and stores session transcripts. Apps keep
their own UI, prompts, tools and domain storage.

saddler runs on macOS and Linux (Rust 1.100+). Process handling and file
permissions use Unix APIs, and CI tests both platforms; Windows is not
supported.

This README is the overview and the guides. Every public type is documented
in rustdoc (`cargo doc --workspace --all-features --open`), and each crate's
front page has a compiling example.

## Crates

| Crate | What it holds |
|---|---|
| `saddler` | All of the below in one dependency: core types at the root, the other crates as `providers`, `mcp`, `store`, `session` and `coding_tools`. Its features pass through to them. |
| `saddler-core` | Types and traits, no I/O: `Provider`, `TurnRequest`, `TurnContext`, `AgentEvent`, `EventSink`, `ToolHost`, `PermissionAsker`, `HistorySource`, `SteerInbox`, `ProviderError`, `Message`/`ContentBlock`. |
| `saddler-providers` | The harnesses: `claude`, `codex`, `cursor`, `acp`, `compatible` (one feature each). Also binary discovery (`discover::find_binary`) and login hints. |
| `saddler-mcp` | An MCP server on 127.0.0.1 that serves an app's `ToolHost` to harnesses, with an allowlist for each turn and permission routing. |
| `saddler-store` | The `SessionStore` trait, the `Recorder` event sink, the `sqlite`, `jsonl` and `memory` engines, and a conformance suite. |
| `saddler-session` | `Sessions`: turns on a stored session with resume, provider switching (the transcript carries over), fork and rewind. Also `transcript::transcript_xml`, the provider-neutral transcript replay. |
| `saddler-coding-tools` | Optional. Read, Edit, Write, Glob, Grep and Bash as a `ToolHost`, for the compatible provider, which has no tools of its own. |

Depend on `saddler` (defaults: every harness and SQLite; pick the ones you
need), or on the individual crates:

```toml
[dependencies]
saddler = { version = "0.4", default-features = false, features = ["claude", "codex", "sqlite"] }
```

## Examples

| Example | Shows | Run |
|---|---|---|
| [`minimal`](examples/minimal/src/main.rs) | One turn with a real harness, one MCP tool (`add`), the allowlist, events printed, the transcript recorded into a `MemoryStore`. | `cargo run -p minimal [-- codex \| opencode \| antigravity \| grok] [prompt]` |
| [`chat`](examples/chat/src/main.rs) | A multi-turn terminal chat on `Sessions`: SQLite in the app's own database, resume across runs, `/switch` provider mid-chat, `/fork` and `/rewind`, y/n permission prompts, Ctrl-C cancel, a `note` tool, Cursor install and browser sign-in. | `cargo run -p chat [-- codex \| cursor \| opencode \| antigravity \| grok]` |
| [`endpoint`](examples/endpoint/src/main.rs) | The compatible provider: `/v1/models` listing, an in-process tool, history rebuilt from the store each turn, structured output. | `cargo run -p endpoint` (LM Studio on `localhost:1234`) |

`chat` keeps its database (and Cursor's bridge and sign-in) in `$CHAT_DIR`,
default `<tmp>/saddler-chat`; Cursor uses `$CURSOR_API_KEY` if set, else a
browser sign-in. Commands: `/history` (numbered messages),
`/switch <provider>`, `/fork <n>`, `/rewind <n>`, `/new`, `/quit`. `endpoint` reads
`SADDLER_BASE_URL`, `SADDLER_API_KEY`, `SADDLER_MODEL` and `SADDLER_API`
(`chat`, the default, or `responses`):

```sh
SADDLER_BASE_URL=https://api.openai.com SADDLER_API_KEY=sk-... \
  SADDLER_API=responses SADDLER_MODEL=gpt-5-mini cargo run -p endpoint
```

If a CLI is missing, the examples print the provider's install message; if it
is not logged in, they print the login command.

## Architecture

```text
            TurnRequest + TurnContext
 app ───────────────────────────────────────▶ Provider (claude/codex/cursor/acp/compatible)
  │                                               │ spawns the CLI, parses its stream
  │                                               ▼
  │                                           AgentEvent ──▶ EventSink
  │                                                            ├─ app UI
  │                                                            └─ Recorder ──▶ SessionStore
  │
  └─ ToolHost ──▶ saddler::mcp::Server::register ──▶ HostMcp { name, url }
                                                       │ TurnRequest.host_mcp
                                                       ▼
                                      harness calls mcp__<name>__<tool> over HTTP
```

[`crates/saddler-providers/tests/integration.rs`](crates/saddler-providers/tests/integration.rs)
runs this whole picture hermetically (fake Claude, ACP and compatible
harnesses, a real MCP server, SQLite transcripts, history rebuild and fork).

- **Providers.** Build each provider once from its config struct and keep it.
  `availability()` is a cheap "is it installed/configured" check;
  `status()` probes login and fills `login_hint`. Branch on `provider.caps()`,
  never on provider ids.
- **Events.** A provider turns the harness's output into `AgentEvent`s and
  emits them to `cx.sink` in order. The sink can be any `Fn(AgentEvent)`.
  `saddler::store::Recorder` is a sink that writes events into a
  `SessionStore`.
- **Tools.** The app implements `ToolHost` and registers it on a
  `saddler::mcp::Server` for each turn. The model sees the tools as
  `mcp__<name>__<tool>`. The compatible provider calls the `ToolHost` in
  process through `cx.tools` instead.
- **Allowlist.** `TurnRequest.allowed_tools` is one list in Claude's
  permission-rule syntax, and each harness applies it in its own way:
  - The MCP server lists and runs only the `mcp__<name>__*` entries. Other
    calls fail with "tool not allowed on this turn".
  - Claude passes the list through as `--allowedTools`, and denies the edit
    builtins (when the list omits them) plus a fixed set of unsafe builtins.
  - Codex gets the host entries as `enabled_tools`, and runs in a read-only
    sandbox when the list (empty included) has no `Edit`/`Write`/`NotebookEdit`.
  - Cursor has no per-run allowlist. A list without Edit/Write/NotebookEdit
    removes the builtins that write files, the shell (unless the list has a
    bare `Bash`) and subagents; the MCP server still enforces the host tools.
  - ACP approves the listed tools (`mcp__linear__*` for a whole server) and
    the agent's reads and writes inside its own saddler-owned settings dir. It
    does not read scoped rules
    such as `Bash(git diff:*)`: those commands are refused, or asked about
    under `Ask`. Tools that would always be refused are denied in the agent's
    own config, so the agent carries on without them.
  - `compatible` advertises what `ToolHost::tools(allowed)` returns and runs
    only listed calls.

  Anything not on the list follows `permission_mode` (see
  [Permissions](#permissions)).
- **Read-only turns.** `TurnRequest.read_only` holds every harness back from
  writing, whatever the allowlist and `permission_mode` say. How strictly is
  `caps().read_only`: `Sandbox` (Codex), `Tools` (Cursor
  runs without its edit, shell and subagent tools; Claude, OpenCode,
  Antigravity and Grok refuse edits and the shell, except what a human
  approves and, on Claude, commands the list scopes, `Bash(git diff:*)`),
  `Mode` (ACP agents you describe, whose refusals no live test has
  confirmed). The app's own tools are not covered: list only read-only ones.
- **History.** Claude, Codex, Cursor and ACP keep the conversation
  themselves; `compatible` rebuilds input from the stored transcript.
  `saddler::session::Sessions` handles both, plus provider switches, forks
  and rewinds. See [Sessions](#sessions).
- **Pooled processes.** Cursor keeps one bridge process per working
  directory. Call `provider.release_cwd(dir)` before deleting a directory and
  `provider.shutdown()` on exit. The other harnesses spawn per turn.

## Providers

Capabilities at a glance (`ProviderCaps`):

| | Claude Code | Codex | Cursor | ACP | compatible |
|---|---|---|---|---|---|
| `id` | `claude-code` | `codex` | `cursor` | the agent id | `CompatibleProvider::id` |
| `permission` | `McpPromptTool` | `Callback` | `None` | `Callback` | `None` |
| `steer` | `Live` | `Live` | `LiveOrRestart` | `Live` | `Live` |
| `history` | `Native` | `Native` | `Native` | `Native` | `App` |
| `tool_transport` | `Mcp` | `Mcp` | `Mcp` | `Mcp` | `InProcess` |
| `native_fork` | yes | no | no | no | no |
| `images` | yes | yes | yes | yes | yes |
| `can_disable_tools` | yes | no | no | no | yes |
| `max_turns` | yes | no | no | no | yes |
| `partials` | yes | yes | yes | yes | yes |
| `user_mcp` (extra servers) | http, stdio | http, stdio | http, stdio | http, stdio | none |
| `structured_output` | yes | yes | yes | no | yes |
| `read_only` | `Tools` | `Sandbox` | `Tools` | `Tools` (your own: `Mode`) | `Tools` |
| `browser_login` | no | yes | yes | no | with a `ChatGptLogin` |
| `install` | no | no | yes | no | no |

Model dimensions (effort, context, fast, ...) differ per model: read them
from `provider.models()` (`ModelChoice::flags`) and send the picks in
`TurnRequest.flags`. `FlagDimension::default_value` gives each default.

Every provider takes a new config at runtime: `reconfigure(config)`. Running
turns and pending sign-ins keep the old one, new turns use the new one, and
model lists, sign-ins and warm Cursor bridges stay. To check a key before
saving it, call `test_credentials(&draft)` (Codex, compatible) or
`test_key(key)` (Cursor).

With `caps().browser_login`, `start_login()` returns a `PendingLogin` with the
URL to open, then `wait_login(id)` (or `cancel_login(id)`); without it,
`status().login_hint` names the command that signs in. With `caps().install`,
`install(cancel, progress)` installs what the provider runs. All are `Provider`
methods, so one settings screen covers every provider.

`status().problem` says why a provider is not ready (`NotInstalled`,
`NotConfigured`, `NotSignedIn`, `Other`), for apps with their own wording.
Codex and ACP agents see the app's name: set `client` (a `ClientInfo { name,
title, version }`) on their configs; it defaults to saddler.

### Claude Code

- **Install and discovery.** `ClaudeConfig::bin`, else `claude` found by
  `discover::find_binary`: `PATH`, then the usual per-user dirs
  (`~/.local/bin`, `~/.claude/local`, `~/.bun/bin`, ...) and
  `/opt/homebrew/bin`, `/usr/local/bin` (GUI apps on macOS start with a short
  `PATH`).
- **Login.** `claude auth login` (`claude::LOGIN_HINT`). `status()` reports
  the account and plan.
- **Config.** `env` / `env_scrub` (variables added to or removed from every
  spawned `claude`), `deny_builtins` (e.g. `claude::SKILL_BUILTIN`,
  `claude::SUBAGENT_BUILTINS`, `claude::TODO_BUILTINS` when the app serves those
  itself), `turn_pid_dir` (records each turn's pid; call
  `reap_stale_turns()` at startup to kill what a crash left running) and
  `projects_dir` (default `$CLAUDE_CONFIG_DIR/projects`, else
  `~/.claude/projects`). There `resume_handle_fits` finds handles whose
  transcript Claude has pruned, a turn that still resumes one starts fresh
  with `resume_fallback_prompt`, and a session begun in another directory
  moves into the project of the turn's `cwd`, the only place `--resume`
  looks. Set `unchecked_resume` when `claude` keeps its transcripts where the
  app cannot see them (a container): Claude then refuses those `--resume`s
  and the turn fails.
  `replace_system_prompt` sends `system_prompt` as `--system-prompt`, replacing
  Claude Code's coding-agent prompt (for apps that are not coding tools).
- **Quirks.** By default the system prompt is appended to Claude's own
  (`--append-system-prompt`). A resumed session keeps the system prompt it
  started with, so a `refresh_standing` resume also sends the system and
  append prompts in the user message, inside `<role-instructions>` (as Cursor
  and ACP do). `claude::ALWAYS_DENIED` covers what a headless turn cannot
  serve (`AskUserQuestion`, `ReportFindings`, background and scheduling
  tools, `claude::CLOUD_BUILTINS`). Host MCP calls get Claude's longest
  timeout, since a tool may wait on a human. Permission prompts go through
  the MCP server's prompt tool, so `PermissionMode::Ask` needs `host_mcp`
  registered with an asker; without `host_mcp` the turn fails with
  `Unavailable`.
  `defers_prompt()` is true: Claude boots while `cx.ready` (optional) is
  pending. `known_models()` keeps the last probed catalog so account-only
  models do not flicker. `reap_stale_turns()` sends SIGTERM, then SIGKILL
  after a short grace.

### Codex

- **Install and discovery.** `CodexConfig::bin`, else `codex` from
  `find_binary`, then the Homebrew cask locations. An npm install's JS shim
  resolves to the native binary its package ships
  (`node_modules/@openai/codex-<platform>/vendor/<target>/bin/codex`); a
  shim without one is rejected. `enabled_tools` (the per-turn host tool
  scoping) needs Codex 0.48 or newer. Older Codex ignores the key and lists
  every host tool to the model, but the MCP server still lists and runs only
  the allowlisted ones.
- **Home.** Codex runs with a provider-owned `CODEX_HOME`
  (`CodexConfig::home`, default `<tmp>/saddler-codex-home`). Use a durable
  dir so threads resume across restarts. `resume_handle_fits` drops a thread
  whose rollout (`sessions/<yyyy>/<mm>/<dd>/rollout-…-<id>.jsonl`) is gone
  from it. Of `~/.codex`, only `auth.json` is touched (the login sync
  below).
- **Login.** `CodexConfig::api_key` sets `CODEX_API_KEY`. Without one, the
  ChatGPT login comes from `seed_auth_from` (default `~/.codex/auth.json`,
  written by `codex login`) or is made in the app: `start_login()` returns
  `CodexLogin { login_id, auth_url }`, open the URL, then
  `wait_login(login_id)` (or `cancel_login`). The credentials land in the
  provider's home and are never synced. `codex::LOGIN_HINT` is `codex login`.
- **Login sync.** Codex refreshes the OAuth token in the `auth.json` it runs
  with, and refresh tokens are single-use, so a one-way copy would break the
  other copy ("refresh token was already used"). The machine login and the
  home's copy are synced around every app-server (turn, probe, sign-in),
  newest wins (`last_refresh`, else mtime): copied in before start, written
  back atomically (mode 0600) after exit when Codex refreshed it. An empty
  or unparsable file never replaces a valid one, and a missing machine login
  is never recreated. Remaining window: two app-servers (overlapping turns,
  or the `codex` CLI on `~/.codex` mid-turn) that start from the same token
  and both refresh before either exits. The later refresh fails for that
  run; the next start picks up the winning copy.
- **Login for the app.** `auth_json()` returns the home's `auth.json` after
  the same sync, under its lock. `refresh_login()` has a throwaway
  app-server refresh the ChatGPT login (`account/read` with
  `refreshToken`), synced back like a turn; refreshes run one at a time.
- **External sandbox.** `CodexConfig::external_sandbox` is for turns inside
  a sandbox of the app's, where Codex's own (bubblewrap) cannot start. Every
  turn gets `danger-full-access`, and a read-only turn approvals
  `untrusted`: anything but a known-safe read goes to `cx.permissions`, or
  is declined when there is no one to ask (also under `Bypass`).
- **Config.** `network_access` (network for `workspace-write` turns),
  `env` / `env_scrub`, and `config_overrides` (extra `-c key=value`, e.g.
  `codex::NO_SKILLS`, `codex::NO_SUBAGENTS`).
- **Quirks.** One `codex app-server` per turn. `system_prompt` becomes
  developer instructions. Sandbox: read-only for a read-only allowlist
  (empty included) or `tools = Some("")` (the shell stays on),
  `workspace-write` otherwise, `danger-full-access` under `Bypass`.
  Approvals reach `cx.permissions` under `Ask` and are declined when it is
  not set; under `Deny` Codex never asks. The app's own MCP tools are
  approved. Tools of `mcp_servers` follow `permission_mode`: `Bypass` runs
  them, `Ask` asks `cx.permissions` about each call the allowlist does not
  name, and `Deny` offers only the allowlisted ones (`mcp__linear__search`,
  or `mcp__linear` for the whole server). The host MCP server gets `tool_timeout_sec = 2147483` (24 days; the
  default is 5 minutes), since a host tool may wait on a human. Images go to `turn/start` as `image` items (`data:` URLs) after the
  text, in marker order.

### Cursor

The `cursor` provider drives Cursor through the `cursor-sdk` bridge, a local
Connect server that ships inside Cursor's Python SDK wheel. It finds the
bridge in this order:

1. `CursorConfig::bridge_path`, a launcher or bridge root.
2. `$CURSOR_SDK_BRIDGE_BIN`, Cursor's documented override. A standalone
   `cursor/sdk-bridge` release binary works here.
3. `<install_dir>/cursor-bridge`, written by `CursorProvider::install`. It
   downloads the pinned `cursor-sdk` wheel (1.7.0) from PyPI and checks it
   against the sha256 recorded at pin time.

The `install_dir` bridge is always patched so that `attribute_commits` and
`attribute_prs` switch Cursor's commit and PR attribution trailers (off by
default), `disable_skills` turns off Cursor's filesystem skills, and
compaction summaries stream as `AgentEvent::Compact`. The patch matches the
pinned wheel's minified code, so bridges from steps 1 and 2 run unpatched,
with Cursor's defaults: attribution trailers on and skills loaded from
disk.

There are two ways to authenticate:

- **API key.** Set `CursorConfig::api_key` to a `crsr_…` key from the
  Cursor dashboard. It wins over a browser sign-in.
- **Browser sign-in.** Set `CursorConfig::auth_file` to a path the app owns.
  `CursorProvider::start_login()` returns the URL to open; a second call
  while one is pending returns the same one. `wait_login(id)` resolves once
  the user signs in (within 3 minutes), and `cancel_login(id)` stops it.
  The session goes into `auth_file`, and an API key named
  `CursorConfig::key_name` (default `saddler`) is minted from it with a
  90-day lifetime. The session is refreshed and the key rotated a week
  before they expire, and the old key is revoked. `logout()` revokes the
  key and deletes the file.

Bridges get the key at start. When it changes (sign-in, rotation, sign-out),
the next turn on each directory restarts its bridge on the new key.
`status()` reports the account either way, and sets `login_hint` when
neither is configured.

An app that calls Cursor itself gets the sign-in from `session()`, refreshed
under the same lock the turns use, and hears about key changes
(`Minted`, `Rotated`, `Revoked`) on `key_events()`. `bridge()` reports the
installed path, version and pin without a key or a process.

`reconfigure` keeps warm bridges when only the key name, the attribution
switches or `disable_skills` change (the switches apply from the next turn).
Any other change replaces a directory's bridge on its next turn, after the
turns running on it end. `close_when_idle()` does that for every bridge, e.g.
after `install`.

Other config: `logs_dir` (bridge logs and pidfiles, so a restarted app reaps
bridges a crash left), `strict_config` (skip `~/.cursor` and the repo's
rules, skills, subagents, hooks and MCP servers, all loaded by default),
`disallowed_tools` (e.g. `cursor::DISALLOWED_BUILTINS`), `env` / `env_scrub`.

Cursor has no system prompt API, so the system prompt goes into the first
user message of each agent. It has no permission prompts either:
`permission_mode` does not apply, and Cursor's builtins run unprompted
(a read-only turn or allowlist removes the ones that write).

### ACP agents (OpenCode, Antigravity, Grok)

`AcpProvider` is one client for any Agent Client Protocol agent on stdio.
`acp::builtin_agents()` lists the shipped ones; describe others with an
`AcpAgent` (`id`, `label`, `bin`, `args`, `install_hint`, `login_hint`,
`blocked_tools`, `tool_block`, `env`, `ephemeral`, `steer_method`).

| Agent | `id` | Binary | Login |
|---|---|---|---|
| OpenCode | `opencode` | `opencode acp` | `opencode auth login` |
| Antigravity | `antigravity` | `agy acp` | run `agy` once and sign in |
| Grok | `grok` | `grok agent stdio` | `grok login` |

- **Config.** `AcpConfig { agent, bin, cache_dir, client, env_scrub, idle_timeout }`.
  `bin` overrides discovery (`find_binary(agent.bin)`). `cache_dir` (default
  `<tmp>/saddler`) holds model probes and per-agent launch homes.
  `idle_timeout` (default off) fails a turn whose agent sends no
  `session/update` and asks no permission for that long, with `<label>
  stopped responding: … (idle timeout)`; time a permission request spends
  waiting on the user does not count.
- **Turns.** The agent is spawned per turn in `cwd` and keeps the
  conversation (`session/resume`, else `session/load`); resume handles look
  like `<agent id>:<session id>`. `flags["effort"]` sets the agent's thought
  level. A read-only allowlist does not change the agent's mode; set
  `flags["mode"]` (e.g. `plan`) to pick one. `models()` spawns the agent to
  read its catalog and caches a non-empty one for 5 minutes. `Deny` and
  `read_only` hold for the agent's own edit, shell, fetch and subagent tools. No structured
  output.
- **Usage.** `session/prompt` usage is normalised to uncached input: Grok's
  `inputTokens` includes cached input, OpenCode leaves thinking out of
  `outputTokens`, and `totalTokens` tells the conventions apart. Cache
  writes come from `cachedWriteTokens` or `cacheCreationTokens`.
- **Ephemeral turns.** ACP `session/close` does not remove a session from
  the agent's history, so `ephemeral: true` deletes the session the turn
  opened, as `agent.ephemeral` (`AcpEphemeral`) says: Grok with its
  `_x.ai/session/delete` request, OpenCode with `opencode session delete
  <id>` after the agent exits. Antigravity has no way that keeps the
  sign-in (a throwaway `--app-data-dir` lost it), so its one-off turns stay
  in its history. An ephemeral turn that
  resumes a session continues it and deletes nothing. Model probes delete
  their session the same way. `AcpEphemeral::None` (the default for
  app-described agents) leaves `ephemeral` unhonored.
- **Antigravity.** Runs with a saddler-owned settings dir,
  below `<cache_dir>/acp-home/antigravity`, passed as `--gemini-dir`. It
  holds a hook that blocks `ask_question`, `manage_task` and `schedule`, and
  outside `Bypass` refuses every tool the turn does not allow, unknown ones
  included, or makes Antigravity ask under `Ask` (on its own it writes files
  without asking). `read_file`, the one file reader of current releases
  (checked on 1.6.1), needs the same permission outside `cwd`; the readers
  of older ones (`view_file`, `grep_search`, ...) are not held to `cwd`.
  Refusing a request under `Ask` ends Antigravity's turn. Antigravity caches
  MCP tool schemas and keeps plans in `antigravity-cli` there (saddler
  approves its reads and writes inside that folder, not of the hooks). The
  sign-in stays in the system
  keychain, so signing in once with `agy` covers saddler too.
- **OpenCode.** Gets its config inline through `OPENCODE_CONFIG_CONTENT`:
  `question` is denied, and outside `Bypass` edits, shell, fetches and
  subagents are denied when the turn would refuse them anyway, else set to
  `ask` so they reach the permission gate. Nothing is written to the
  user's config or the working directory.
- **Login hint.** `AcpAgent::login_hint` is a bare command (`grok login`):
  the auth error quotes it as "run `<login_hint>`".
- **Grok.** Grok Build's own agent. Refused tools are passed as `--deny`
  rules. Grok starts no subagent under `--deny Edit`, so `Task` needs an
  edit tool on the allowlist too. Its built-in `env` turns off its
  loading of Claude and Cursor skills (`GROK_CLAUDE_SKILLS_ENABLED=0`,
  `GROK_CURSOR_SKILLS_ENABLED=0`); clear `agent.env` to keep them. Skills in
  `.grok/skills` still load. Auto-compaction (`_x.ai/session_notification`)
  arrives as `AgentEvent::Compact` with no summary.

### OpenAI-compatible endpoints

The `compatible` provider runs the agent loop itself against any server
that speaks an OpenAI API. Build it with
`CompatibleHarness::new(CompatibleConfig { provider })`. On
`CompatibleProvider`, set `id` (a lowercase kebab slug that is not a built-in
provider's), `base_url`, `api_key` (optional) and `api`.

`base_url` is the server root or the full API root. A URL with no path
(`https://api.openai.com`, `http://localhost:1234`) gets `/v1` appended; a
URL with a path is used as given, so `https://api.openai.com/v1`, Gemini's
`https://generativelanguage.googleapis.com/v1beta/openai` and Azure's
`https://<resource>.openai.azure.com/openai/v1` all work. Trailing slashes
are ignored. Below, `{api_root}` is the resulting root.

| `api` | Request | Notes |
|---|---|---|
| `Responses` (default) | `POST {api_root}/responses` | OpenAI, LM Studio, llama.cpp |
| `ChatCompletions` | `POST {api_root}/chat/completions` | Nearly every server: vLLM, Ollama, DeepSeek, OpenRouter, Groq, LM Studio |

Both wires share the same loop, tools, history rebuild, events, cancel and
steering. Both stream (with a plain-JSON fallback). Chat Completions
thinking comes from `delta.reasoning_content` or `delta.reasoning`.

- **Models.** `models` is optional. Without it, `Provider::models()` reads
  `GET {api_root}/models` and `cached_models()` returns the last good
  list. Apps can call `Client::new(&provider).list_models()` to fill a
  picker when the user adds an endpoint. `validate_compatible_providers`
  checks a list of user-edited endpoints.
- **Flags.** A `CompatibleFlagDim::wire` must be on the selected API's
  allowlist. Responses: `reasoning.effort`, `reasoning.summary`,
  `text.verbosity`, `temperature`, `max_output_tokens`. Chat Completions:
  `reasoning_effort`, `verbosity`, `temperature`, `max_tokens`,
  `max_completion_tokens`. `compatible_flag_preset("openai")` and
  `("openai-chat")` give stock effort and verbosity dimensions. Only
  declared models carry flags, and only values present in
  `TurnRequest.flags` are sent.
- **Tools.** The app's `ToolHost` goes in `cx.tools`. The harness advertises
  what `tools(allowed)` returns, so filter by `allowed` there, and it
  refuses calls the allowlist does not grant. There are no builtins (see
  [Coding tools](#coding-tools)) and no permission prompts: the `ToolHost`
  does its own checks. `ToolOutcome` images follow the results in a user
  message, are recorded on the `tool_result` block and replayed. A model
  that refuses the request gets it again with a note instead of the images.
  Calls to `read_only` tools in one round run in parallel. `halt` on a
  `ToolOutcome` ends the turn after that call: `run_turn` returns `Ok`
  (see [Ending a turn from a tool](#ending-a-turn-from-a-tool) for MCP
  harnesses).
- **History.** Set `cx.history` and `TurnRequest.user_message_id` (see
  [Resume and fork](#resume-and-fork)); the history source's
  `image_root()` resolves stored image paths when history is replayed.
- **Instructions.** Each round sends an environment block (working
  directory, platform, date), the cwd's `AGENTS.md` (else `CLAUDE.md`),
  then `system_prompt` and `append_system_prompt`. Set
  `CompatibleConfig::omit_environment` to drop the first two when your
  prompts describe the environment themselves.
- **ChatGPT.** `CompatibleHarness::with_chatgpt(auth)` speaks the ChatGPT
  Codex route: `POST {base_url}/responses` (e.g.
  `https://chatgpt.com/backend-api/codex`) whatever `api` says, streamed
  and stateless (`store: false`, encrypted reasoning requested and each
  round's output items replayed on the next). `auth` is an `Authorize` that
  sets the OAuth headers before every request: `ChatGptLogin` below, or your
  own, which can refresh tokens, replace one the endpoint refused
  (`Authorize::reauthorize`) and keep the turn on one account
  (`Authorize::for_turn`). `status()` reports whether the account is signed
  in and does not call the endpoint.

#### ChatGPT sign-in

`ChatGptLogin` (feature `chatgpt`) signs in to a ChatGPT account, without a
Codex install, and authorizes the route above, so turns run on the user's
ChatGPT plan instead of an API key. Hand it to the provider and the app signs
in like on any other: `caps().browser_login` is true, and `start_login`,
`wait_login` and `cancel_login` are the provider's. Keep the `ChatGptLogin`
for what only it has (device codes, saved accounts, `logout`):

```rust
use std::sync::Arc;

use saddler::Provider;
use saddler::providers::chatgpt::{ChatGptConfig, ChatGptLogin};
use saddler::providers::compatible::{
    CompatibleConfig, CompatibleHarness, CompatibleProvider,
};

# async fn demo() -> Result<(), saddler::ProviderError> {
let login = Arc::new(ChatGptLogin::new(ChatGptConfig {
    originator: "my-app".into(),
    ..ChatGptConfig::new("/path/to/chatgpt-auth.json")
}));
let provider = CompatibleHarness::new(CompatibleConfig {
    provider: CompatibleProvider {
        id: "chatgpt".into(),
        base_url: "https://chatgpt.com/backend-api/codex".into(),
        ..Default::default() // set `models`
    },
    ..Default::default()
})
.with_chatgpt(login.clone());
let pending = provider.start_login().await?;
println!("open {}", pending.auth_url);
let status = provider.wait_login(&pending.login_id).await?;
# let _ = status;
# Ok(())
# }
```

- **Sign-in.** One at a time. The browser flow needs localhost port 1455 or
  1457; `ChatGptLogin::start_device_login` returns a `user_code` to enter on any device
  instead. `cancel_login` stops either. Pass a saved account's id to accept
  only that account.
- **Accounts.** The auth file (mode 0600) keeps every account that signed in;
  `status()` lists them and the signed-in one. A running turn stays on the
  account it started with. `logout()` deletes the signed-in account's tokens.
- **Tokens.** `access(None)` returns the signed-in account and a current
  token for your own requests; `access(Some(token))` says that token was
  refused and refreshes it. Refresh tokens are single-use: keep one
  `ChatGptLogin` per file and call `shutdown()` before exiting, which waits
  for a running refresh to be saved.
- **Models.** Set `CompatibleProvider::models`, e.g. to what
  `ChatGptLogin::models()` returns: the account's models, fetched on each
  call. The ChatGPT route's own list is not in the format the provider's
  `models()` reads.

## Guides

### Tools

```rust
use saddler::{ToolCallMeta, ToolHost, ToolOutcome, ToolSpec};

struct MyTools;

#[async_trait::async_trait]
impl ToolHost for MyTools {
    fn tools(&self, _allowed: Option<&[String]>) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "lookup".into(),
            description: "Looks a key up.".into(),
            schema: serde_json::json!({"type": "object", "properties": {"key": {"type": "string"}}}),
            ..Default::default()
        }]
    }

    async fn call(&self, name: &str, args: &str, _meta: ToolCallMeta) -> ToolOutcome {
        ToolOutcome { text: format!("{name}({args})"), ..Default::default() }
    }
}
```

Start one `saddler::mcp::Server` per app (`Server::new()`, then
`start().await`), then register the host for each turn:

```rust
use std::sync::Arc;

use saddler::{ToolHost, TurnRequest};

fn with_tools(
    server: &saddler::mcp::Server,
    tools: Arc<dyn ToolHost>,
) -> (TurnRequest, saddler::mcp::Registration) {
    let allowed = Some(vec!["mcp__app__lookup".to_string()]);
    let (host_mcp, registration) = server.register("app", tools, allowed.clone(), None);
    let req = TurnRequest {
        prompt: "Look up `x`.".into(),
        host_mcp: Some(host_mcp),
        allowed_tools: allowed,
        ..Default::default()
    };
    (req, registration)
}
```

`ToolOutcome.images` (`ToolImage { mime, data }`, base64) reach MCP
harnesses as image content after the text; the compatible provider sends
them in a user message after the results. Set `ToolSpec.read_only` on tools
that change nothing: Claude Code and Codex then run their calls in parallel
(MCP's `readOnlyHint`), so `ToolHost::call` must cope with overlapping calls.
A call may run as long as it needs: when it takes over 15 s and the
client accepts `text/event-stream`, the server switches the response to an
event stream with a keepalive every 15 s (`notifications/progress` when the
client sent a progress token), then sends the result. A client that hangs up
cancels `ToolCallMeta.cancel`.

Set `ToolSpec.title` to name a tool in permission prompts and lists, and
return `ToolHost::instructions()` to tell the model how the tools fit
together. `Server::register_keyed(key, ..)` gives every turn with the same key
the same URL, for harnesses that hold on to it.

Keep the `Registration` alive until the turn ends; dropping it revokes the
URL. The MCP server filters by the allowlist, so an MCP-only `tools` may
ignore `allowed` (the compatible provider relies on it, see above). Extra
user-configured servers go in `TurnRequest.mcp_servers` as `McpAttach`
(`saddler::mcp::McpServer` is a settings type for them; map the enabled ones).

#### Ending a turn from a tool

A tool that should end the turn (say, a question for the user) returns
`ToolOutcome { halt: true, .. }`. The compatible provider runs tools
in-process and stops by itself. MCP harnesses (Claude, Codex, Cursor, ACP)
cannot be told to stop by a tool result, so the app ends the turn:
`Registration::halted()` fires once a halting call's response has gone out,
the app cancels the turn, and it treats the `Canceled` error as a clean halt
with `*e.partial` as the result. Cancel on the first `ToolResult` event after
`halted` fires, not right away, so the harness has reported the tool's result
(and a `Recorder` stores it) before it is stopped:

```rust
use std::sync::Arc;

use saddler::{
    AgentEvent, ErrorKind, EventSink, Provider, ProviderError, TurnContext, TurnRequest,
    TurnResult,
};
use tokio_util::sync::CancellationToken;

async fn run(
    provider: &dyn Provider,
    req: TurnRequest,
    registration: &saddler::mcp::Registration,
    sink: Arc<dyn EventSink>,
) -> Result<TurnResult, ProviderError> {
    let (cancel, halted) = (CancellationToken::new(), registration.halted());
    let (stop, fired) = (cancel.clone(), halted.clone());
    let sink = move |ev: AgentEvent| {
        let result = matches!(ev, AgentEvent::ToolResult(_));
        sink.emit(ev);
        if result && fired.is_cancelled() {
            stop.cancel();
        }
    };
    match provider.run_turn(req, TurnContext::new(cancel, Arc::new(sink))).await {
        Err(e) if e.kind == ErrorKind::Canceled && halted.is_cancelled() => Ok(*e.partial),
        r => r,
    }
}
```

Either way the turn comes back `Ok`, so record it with `finish`. A halted
MCP turn's result has no final text or usage, and the harness may have
started other calls of the same batch before it stopped.

### Coding tools

`coding_tools::CodingTools` (feature `coding-tools`) is a `ToolHost` with
Read, Edit, Write, Glob, Grep and Bash. It is for the compatible provider; the
other harnesses bring their own. Keep one per session, and give each turn a
clone with that turn's permissions:

```rust
use std::sync::Arc;

use saddler::coding_tools::{CodingTools, READ_ONLY_TOOLS};
use saddler::{PermissionAsker, TurnContext, TurnRequest};

fn attach(
    session: &CodingTools, // CodingTools::new(project_dir)
    asker: Arc<dyn PermissionAsker>,
    req: &mut TurnRequest,
    cx: &mut TurnContext,
) {
    if req.read_only {
        req.allowed_tools = Some(READ_ONLY_TOOLS.map(String::from).to_vec());
    }
    let tools = session
        .clone()
        .with_permissions(req.permission_mode, Some(asker))
        .with_env_scrub(req.env_scrub.clone());
    cx.tools = Some(Arc::new(tools));
}
```

- **Permissions.** Read, Glob and Grep run without asking. Edit, Write and
  Bash follow the `PermissionMode`; under `Ask` your `PermissionAsker` gets
  each call and can answer by its own rules or ask the human. Without
  `with_permissions` they are refused.
- **Files** stay inside the project directory, symlinks included. Edit and
  Write refuse a file the session has not read, or that changed since, also
  while the human was deciding.
- **Bash** is not sandboxed: a command can reach whatever the app can. Each
  call is a new shell with the app's `PATH` plus what your login shell adds,
  stopped after two minutes (the model can ask for up to ten) or when the turn is cancelled.
- **Search** has ripgrep built in, so `rg` need not be installed.
- **Images.** Read returns images and (feature `pdf`) PDF pages as
  `ToolOutcome.images`.

To serve them next to your own tools, put them in your `ToolHost`: add
`tools(allowed)` to your list, and pass calls for `coding_tools::TOOLS` on.

### Permissions

`TurnRequest.permission_mode` decides tool calls outside `allowed_tools`:

- `Deny` (default): refuse them.
- `Ask`: ask a human through the provider's `PermissionRoute`.
- `Bypass`: run everything.

Implement `PermissionAsker` and wire it both ways: Claude Code
(`McpPromptTool`) calls the MCP server's prompt tool, which forwards to the
asker given to `register`; Codex and ACP (`Callback`) call `cx.permissions`.
Cursor and compatible (`None`) never ask.

```rust
use std::sync::Arc;

use saddler::{
    PermissionAbandoned, PermissionAsker, PermissionDecision, PermissionMode, PermissionRequest,
    ToolHost, TurnContext, TurnRequest,
};

struct AskTheUser;

#[async_trait::async_trait]
impl PermissionAsker for AskTheUser {
    async fn ask(&self, req: PermissionRequest) -> Result<PermissionDecision, PermissionAbandoned> {
        // Show `req.summary` ("Bash: rm -rf build") and wait for the answer.
        let allow = req.tool == "Read";
        let reason = if allow { "" } else { "The user declined." };
        Ok(PermissionDecision { allow, reason: reason.into(), ..Default::default() })
    }
}

fn ask_the_user(
    server: &saddler::mcp::Server,
    tools: Arc<dyn ToolHost>,
    req: &mut TurnRequest,
    cx: &mut TurnContext,
) -> saddler::mcp::Registration {
    let asker: Arc<dyn PermissionAsker> = Arc::new(AskTheUser);
    let (host_mcp, registration) =
        server.register("app", tools, req.allowed_tools.clone(), Some(asker.clone()));
    req.host_mcp = Some(host_mcp);
    req.permission_mode = PermissionMode::Ask;
    cx.permissions = Some(asker);
    registration
}
```

The asker should return promptly when the turn is cancelled
(`Err(PermissionAbandoned)` is fine). A denial's `reason` goes back to the
model. `remember: true` on an allow asks the harness not to ask again
(Codex: for the session, except MCP tools; ACP: the agent's allow-always
option; Claude ignores it). `saddler::permission::summary(tool, input)` renders the same
one-line summary for transcripts.

### Steering

A steer adds a user message to a running turn. Arm it only when
`caps().steer` is not `None`, and keep the sender:

```rust
use saddler::{Provider, Steer, SteerInbox, SteerSupport, TurnContext};
use tokio::sync::mpsc;

fn arm_steering(provider: &dyn Provider, cx: &mut TurnContext) -> Option<mpsc::Sender<Steer>> {
    if provider.caps().steer == SteerSupport::None {
        return None;
    }
    let (tx, rx) = mpsc::channel(8);
    cx.steer = Some(SteerInbox(rx));
    Some(tx)
}

/// Whether the text reached the running turn; `false` means send it as the
/// next turn instead.
async fn steer(tx: &mpsc::Sender<Steer>, text: &str) -> bool {
    let (steer, delivered) = Steer::new(text, Some(String::new()));
    tx.send(steer).await.is_ok() && delivered.await.unwrap_or(false)
}
```

`Some(display)` makes a plain steer (a chat follow-up): delivered as is and
recorded as a user message (`AgentEvent::User`). `None` is an orchestrator
steer, prefixed with "Steer (follow this; ...)" or the text given to
`Steer::with_prefix`. Claude delivers after the
next tool result, Codex through `turn/steer`, OpenCode and Antigravity as a
second prompt in the running turn, Grok through its `_x.ai/interject`,
compatible between rounds. An ACP agent that refuses gets the steer when its
running prompt ends, inside the same `run_turn`;
Cursor (`LiveOrRestart`) may cancel and continue in a new run inside the same
`run_turn`.

`Steer::with_images(images)` adds pictures, marked in the text like those of a
turn (see [Images](#images)). Every provider that steers takes them; Cursor
always continues in a new run for those.

### Cancel

`cx.cancel` is a `CancellationToken`; keep a clone and cancel it. The
provider stops the harness (process-group kill, `turn/interrupt`,
`session/cancel`), emits nothing further, and `run_turn` returns
`Err` with `kind == ErrorKind::Canceled` and whatever it had in `partial`.

```rust
use std::sync::Arc;

use saddler::{EventSink, Provider, ProviderError, TurnContext, TurnRequest, TurnResult};
use tokio_util::sync::CancellationToken;

async fn run_until_ctrl_c(
    provider: &dyn Provider,
    req: TurnRequest,
    sink: Arc<dyn EventSink>,
) -> Result<TurnResult, ProviderError> {
    let cancel = CancellationToken::new();
    let run = provider.run_turn(req, TurnContext::new(cancel.clone(), sink));
    tokio::pin!(run);
    tokio::select! {
        r = &mut run => r,
        _ = tokio::signal::ctrl_c() => {
            cancel.cancel();
            run.await
        }
    }
}
```

### Sessions

`saddler::session::Sessions` runs turns on a stored session and works out
how the provider gets the conversation so far. Use it unless the app needs
its own turn plumbing ([Resume and fork](#resume-and-fork) shows the
pieces it uses).

Put per-turn context (the open tab, the editor's contents) in
`turn_append_prompt`, not in `prompt`. Every provider sends it after the
prompt on that turn's user message, so the system prompt (and the provider's
prompt cache) stays the same across turns. It is not stored in the user row,
so transcript replays after a switch or fork, and history rebuilds, never
resend old context.

```rust
use std::sync::Arc;

use saddler::{
    AgentEvent, Provider, ProviderError, SessionId, TurnContext, TurnRequest, TurnResult,
};
use saddler::session::Sessions;
use tokio_util::sync::CancellationToken;

async fn send(
    sessions: &Sessions,
    session: &SessionId,
    provider: &dyn Provider,
    prompt: &str,
) -> Result<TurnResult, ProviderError> {
    let sink = |ev: AgentEvent| {
        if let AgentEvent::TextDelta { text, .. } = ev {
            print!("{text}");
        }
    };
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(sink));
    let req = TurnRequest {
        prompt: prompt.into(),
        cwd: std::env::current_dir().unwrap_or_default(),
        include_partials: true,
        ..Default::default()
    };
    sessions.run_turn(session, provider, req, cx).await
}
```

`run_turn` writes the user row (text and `image` blocks through
`attach::user_content_blocks`), records the turn's events with a `Recorder`
(the app's sink still sees every event), and stores the provider's new
handle as the session's `provider_ref`, noting which provider owns it. It
sets `session_id`, `user_message_id`, `resume_session` and `fork_session`
on the request; set everything else (tools, permissions, model) as usual.
Run one turn per session at a time.

Stored ids are typed: `saddler::SessionId` and `MessageId`, so one
cannot be passed for the other. They deref to `str`; make one from an id
the app kept with `SessionId::from(text)`. A provider's resume handle
(`TurnResult.session_id`, `resume_session`) is a plain string.

**Resume.** When the stored handle came from this provider and
`resume_handle_fits` accepts it, the turn resumes it. The request also
carries the prompt an inject would have sent (preamble + prompt, see below)
as `resume_fallback_prompt`: if the harness no longer knows the session
(a Codex thread missing from its home, an ACP or Cursor session gone) and
starts a fresh one, that is what the model gets, so the conversation
survives.

**Switching providers.** Run the next turn with a different provider; there
is no switch call. A provider that keeps its own history
(`HistoryMode::Native`) but does not own the stored handle gets the stored
transcript as a preamble in front of the prompt, sent on stdin:

```text
This chat was forked from an earlier conversation. Continue from the <transcript> below. Do not re-greet; pick up where it left off.

<transcript>
<message role="user">
<text>My cat is named Miso.</text>
</message>
...
</transcript>

What is my cat's name?
```

The transcript keeps text, tool calls and their results (tool bodies
clipped to 8 KiB) and drops thinking. After a finished compaction with a
summary it starts at that summary. Images appear as
`<image name mime path/>` references; set
`Sessions::new(store).with_image_root(dir)` to the directory the app keeps
them in so relative paths resolve; app-history providers get the same root
through `StoreHistory`.
Image bytes are not sent again. The stored user row holds only the prompt.
From then on the new provider resumes its own handle. Switching back
resumes the first provider's handle only if no other provider has stored a
handle since and it still fits; otherwise it injects too. `HistoryMode::App`
providers (compatible) get `cx.history = StoreHistory` and rebuild input
from the transcript themselves, so they never get a preamble.

**Fork and rewind.**

```rust
use saddler::SessionId;
use saddler::session::Sessions;

async fn branch(sessions: &Sessions, session: &SessionId) -> saddler::store::Result<SessionId> {
    let t = sessions.store().transcript(session).await?;
    // Keep the first exchange in a new session and continue there.
    let fork = sessions.fork(session, &t[1].id).await?;
    // Drop the last exchange from the original.
    if t.len() > 2 {
        sessions.rewind(session, &t[t.len() - 3].id).await?;
    }
    Ok(fork.id)
}
```

- `fork(session, at_message)` makes a new session that shares the messages
  up to and including `at_message` (`SessionStore::fork`); app `config`
  fields are copied. Its first turn injects that prefix. The parent keeps
  its handle and resumes as before. A fork at the latest message of a
  parent with a handle uses the provider's own fork instead
  (`caps().native_fork`, Claude): the first turn resumes the parent's handle
  with `fork_session`, as long as the same provider runs it and the parent
  has not moved on.
- `rewind(session, to_message)` drops every message after `to_message` and
  the provider handle, so the next turn injects the rest.
- **Retry.** Set `user_message_id` to your own id on the first attempt and
  pass the same request again to retry: a row with that id is reused and
  anything after it dropped, so the transcript and the preamble do not
  repeat the prompt. A prompt that already starts with the preamble is not
  wrapped again.

- **Continue.** `run_turn_as(session, provider, TurnInput::Continue, req, cx)`
  goes on from a turn that was cut off: no row is added and none is dropped,
  and `prompt` ("Continue where you left off.") only reaches the model.
  `TurnInput::Retry(id)` and `TurnInput::New` are what `run_turn` picks from
  `user_message_id`.

**Running the turn yourself.** `prepare(session, provider, input, req)` writes
the user row and returns the request (and `history`) ready for
`Provider::run_turn`; `complete(&prepared, &result)` stores the handle and its
owner afterwards, with `&error.partial` after a failure. `run_turn` is those
two around a `Recorder`.

**An app that already has sessions.** Its chats keep resuming:

1. Import each conversation once with `append_message`, or replay its events
   through a `Recorder` with `set_created_at` for the original times.
2. `adopt_handle(session, provider_id, handle)` with the id of the provider
   that ran the chat last and its resume handle. Do not rely on
   `Session::provider`: it only stands in for the owner until one is stored,
   and an app may change it when the user picks another provider.
3. When a handle is known to be useless (another machine, a changed system
   prompt), `invalidate_handle(session)` makes the next turn start from the
   transcript. To start fresh in the same chat, also set `history_after_id`
   to its last message, on that turn and the ones after it.

Its state lives in the session `config` under the `saddler` key (the owning
provider id, a pending native fork); leave that key alone.

### Resume and fork

The pieces `Sessions` uses, for apps that run turns themselves.
`caps().history` says who keeps the conversation.

**Native** (Claude, Codex, Cursor, ACP): the harness keeps it. Store
`TurnResult.session_id` (the `Recorder` saves it as the session's
`provider_ref`) and pass it back as `resume_session` after checking it still
fits. A handle the harness no longer knows starts a fresh session, which
gets `resume_fallback_prompt` instead of `prompt` when it is set: put the
stored conversation there (as `Sessions` does) or the model starts blank.

```rust
use saddler::{Provider, TurnRequest};
use saddler::store::Session;

fn resume(provider: &dyn Provider, session: &Session, req: &mut TurnRequest) {
    let handle = session.provider_ref.clone().unwrap_or_default();
    if provider.resume_handle_fits(&handle) {
        req.resume_session = handle;
    }
    req.session_id = session.id.clone();
}
```

**App** (compatible): the provider rebuilds input from the transcript every
turn. Give it `cx.history = Some(Arc::new(StoreHistory::new(store)))`, set
`session_id`, and set `user_message_id` to the user row the app just wrote
(the rebuild skips it and appends `prompt` itself). An empty
`user_message_id` keeps every row. `history_after_id` drops
everything through a message (`Sessions` applies it to native providers'
preambles too).

**Fork.** `SessionStore::fork(session, at_message, NewSession)` makes a new
session sharing the prefix. For `App` providers, run the next turn on the
fork's id and the history follows. Claude (`native_fork`) forks its own
session too: resume the parent's handle with `fork_session: true` and the
result carries the fork's new handle; it forks the conversation as it
stands, so it matches a store fork at the last message. Codex, Cursor and
ACP cannot fork: a forked session starts a fresh provider session.

**One-off turns.** `ephemeral: true` keeps a turn (a title, a one-shot
generation) out of the harness's own history: Claude runs with
`--no-session-persistence`, Codex on an ephemeral thread, ACP agents by
deleting the session afterwards (see the ACP section). The handle it
returns is not resumable. Other providers ignore it.

### Images

Check `caps().images`. Put each image in `TurnRequest.images` as a
`UserImage` (base64 `data`, `mime`, `id`, and the `path` the app saved it
under) and mark where it goes in the prompt with
`saddler::attach::marker(id)` (`⟦attachment:<id>⟧`);
`attach::ensure_markers` appends any missing markers. Claude interleaves
images at their markers; the others send the text plus the images in marker
order. To record the user row, `attach::user_content_blocks(prompt, display,
images)` splits it into text and `image` blocks (paths only; the bytes stay
on disk). Where those bytes live is the app's choice; tell saddler the
directory once (`Sessions::with_image_root`, or
`StoreHistory::new(store).with_image_root(dir)` without the session layer)
and relative paths resolve under it: the compatible provider reloads them
when it rebuilds history, and an injected transcript references them by
path.

Other files (PDFs, logs, source files) have no attachment type: save the
file where the agent can read it (its `cwd` or a temp dir) and put the path
in the prompt. Claude Code, Codex, Cursor and ACP agents open files with
their own tools.

### Errors and retry

`run_turn` has two failure shapes:

- `Err(ProviderError)`: the turn did not complete. `kind` is `Canceled`,
  `Transient` (the provider knows it clears), `Auth` (see
  `status().login_hint`), `Unavailable` (not installed or configured) or
  `Failed`. `partial` holds the resume handle, partial text and the CLI's
  stderr tail. `ErrorKind`, like `AgentEvent` and the capability enums, is
  `#[non_exhaustive]`: match it with a `_` arm.
- `Ok(TurnResult { is_error: true, .. })`: the harness finished but reported
  failure (max turns, an execution error, an answer that did not match
  `output_schema`); `subtype` and `text` say why.

`ProviderError::transient()` says whether Retry is worth offering: the kind,
then a list of rate-limit, quota, overload and network phrases in the error
and its partial result. `error::is_transient_text` checks one plain string.
`error::classify` does the same for either shape and returns a
`Failure { kind, reason, transient }`; `kind` is
`LoginExpired(provider)` when the text says a sign-in ran out:

```rust
use saddler::error::classify;
use saddler::{ErrorKind, Failure, ProviderError, TurnResult};

/// What to show and whether to offer Retry; `None` for success and
/// cancellation.
fn failure(result: &Result<TurnResult, ProviderError>) -> Option<Failure> {
    match result {
        Ok(r) if !r.is_error => None,
        Ok(r) => Some(classify(None, r)),
        Err(e) if e.kind == ErrorKind::Canceled => None,
        Err(e) => Some(classify(Some(e as &(dyn std::error::Error + 'static)), &e.partial)),
    }
}
```

### Events

What each `AgentEvent` means for a UI, and what the `Recorder` keeps:

| Event | Meaning | Recorded |
|---|---|---|
| `Init` | The harness started; carries the resume handle so far, the model and MCP server states (a `failed` host server means the app's tools are missing). | handle → `provider_ref` |
| `TextDelta`, `ThinkingDelta` | Streaming fragments (`include_partials` and `caps().partials`). | parent-turn text only if the turn stops before its `Text` (see below) |
| `Text` | A complete assistant text block. It repeats the deltas: replace them. | `text` block |
| `Thinking` | A complete reasoning block; empty text plus a signature when redacted. | `thinking` block |
| `ThinkingTokens` | A running token estimate for redacted thinking ("thinking ~N tokens"). | on the next `thinking` block |
| `Step` | A tool call: raw `name` and `input`, plus a one-line `summary`. Render with `provider.display_tool(name, input)`. | `tool_use` block |
| `ToolInput` | The arguments of an earlier `Step` that had none (Codex MCP calls report them on completion). | written to the `tool_use` block |
| `ToolResult` | A tool finished; pairs with its `Step` by `id`. | `tool_result` block (user message) |
| `Usage` | The latest context footprint, for a context meter. | no |
| `Notice` | Status text (API retry, ...). | no |
| `Compact` | Context compaction `started` / `done` / `failed`. | `compact` block (done only) |
| `User` | A delivered plain steer; `images` come without their bytes. | user message |
| `Fallback` | The model handed off and/or earlier frames (by `uuid`) are void. | retraction + `fallback` block |
| `PlanProposal` | A plan from Cursor's `createPlan`, for an approval UI. | no |
| `TurnEnd` | A result frame. `duration_ms > 0` marks the real end; a restart steer can produce more than one. | completes the message with usage |

Events with a non-empty `parent` (`ev.nested()`) come from a Task subagent;
show them inside that call's card or skip them.

### Usage

With the `usage` feature, `usage_probe()` on `ClaudeProvider`,
`CodexProvider` and `CursorProvider` (each behind an `Arc`) reads how much of
the subscription is used, with the login the provider already has.
`compatible::chatgpt_usage_probe(auth, client)` does the same for a ChatGPT
account your `Authorize` signs in.

```rust
use std::sync::Arc;

use saddler::ErrorKind;
use saddler::providers::codex::CodexProvider;
use saddler::providers::usage::UsageProbe;

async fn show(codex: &Arc<CodexProvider>) {
    let probe: Arc<dyn UsageProbe> = codex.usage_probe();
    match probe.fetch().await {
        Ok(quota) => {
            for w in quota.windows {
                println!("{}: {:.0}% used, resets {:?}", w.label, w.used_pct, w.resets_at_ms);
            }
        }
        Err(e) if e.kind == ErrorKind::Auth => println!("sign in again"),
        Err(e) if e.kind == ErrorKind::Transient => println!("keep the last reading: {e}"),
        Err(e) => println!("no usage: {e}"),
    }
}
```

A fetch is one reading. Polling, caching, keeping the last good reading and
the wording are yours. `Quota::email` names the account, when the service or
the login does. `QuotaWindow::id` is stable (`five_hour`,
`seven_day`, `seven_day_<model>`, `billing`, `extra`); `Quota::models` splits
Cursor's included usage by model. A login that is only an API key has no plan
quota: `Unavailable` for Codex, `Auth` for Cursor (it needs the browser
sign-in).

| Probe | Login | When it expires |
|---|---|---|
| Claude | The Claude Code login: the macOS Keychain item or the credentials file, whichever is newer. macOS may ask the user to allow the read. | `claude auth status` renews it |
| Codex | `auth_json()` | `refresh_login()`, once per fetch |
| Cursor | `session()` | `session()` renews it |
| ChatGPT | your `Authorize`, e.g. a `ChatGptLogin` | `authorize` renews it, `reauthorize` when refused |

Claude, Codex and ChatGPT requests carry your `ClientInfo` (the config's
`client`, or the argument) as their client name.

### Recording transcripts

The app writes the user message itself (`append_message` with
`Role::User`), then hands a `Recorder` to the turn as its sink. After
`run_turn`, call `finish` on `Ok` and `finish_failed` on `Err`:

```rust
use std::sync::Arc;

use saddler::{Provider, SessionId, TurnContext, TurnRequest};
use saddler::store::{Recorder, SessionStore};
use tokio_util::sync::CancellationToken;

async fn record(
    provider: &dyn Provider,
    store: Arc<dyn SessionStore>,
    session: &SessionId,
    req: TurnRequest,
) -> saddler::store::Result<()> {
    let recorder = Arc::new(Recorder::new(store, session, provider.id(), &req.model));
    let cx = TurnContext::new(CancellationToken::new(), recorder.clone());
    match provider.run_turn(req, cx).await {
        Ok(_) => recorder.finish().await,
        Err(_) => recorder.finish_failed().await,
    }
}
```

`flush().await` writes what has arrived so far, for reading the transcript
during a turn. To list a transcript's tool calls with their results and final
arguments, use `saddler::message::tool_calls(&messages)`.

Both close the open message, set the session idle and wait for every queued
write; `finish_failed` marks the open message `Error` (a failed turn emits no
`TurnEnd`). A cancelled or failed turn keeps every block completed before it
stopped, plus the text that was still streaming: parent-turn `TextDelta`s not
yet covered by a complete `Text` are stored as a `text` block on the last
assistant message. A complete `Text` always replaces its deltas, so a turn that
finishes normally stores each text once. Thinking deltas (no signature yet)
and nested subagent deltas are not stored.
To show events as well, wrap it: `move |ev| { ui(&ev); recorder.emit(ev) }`.

### Structured output

Set `TurnRequest.output_schema` to an `OutputSchema { name, schema }` and the
parsed answer comes back as `TurnResult.structured_output` (also on the
`TurnEnd` event). Check `provider.caps().structured_output` first: a provider
without it fails the turn with an `Unavailable` error instead of ignoring the
schema.

| Provider | Cap | How |
| --- | --- | --- |
| Claude Code | yes | `--json-schema`; the `result` frame's `structured_output`. |
| Codex | yes | `turn/start` `outputSchema`; the last agent message is parsed as JSON. A non-JSON answer fails the turn (`error_structured_output`). |
| Cursor | yes | `sdk.v1` `SendOptions.output_schema`; the run result's `structured_output`. A finished run without one (the reply did not match) fails the turn (`error_structured_output`). Needs a cursor-sdk 1.5.6+ bridge and a Claude, GPT or Grok model: Cursor rejects schemas for its Composer models. |
| ACP | no | `session/prompt` has no schema option. |
| OpenAI-compatible | yes | Strict `json_schema` (Responses `text.format`, Chat Completions `response_format`); the final reply is parsed as JSON (a ` ```json ` fence is stripped). Rounds that send tools go without the schema, since some servers reject the pair; if such a turn's final reply is not JSON, one more round runs with no tools and the schema set. A reply that is still not valid JSON fails the turn. Some servers ignore the schema: LM Studio's `/v1/responses` does, its Chat Completions honors it. |

OpenAI requires a strict schema (`additionalProperties: false`, every
property `required`). The `Recorder` stores the answer as a `text` block
when no assistant text already holds it, so stored transcripts and history
rebuilds include it.

### Store engines

| Engine | Feature | Open |
|---|---|---|
| `sqlite::SqliteStore` | `sqlite` (default) | `SqliteStore::open(conn, prefix)` over the app's `Arc<Mutex<rusqlite::Connection>>`, so the SDK's tables (all named with `prefix`) live in the app's database. |
| `jsonl::JsonlStore` | `jsonl` | `JsonlStore::open(dir)`: one append-only log per session in `dir`, one process per directory. Its module docs cover the record format, durability and recovery. |
| `memory::MemoryStore` | `memory` | `MemoryStore::new()`: tests and the reference implementation. |

To write your own, implement `saddler::store::SessionStore`. The trait covers
sessions, appending messages and blocks, completion, transcript, truncate,
fork and delete. Keep to its rules:

- Each call is atomic.
- Message order is an explicit index.
- Forks share their prefix messages with the parent session.
- Only `truncate_after` and `patch_config` change existing data. A log-based
  engine writes them as tombstone and patch records (see `jsonl.rs`).

Then run the conformance suite from your tests on a fresh, empty store:

```toml
[dev-dependencies]
saddler = { version = "0.4", default-features = false, features = ["conformance"] }
```

```rust
#[tokio::test]
async fn conformance() {
    let store = saddler::store::memory::MemoryStore::new(); // your engine here
    saddler::store::conformance::run(&store).await;
}
```

`run` panics on the first violation.

### Remote auth

With the `remote-auth` feature, an agent CLI can run in a sandbox without a
real token in it. The CLI signs in with stand-ins, its requests go through a
proxy the app runs outside, and the proxy swaps in the real credential. The
sandbox and the proxy are yours; saddler supplies the login, a
`remote_auth::RemoteAuth`:

- `stand_ins()`: the files (relative to the sandbox's home) and environment
  variables that sign the CLI in. They hold no secret, only what the CLI needs
  to know about the account (its id and plan). They are easy to
  guess, so make sure only your sandboxes reach the proxy.
- `routes()`: every request the proxy may take. Refuse the rest.
- `credential(route, stale)`: the headers for one request, and the stand-in
  bearer it must carry. When the host answers 401, ask again with the refused
  credential as `stale`: it is refreshed once, however many requests ask.

```rust
use saddler::ProviderError;
use saddler::providers::remote_auth::{Credential, RemoteAuth, Via};

/// The headers for a sandbox's request; `None` refuses it.
async fn sign(
    login: &dyn RemoteAuth,
    (method, host, path, bearer): (&str, &str, &str, &str),
    stale: Option<&Credential>,
) -> Result<Option<Vec<(String, String)>>, ProviderError> {
    let routes = login.routes();
    let Some(route) = routes.iter().find(|r| r.takes(method, host, path)) else {
        return Ok(None);
    };
    match route.via {
        Via::Signed => {
            let c = login.credential(route, stale).await?;
            Ok((c.stand_in == bearer).then_some(c.headers))
        }
        Via::Open => Ok(Some(Vec::new())),
        // `Via::Answer(json)`: check the bearer, then reply with `json`.
        _ => Ok(None),
    }
}
```

Get one from `remote_auth()` on an `Arc` of the provider:

| Provider | Login | Refreshed by |
|---|---|---|
| Claude Code | Claude Code's own store (keychain or `.credentials.json`) | `claude auth status` |
| Codex | the ChatGPT login (`auth_json()`); an API key is not lent | `refresh_login()` |
| ChatGPT sign-in | `ChatGptLogin::remote_auth(auth_file)`: the account signed in at its first use; `auth_file` is where the sandbox's own `ChatGptLogin` reads its stand-in | the auth file's refresh token |
| Cursor | the key turns use, exchanged for a bearer | a new exchange; a browser sign-in rotates its key |
| ACP | OpenCode's Zen key (and the app's ChatGPT login, if passed), Antigravity's Google login; `None` for other agents | `agy models` for Antigravity |
| compatible | `api_key` and `extra_headers` of an `https` endpoint; in the sandbox use `compatible::stand_in_key(id)` as the key and no headers | nothing |

To resume a session on another host, copy what
`ClaudeProvider::session_files(handle)` or `CodexProvider::session_files(handle)`
returns: the root and the files below it. These need no feature.

### Running agents in your own sandbox

What each CLI needs besides its own binary, `cwd`, a temp dir, network and the
app's MCP server on `127.0.0.1`:

| Agent | Programs | Folders it writes |
|---|---|---|
| Claude Code | on macOS `/usr/bin/security` (its login) | `~/.claude`, `~/.claude.json`, or `$CLAUDE_CONFIG_DIR` |
| Codex | `codex-code-mode-host`, next to the real `codex` binary (not the symlink) | `CodexConfig::home` |
| Cursor | the bridge's `node`, inside the bridge dir | `~/.cursor`, `CursorConfig::logs_dir` |
| OpenCode | `git` must start; a `git` that exits with an error is fine | `opencode` below `~/.local/share`, `~/.local/state`, `~/.cache` and `~/.config` (or their `XDG_*` dirs) |
| Antigravity | `/bin/sh`, which runs its hooks: without it nothing is refused | `<cache_dir>/acp-home/antigravity` |
| Grok | none known | `~/.grok` |

Codex's own sandbox does not start inside another: set
`CodexConfig::external_sandbox`. For logins that should stay outside, see
[Remote auth](#remote-auth).

## Feature flags

| Crate | Feature | Default | Enables |
|---|---|---|---|
| `saddler` | every feature below | harnesses + `sqlite` | the same feature on the crate it belongs to |
| `saddler-providers` | `claude`, `codex`, `cursor`, `acp`, `compatible` | all | each harness |
| `saddler-providers` | `chatgpt` | no | `chatgpt::ChatGptLogin`, ChatGPT sign-in for `compatible` (which it enables) |
| `saddler-providers` | `usage` | no | `usage_probe()` on the enabled harnesses (see [Usage](#usage)) |
| `saddler-providers` | `remote-auth` | no | `remote_auth` and each provider's `remote_auth()` (see [Remote auth](#remote-auth)) |
| `saddler-providers` | `testing` | no | `claude::testing::NdjsonScript` (plus hidden internals for this crate's own tests) |
| `saddler` | `coding-tools`, `pdf` | no | `saddler-coding-tools` as `coding_tools` (see [Coding tools](#coding-tools)); `pdf` lets Read show PDF pages |
| `saddler-store` | `sqlite` | yes | `sqlite::SqliteStore` (bundled SQLite) |
| `saddler-store` | `memory` | no | `memory::MemoryStore` |
| `saddler-store` | `jsonl` | no | `jsonl::JsonlStore` (one JSONL log per session) |
| `saddler-store` | `conformance` | no | `conformance::run` |
| `saddler-core` | `testing` | no | `testing` test doubles (`ScriptedProvider`, `EventRecorder`) |

## Live smoke tests

The normal test run uses only recorded CLI fixtures. Live tests run real CLIs
and are skipped unless `SADDLER_LIVE=1` is set and the CLI is installed and
logged in:

```sh
SADDLER_LIVE=1 cargo test -p saddler-providers --test claude -- live
SADDLER_LIVE=1 cargo test -p saddler-providers --test codex -- live
SADDLER_LIVE=1 cargo test -p saddler-providers --test acp -- live
SADDLER_LIVE=1 CURSOR_API_KEY=... SADDLER_CURSOR_INSTALL_DIR=... \
  cargo test -p saddler-providers --test cursor -- live
SADDLER_LIVE=1 SADDLER_COMPATIBLE_BASE_URL=... SADDLER_COMPATIBLE_MODEL=... \
  cargo test -p saddler-providers --test compatible -- live
```

For the compatible smoke, `SADDLER_COMPATIBLE_BASE_URL` takes the same
shapes as `base_url`, `SADDLER_COMPATIBLE_API_KEY` is optional, and
`SADDLER_COMPATIBLE_API=chat` selects Chat Completions instead of Responses.

Each agent harness also runs a `*live_host_tool` smoke (the Cursor one is
`live_turn_calls_host_tool`): a turn against a `saddler::mcp::Server` with an
allowed `add` tool and an unlisted `secret` tool, recorded into a
`MemoryStore`. It checks that the host saw only `add` with the requested
arguments, that the step is named `mcp__app__add` with those arguments, and
that the transcript pairs the tool_use with its result.

The `*live_steer` smokes send a picture into a running turn (part of the host
tool one on Claude, Codex and Cursor) and expect the answer to name its color.

The agent harnesses also have a `*refuses_writes` smoke (part of the host tool
one on Claude and Cursor): the agent is asked to write a file under `Deny`,
`read_only` and `Bypass`; only the last may leave one, and all three must
still answer. The weekly Drift workflow runs these against the newest
releases of the agents it has keys for. Run it before a release too
(`gh workflow run drift.yml`), and Antigravity's by hand: it only signs in
through the system keychain.

The README's Rust snippets compile as doctests of `saddler`
(`cargo test --doc --workspace --all-features`).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
