# saddler

saddler is a Rust SDK for apps that drive local coding agents. It runs Claude
Code, Codex, Cursor, ACP agents (OpenCode, Antigravity, Grok) and
OpenAI-compatible endpoints behind one `Provider` trait. It also serves the app's own tools to
those agents over MCP, limits each turn to an allowlist of tools, streams
normalized events, and stores session transcripts. Apps keep their own UI,
prompts, tools and domain storage.

## Crates

| Crate | What it holds |
|---|---|
| `saddler-core` | Types and traits, no I/O: `Provider`, `TurnRequest`, `TurnContext`, `AgentEvent`, `EventSink`, `ToolHost`, `PermissionAsker`, `HistorySource`, `Message`/`ContentBlock`. |
| `saddler-providers` | The harnesses: `claude`, `codex`, `cursor`, `acp`, `compatible` (one feature each). Also binary discovery (`discover::find_binary`) and login hints. |
| `saddler-mcp` | An MCP server on 127.0.0.1 that serves an app's `ToolHost` to harnesses, with an allowlist for each turn and permission routing. |
| `saddler-store` | The `SessionStore` trait, the `Recorder` event sink, the `sqlite`, `jsonl` and `memory` engines, and a conformance suite. |
| `examples/minimal` | One turn with a real harness, one custom tool and a memory store. |

## Architecture

```
            TurnRequest + TurnContext
 app ───────────────────────────────────────▶ Provider (claude/codex/cursor/acp/compatible)
  │                                               │ spawns the CLI, parses its stream
  │                                               ▼
  │                                           AgentEvent ──▶ EventSink
  │                                                            ├─ app UI
  │                                                            └─ Recorder ──▶ SessionStore
  │
  └─ ToolHost ──▶ saddler_mcp::Server::register ──▶ HostMcp { name, url }
                                                       │ TurnRequest.host_mcp
                                                       ▼
                                      harness calls mcp__<name>__<tool> over HTTP
```

[`crates/saddler-providers/tests/integration.rs`](crates/saddler-providers/tests/integration.rs)
runs this whole picture hermetically (fake Claude, ACP and compatible
harnesses, a real MCP server, SQLite transcripts, history rebuild and fork).

- **Events.** A provider turns the harness's output (stream-json, the Codex
  app-server, the Cursor bridge's run stream, ACP) into `AgentEvent`s and emits them to `cx.sink` in order.
  The sink can be any `Fn(AgentEvent)`. `saddler_store::Recorder` is a sink
  that writes events into a `SessionStore` as messages and blocks. The app
  writes the user message itself, then calls `Recorder::finish` after the
  turn.
- **Tools.** The app implements `ToolHost` and registers it on a
  `saddler_mcp::Server` for each turn. `register` returns a `HostMcp` (the
  server name and a URL with a per-turn token) and a `Registration`. Dropping
  the `Registration` revokes the URL. Providers put `host_mcp` into the
  harness's MCP config. The model sees the tools as `mcp__<name>__<tool>`.
- **Allowlist.** `TurnRequest.allowed_tools` is a single list, and each
  harness applies it in its own way:
  - The MCP server lists and runs only the `mcp__<name>__*` entries. Other
    calls fail with "tool not allowed on this turn".
  - Claude passes the list through as `--allowedTools`, and denies the edit
    builtins plus a fixed set of unsafe builtins.
  - Codex picks a read-only sandbox when the list is read-only.
  - Cursor has no per-run allowlist. A list without Edit/Write/NotebookEdit
    runs Cursor's plan mode; the MCP server still enforces the host tools.
  - ACP pre-approves matching permission requests, rejects edits on a
    read-only list, and approves the agent's reads and writes inside its
    own saddler-owned settings dir (Antigravity caches MCP tool schemas and
    keeps plans there). A read-only list does not change the agent's mode;
    set `flags["mode"]` (e.g. `plan`) to pick one.
  - `compatible` exposes only the listed tools.

  Anything not on the list follows `permission_mode`. The default, `Deny`,
  refuses it. `Ask` sends the request to the `PermissionAsker`.
- **History.** Claude, Codex, Cursor and ACP keep the conversation themselves; store
  the `TurnResult.session_id` and pass it back as `resume_session`.
  `compatible` rebuilds input from the transcript each turn, so give it
  `cx.history = Some(Arc::new(StoreHistory(store)))`. It also runs tools in
  the same process through `cx.tools` instead of over MCP. Check
  `provider.caps()` instead of comparing provider ids.
- **Pooled processes.** Cursor keeps one bridge process per working
  directory. Call `provider.release_cwd(dir)` before deleting a directory and
  `provider.shutdown()` on exit.

## Cursor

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

Cursor has no system prompt API, so the system prompt goes into the first
user message of each agent.

## OpenAI-compatible endpoints

The `compatible` provider runs the agent loop itself against any server
that speaks an OpenAI API. Set `CompatibleProvider::base_url` to the server
root **without** `/v1` (`https://api.openai.com`, `http://localhost:1234`).
`CompatibleProvider::api` picks the wire:

| `api` | Request | Notes |
|---|---|---|
| `responses` (default) | `POST {base_url}/v1/responses` | OpenAI, LM Studio, llama.cpp |
| `chat_completions` | `POST {base_url}/v1/chat/completions` | Nearly every server: vLLM, Ollama, DeepSeek, OpenRouter, Groq, LM Studio |

Both wires share the same loop, tools, history rebuild, events, cancel and
steering. Both stream (with a plain-JSON fallback). Chat Completions
thinking comes from `delta.reasoning_content` or `delta.reasoning`.

- **Models.** `models` is optional. Without it, `Provider::models()` reads
  `GET {base_url}/v1/models` and `cached_models()` returns the last good
  list. Apps can call `Client::new(&provider).list_models()` to fill a
  picker when the user adds an endpoint.
- **Flags.** A `CompatibleFlagDim::wire` must be on the selected API's
  allowlist. Responses: `reasoning.effort`, `reasoning.summary`,
  `text.verbosity`, `temperature`, `max_output_tokens`. Chat Completions:
  `reasoning_effort`, `verbosity`, `temperature`, `max_tokens`,
  `max_completion_tokens`. `compatible_flag_preset("openai")` and
  `("openai-chat")` give stock effort and verbosity dimensions.
- **Structured output.** `TurnRequest.output_schema` is sent as a strict
  `json_schema` (Responses `text.format`, Chat Completions
  `response_format`). The final reply is parsed into
  `TurnResult.structured_output`, and `text` is kept. A reply that is not
  valid JSON fails the turn. Some servers ignore the schema; LM Studio's
  `/v1/responses` does, but its Chat Completions honors it.

## Structured output

Set `TurnRequest.output_schema` to an `OutputSchema { name, schema }` and the
parsed answer comes back as `TurnResult.structured_output` (also on the
`TurnEnd` event). Check `provider.caps().structured_output` first: a provider
without it fails the turn with an `Unavailable` error instead of ignoring the
schema.

| Provider | Cap | How |
| --- | --- | --- |
| Claude Code | yes | `--json-schema`; the `result` frame's `structured_output`. |
| Codex | yes | `turn/start` `outputSchema`; the last agent message is parsed as JSON. A non-JSON answer fails the turn (`error_structured_output`). |
| Cursor | yes | `sdk.v1` `SendOptions.output_schema`; the run result's `structured_output`. A finished run without one (the reply did not match) fails the turn (`error_structured_output`). Needs a cursor-sdk 1.5.6+ bridge. |
| ACP | no | `session/prompt` has no schema option. |
| OpenAI-compatible | yes | Strict `json_schema` (Responses `text.format`, Chat Completions `response_format`); the final reply is parsed as JSON. |

OpenAI requires a strict schema (`additionalProperties: false`, every
property `required`). The `Recorder` stores the answer as a `text` block
when no assistant text already holds it, so stored transcripts and history
rebuilds include it.

## Quick start

```sh
cargo run -p minimal                 # Claude Code
cargo run -p minimal -- codex
cargo run -p minimal -- opencode "What is 19 + 23? Use the add tool."
```

The example in [`examples/minimal/src/main.rs`](examples/minimal/src/main.rs)
does the following:

1. Serves an `add` tool through `saddler-mcp`.
2. Allows only `mcp__demo__add`.
3. Runs one turn and prints events as they arrive.
4. Records the turn into a `MemoryStore` and prints the stored transcript.

If the CLI is missing, the example prints the provider's install message. If
the CLI isn't logged in, it prints the login command.

## Writing a store engine

Implement `saddler_store::SessionStore`. The trait covers sessions, appending
messages and blocks, completion, transcript, truncate, fork and delete. Keep
to its rules:

- Each call is atomic.
- Message order is an explicit index.
- Forks share their prefix messages with the parent session.
- Only `truncate_after` and `patch_config` change existing data. A log-based
  engine writes them as tombstone and patch records (see `jsonl.rs`).

Then run the conformance suite from your tests on a fresh, empty store:

```toml
[dev-dependencies]
saddler-store = { version = "0.0", default-features = false, features = ["conformance"] }
```

```rust
#[tokio::test]
async fn conformance() {
    let store = MyStore::new();
    saddler_store::conformance::run(&store).await;
}
```

`run` panics on the first violation. `memory.rs` is the reference
implementation. `SqliteStore::open(conn, prefix)` accepts an existing
`Arc<Mutex<rusqlite::Connection>>`, so an app can keep the SDK's tables in its
own database. `JsonlStore::open(dir)` keeps one append-only log per session in
`dir` (one process per directory); its module docs cover the record format,
durability and recovery.

## Writing a tool host

```rust
use saddler_core::{ToolCallMeta, ToolHost, ToolOutcome, ToolSpec};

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

Start one server per app, then register the host for each turn:

```rust
let server = saddler_mcp::Server::new();
server.start().await?;

let allowed = Some(vec!["mcp__app__lookup".to_string()]);
let (host_mcp, _registration) = server.register("app", Arc::new(MyTools), allowed.clone(), None);
let req = TurnRequest {
    prompt: "...".into(),
    host_mcp: Some(host_mcp),
    allowed_tools: allowed,
    ..Default::default()
};
```

Keep `_registration` alive until the turn ends. The server filters by the
allowlist, so `tools` may ignore `allowed`. To route permission prompts to a
human, pass a `PermissionAsker` as the last argument of `register`. Claude
Code calls it through `--permission-prompt-tool`. For Codex and ACP, also set
`cx.permissions`.

## Feature flags

| Crate | Feature | Default | Enables |
|---|---|---|---|
| `saddler-providers` | `claude`, `codex`, `cursor`, `acp`, `compatible` | all | each harness |
| `saddler-providers` | `testing` | no | `claude::testing::NdjsonScript`, `CodexProvider::remember_models`, `CursorProvider::remember_models` |
| `saddler-store` | `sqlite` | yes | `sqlite::SqliteStore` (bundled SQLite) |
| `saddler-store` | `memory` | no | `memory::MemoryStore` |
| `saddler-store` | `jsonl` | no | `jsonl::JsonlStore` (one JSONL log per session) |
| `saddler-store` | `conformance` | no | `conformance::run` |
| `saddler-core` | `testing` | no | `testing` test doubles (scripted provider, event recorder) |

## Live smoke tests

The normal test run uses only recorded CLI fixtures. Live tests run real CLIs
and are skipped unless `SADDLER_LIVE=1` is set and the CLI is installed and
logged in:

```sh
SADDLER_LIVE=1 cargo test -p saddler-providers --test claude -- live
SADDLER_LIVE=1 cargo test -p saddler-providers --test codex -- live
SADDLER_LIVE=1 cargo test -p saddler-providers --test acp -- live
SADDLER_LIVE=1 CURSOR_API_KEY=... CURSOR_SDK_BRIDGE_BIN=... \
  cargo test -p saddler-providers --test cursor -- live
SADDLER_LIVE=1 SADDLER_COMPATIBLE_BASE_URL=... SADDLER_COMPATIBLE_MODEL=... \
  cargo test -p saddler-providers --test compatible -- live
```

For the compatible smoke, `SADDLER_COMPATIBLE_BASE_URL` has no `/v1`,
`SADDLER_COMPATIBLE_API_KEY` is optional, and `SADDLER_COMPATIBLE_API=chat`
selects Chat Completions instead of Responses.

Each agent harness also runs a `*live_host_tool` smoke (the Cursor one is
`live_turn_calls_host_tool`): a turn against a `saddler_mcp::Server` with an
allowed `add` tool and an unlisted `secret` tool, recorded into a
`MemoryStore`. It checks that the host saw only `add` with the requested
arguments, that the step is named `mcp__app__add` with those arguments, and
that the transcript pairs the tool_use with its result.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
