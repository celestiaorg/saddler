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
| `saddler` | All of the below in one dependency: core types at the root, the other crates as `providers`, `mcp`, `store` and `session`. Its features pass through to them. |
| `saddler-core` | Types and traits, no I/O: `Provider`, `TurnRequest`, `TurnContext`, `AgentEvent`, `EventSink`, `ToolHost`, `PermissionAsker`, `HistorySource`, `SteerInbox`, `ProviderError`, `Message`/`ContentBlock`. |
| `saddler-providers` | The harnesses: `claude`, `codex`, `cursor`, `acp`, `compatible` (one feature each). Also binary discovery (`discover::find_binary`) and login hints. |
| `saddler-mcp` | An MCP server on 127.0.0.1 that serves an app's `ToolHost` to harnesses, with an allowlist for each turn and permission routing. |
| `saddler-store` | The `SessionStore` trait, the `Recorder` event sink, the `sqlite`, `jsonl` and `memory` engines, and a conformance suite. |
| `saddler-session` | `Sessions`: turns on a stored session with resume, provider switching (the transcript carries over), fork and rewind. Also `transcript::transcript_xml`, the provider-neutral transcript replay. |

Depend on `saddler` (defaults: every harness and SQLite; pick the ones you
need), or on the individual crates:

```toml
[dependencies]
saddler = { version = "0.3", default-features = false, features = ["claude", "codex", "sqlite"] }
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
    runs Cursor's plan mode; the MCP server still enforces the host tools.
  - ACP pre-approves matching permission requests, rejects edits on a
    read-only list, and approves the agent's reads and writes inside its
    own saddler-owned settings dir.
  - `compatible` advertises what `ToolHost::tools(allowed)` returns and runs
    only listed calls.

  Anything not on the list follows `permission_mode` (see
  [Permissions](#permissions)).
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
| `steer` | `Live` | `Live` | `LiveOrRestart` | `None` | `Live` |
| `history` | `Native` | `Native` | `Native` | `Native` | `App` |
| `tool_transport` | `Mcp` | `Mcp` | `Mcp` | `Mcp` | `InProcess` |
| `native_fork` | yes | no | no | no | no |
| `images` | yes | yes | yes | yes | yes |
| `can_disable_tools` | yes | no | no | no | yes |
| `max_turns` | yes | no | no | no | yes |
| `partials` | yes | yes | yes | yes | yes |
| `user_mcp` (extra servers) | http, stdio | http, stdio | http, stdio | http, stdio | none |
| `structured_output` | yes | yes | yes | no | yes |

Model dimensions (effort, context, fast, ...) differ per model: read them
from `provider.models()` (`ModelChoice::flags`) and send the picks in
`TurnRequest.flags`. `FlagDimension::default_value` gives each default.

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
  `projects_dir` (Claude's `~/.claude/projects`; lets `resume_handle_fits`
  drop handles whose transcript Claude has pruned, makes a turn that still
  resumes one start fresh with `resume_fallback_prompt`, and moves a session
  begun in another directory into the project of the turn's `cwd`, the only
  place `--resume` looks; unset, Claude refuses those `--resume`s and the
  turn fails).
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
  registered with an asker; without `host_mcp`, `Ask` falls back to deny.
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
  Approvals reach `cx.permissions` under `Ask`; under `Deny` Codex never
  asks. The host MCP server gets `tool_timeout_sec = 2147483` (24 days; the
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
   downloads the pinned `cursor-sdk` wheel (1.5.6) from PyPI and checks it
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

Other config: `logs_dir` (bridge logs and pidfiles, so a restarted app reaps
bridges a crash left), `strict_config` (ignore `~/.cursor` and the repo's
`.cursor/rules` and `AGENTS.md`), `disallowed_tools` (e.g.
`cursor::DISALLOWED_BUILTINS`), `env` / `env_scrub`.

Cursor has no system prompt API, so the system prompt goes into the first
user message of each agent. It has no permission prompts either:
`permission_mode` does not apply, and Cursor's builtins run unprompted
(a read-only allowlist selects plan mode).

### ACP agents (OpenCode, Antigravity, Grok)

`AcpProvider` is one client for any Agent Client Protocol agent on stdio.
`acp::builtin_agents()` lists the shipped ones; describe others with an
`AcpAgent` (`id`, `label`, `bin`, `args`, `install_hint`, `login_hint`,
`blocked_tools`, `tool_block`, `env`, `ephemeral`).

| Agent | `id` | Binary | Login |
|---|---|---|---|
| OpenCode | `opencode` | `opencode acp` | `opencode auth login` |
| Antigravity | `antigravity` | `agy acp` | run `agy` once and sign in |
| Grok | `grok` | `grok agent stdio` | `grok login` |

- **Config.** `AcpConfig { agent, bin, cache_dir, env_scrub, idle_timeout }`.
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
  read its catalog and caches it for 5 minutes. No steering, no structured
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
  `<cache_dir>/acp-home/antigravity`, passed as `--gemini-dir`. It holds a
  hook that blocks `ask_question`, `manage_task` and `schedule`, and
  Antigravity caches MCP tool schemas and keeps plans there (saddler
  approves its reads and writes inside it). The sign-in stays in the system
  keychain, so signing in once with `agy` covers saddler too.
- **OpenCode.** Gets its config inline through `OPENCODE_CONFIG_CONTENT`:
  `question` is denied, and outside `Bypass` edits, shell and fetches are
  set to `ask` so they reach the permission gate. Nothing is written to the
  user's config or the working directory.
- **Grok.** Grok Build's own agent. Its built-in `env` turns off its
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
  refuses calls the allowlist does not grant. There are no builtins and no
  permission prompts: the `ToolHost` does its own checks. `ToolOutcome`
  images are dropped (only the text goes back). `halt` on a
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
  round's output items replayed on the next). Sign-in is yours: `auth` is
  an `Authorize` that sets the OAuth headers before every request, so it
  can refresh tokens and keep the turn on one account. `status()` pings
  without the ChatGPT body, so check the account yourself.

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
harnesses as image content after the text; the compatible provider drops
them. A call may run as long as it needs: when it takes over 15 s and the
client accepts `text/event-stream`, the server switches the response to an
event stream with a keepalive every 15 s (`notifications/progress` when the
client sent a progress token), then sends the result. A client that hangs up
cancels `ToolCallMeta.cancel`.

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
(Codex: for the session; ACP: the agent's allow-always option; Claude ignores
it). `saddler::permission::summary(tool, input)` renders the same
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
steer, prefixed with "Steer (follow this; ...)". Claude delivers after the
next tool result, Codex through `turn/steer`, compatible between rounds;
Cursor (`LiveOrRestart`) may cancel and continue in a new run inside the same
`run_turn`.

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
(the rebuild skips it and appends `prompt` itself). `history_after_id` drops
everything up to a message.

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
and its partial result. `error::classify` does the same for either shape and
returns the message to show:

```rust
use saddler::error::classify;
use saddler::{ErrorKind, ProviderError, TurnResult};

/// The message to show and whether to offer Retry; `None` for success and
/// cancellation.
fn failure(result: &Result<TurnResult, ProviderError>) -> Option<(String, bool)> {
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
| `ToolResult` | A tool finished; pairs with its `Step` by `id`. | `tool_result` block (user message) |
| `Usage` | The latest context footprint, for a context meter. | no |
| `Notice` | Status text (API retry, ...). | no |
| `Compact` | Context compaction `started` / `done`. | `compact` block (done only) |
| `User` | A delivered plain steer. | user message |
| `Fallback` | The model handed off and/or earlier frames (by `uuid`) are void. | retraction + `fallback` block |
| `PlanProposal` | A plan from Cursor's `createPlan`, for an approval UI. | no |
| `TurnEnd` | A result frame. `duration_ms > 0` marks the real end; a restart steer can produce more than one. | completes the message with usage |

Events with a non-empty `parent` (`ev.nested()`) come from a Task subagent;
show them inside that call's card or skip them.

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
saddler = { version = "0.3", default-features = false, features = ["conformance"] }
```

```rust
#[tokio::test]
async fn conformance() {
    let store = saddler::store::memory::MemoryStore::new(); // your engine here
    saddler::store::conformance::run(&store).await;
}
```

`run` panics on the first violation.

## Feature flags

| Crate | Feature | Default | Enables |
|---|---|---|---|
| `saddler` | every feature below except `testing` (core only) | harnesses + `sqlite` | the same feature on the crate it belongs to |
| `saddler-providers` | `claude`, `codex`, `cursor`, `acp`, `compatible` | all | each harness |
| `saddler-providers` | `testing` | no | `claude::testing::NdjsonScript` (plus hidden internals for this crate's own tests) |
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

The README's Rust snippets compile as doctests of `saddler`
(`cargo test --doc --workspace --all-features`).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
