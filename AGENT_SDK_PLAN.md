# saddler: shared agent SDK plan

Name: `saddler` (a saddler makes harness and tack). Repo: `~/Development/celestiaorg/saddler`. Crates: `saddler-core`, `saddler-providers`, `saddler-mcp`, `saddler-store`, `saddler-session`.

## Scope

Build the SDK as a standalone library. **recur and selekt are not touched in this plan.** Their code is the source we port from (copy, then strip app types), not something we edit. Replacing each app's implementation with the SDK is follow-up work, planned once the SDK exists.

## Goal

recur and selekt each run local coding harnesses (Claude Code, Codex, ACP agents, OpenAI-compatible endpoints) behind app-specific MCP tools, restrict the agent to those tools, stream events to the UI, and persist sessions. The SDK provides those parts once so that:

- harness protocol fixes (stream-json, `codex exec --json`, ACP changes) land in one place
- a new agent app gets providers, MCP hosting, tool restriction, streaming and session storage on day one
- apps keep their own UI, prompts, tools and domain storage

Non-goals: UI, prompt content, app tools, a hosted service, publishing to crates.io (until both apps run on it).

## Sources to port from

Working copies:

- **recur:** `~/Development/recur/recur`. Cargo workspace at the root; recur paths in this plan are relative to it.
- **selekt:** `~/Development/codecrafting/postgres-gui`. Rust code is under `src-tauri/`; selekt paths in this plan are relative to `src-tauri/`.

| Concern | Port from (recur) | Also check (selekt) |
|---|---|---|
| Provider contract | `crates/agent`: `Provider`, `AgentEvent`, `EventSink`, `ToolHost`, `PermissionAsker`, `HistorySource` | `src/ai/mod.rs`: `Turn`/`Reply`, `Session::{Ephemeral,Start,Resume}` |
| Harnesses | `providers/{claude,codex,acp,compatible}` | `src/ai/{claude,codex,acp,openai}.rs`: binary discovery, login hints, leaked tool-call XML stripping |
| MCP server + tool allowlist | `crates/mcp`, generic half of `crates/agent-tools` | `src/mcp_server.rs`, ACP permission allowlist in `src/ai/acp.rs` |
| Recording | engine's event mirroring | `src/recorder.rs` (`TurnRecorder` block ordering) |
| Session schema | `crates/store/migrations/0002_sessions.sql` (+ later message columns) | `V2__llm_messages.sql`, `V10__…` (forks, `provider_session_ref`) |

recur is the main source because its layer is more complete. The chatgpt provider is left out of v1; cursor was added after phase 5.

## Crates

One cargo workspace:

```
saddler-core       types + traits, no I/O
saddler-providers  claude, codex, cursor, acp, openai-compatible (one feature each)
saddler-mcp        in-process HTTP MCP server, tool registry, allowlist/permission routing
saddler-store      SessionStore trait, recorder, conformance tests
  features: sqlite (default), memory, jsonl
saddler-session    Sessions: resume, provider switch, fork, rewind over core + store
examples/minimal   one provider, one tool, memory store
```

### saddler-core
- `Provider` trait without `&Settings`: each provider takes its own config struct.
- `AgentEvent`, `TokenUsage`, `ToolStep`, `ToolResultEvent`, `TurnResult`, compaction events.
- `Message`, `ContentBlock` (open type set; unknown types round-trip).
- `TurnRequest` with app-neutral fields only: prompt, system, model, flags, session route, allowed tools, plus opaque `scope: String` and `meta: serde_json::Value` for app data.
- `TurnContext`, `EventSink`, `ToolHost`, `PermissionAsker`, `HistorySource`, `SteerInbox`.
- `PermissionRequest` / `PermissionDecision`, permission mode enum.
- `ProviderError` / `ErrorKind`, model catalog types (`ModelChoice`, `ModelRef`).

### saddler-providers
- claude, codex, cursor, acp, compatible.
- ACP agent table (`AcpAgent`, built-in agents, blocked tools) as data apps can extend.
- Binary discovery + login hints.
- Recorded CLI output fixtures per harness; parser tests run against them.

### saddler-mcp
- MCP server over HTTP on localhost, per-turn session, auth token.
- Tool registry fed by the app's `ToolHost`; the SDK ships no tools.
- One "only these tools" path that produces each harness's config: Claude MCP config + allowed tools, Codex config, ACP permission replies.

### saddler-store

#### Trait (transcript only)

```rust
#[async_trait]
pub trait SessionStore: Send + Sync {
    async fn create_session(&self, s: NewSession) -> Result<Session>;
    async fn get_session(&self, id: &str) -> Result<Option<Session>>;
    async fn list_sessions(&self, scope: &str) -> Result<Vec<Session>>;
    async fn set_provider_ref(&self, id: &str, r: Option<&str>) -> Result<()>;
    async fn set_status(&self, id: &str, status: SessionStatus) -> Result<()>;
    async fn patch_config(&self, id: &str, patch: &Value) -> Result<()>;

    async fn append_message(&self, session: &str, m: NewMessage) -> Result<Message>;
    async fn append_block(&self, message: &str, b: ContentBlock) -> Result<()>;
    async fn complete_message(&self, message: &str, c: Completion) -> Result<()>; // status, usage, turn total, duration

    async fn transcript(&self, session: &str) -> Result<Vec<Message>>;
    async fn truncate_after(&self, session: &str, message: &str) -> Result<()>;
    async fn fork(&self, session: &str, at_message: &str, into: NewSession) -> Result<Session>;
    async fn delete_session(&self, id: &str) -> Result<()>;
}
```

Rules:
- Append-only writes that follow the event stream: open message → append blocks → complete. Only `truncate_after` and `patch_config` change existing data; log backends write tombstone/patch records.
- Fork is an operation, not a schema. SQL backends use a `session_message` join (no copied messages); JSONL writes a fork header and copies the prefix messages (same ids).
- Each call is atomic. No transactions in the trait.
- IDs are strings (UUIDv7). Order is an explicit `idx`, never autoincrement or timestamps.
- `scope` is the app's grouping key. App-specific session fields go in `config` JSON.
- Anything beyond the transcript (sidebars, analytics, search) is app code against a concrete backend's schema. If a method can't be written cleanly for JSONL, it doesn't belong in the trait.

#### Recorder
- An `EventSink` adapter: `AgentEvent`s in, `SessionStore` calls out. Tool results close the current step; the next assistant block opens a new message.
- Optional. Apps can consume `AgentEvent`s and persist them however they like.

#### Engines
| Engine | Ship | Notes |
|---|---|---|
| sqlite | yes | Accepts an existing `rusqlite::Connection` so apps can share their DB and add FKs into SDK tables. Own migration table, optional table prefix. Sync rusqlite behind `spawn_blocking`. Schema based on recur's `0002_sessions.sql`. |
| memory | yes | test double + reference impl |
| jsonl | yes | One append-only log per session (`<dir>/<id>.jsonl`). Truncate and config are tombstone/patch records; forks write a header plus snapshots of the prefix messages. Replays logs once on open to index sessions; transcripts replay from disk. One process per directory. |
| postgres | no | add when a real consumer needs it |

#### Conformance suite
`saddler_store::conformance::run(store)`: append, transcript order, complete + usage, truncate, fork (shared prefix, independent tails), provider ref round-trip, delete, unknown block types round-trip. Every built-in engine runs it; third-party engines call it from their own tests.

## Porting recur types

recur's agent/provider/mcp crates import `recur_domain`. When copying them into the SDK, each import goes here:

| recur_domain item | In the SDK |
|---|---|
| `Settings` | per-provider config structs |
| `Message`, `ContentBlock` | core |
| `PermissionRequest`, `PermissionDecision`, `PERMISSION_MODE_*` | core (types/enum) |
| `ModelRef`, `parse_model_ref`, `provider_label`, `PROVIDER_*` | core catalog |
| `COMPACT_STARTED` / `COMPACT_DONE` | core event variants |
| `AcpAgent`, `ACP_AGENTS`, `AcpToolBlock`, `acp_agent` | providers::acp |
| `CompatibleProvider`, `CompatibleModel`, `CompatibleFlagDim`, `compatible_flag_preset`, `normalize_compatible_provider` | providers::compatible |
| `McpServer`, `MCP_TRANSPORT_HTTP`, `valid_mcp_id` | mcp config types |
| `AgentRole`, `ChatItem`, `WorkspaceContext`, `WorkspaceBrief`, `BriefingSnapshot`, `PresentWorkspaceResult`, `finding_loc`, `MCP_ID_LINEAR`, `mcp_global_disabled` | dropped; app concerns (reach the SDK via `meta` / `ToolHost` if needed) |

`TurnRequest` drops `workspace_id`, `agent_id`, `chat_code`, `chat_child` and `role`.

## Phases

### Phase 0: decisions
- [x] Name: `saddler` (`saddler` and `saddler-core` were free on crates.io as of 2026-12-07; optionally publish 0.0.0 placeholders to hold them).
- [x] Ownership: recur and selekt are Celestia projects, so their code can be ported into saddler as-is.
- [x] Location: local working copy at `~/Development/celestiaorg/saddler`; remote under the `celestiaorg` GitHub org (repo TBD).
- [x] License: dual `MIT OR Apache-2.0`.
- [x] Rust floor: edition 2024 and recur's toolchain (1.100), since the code comes from recur. selekt (2021 / 1.94) bumps when it adopts the SDK.

### Phase 1: core
- [x] Workspace skeleton, CI (build, clippy, test).
- [x] Port `saddler-core` types and traits from `recur-agent`, applying the table above.
- [x] Scripted test provider (from `recur_agent::testing`) behind a `testing` feature.

### Phase 2: store
- [x] `SessionStore` trait, memory engine, conformance suite.
- [x] SQLite engine + migrations; passes conformance.
- [x] JSONL engine; passes conformance.
- [x] Recorder; tests driving it with scripted `AgentEvent` sequences.

### Phase 3: providers
- [x] claude, codex, acp, compatible ported with per-provider config.
- [x] Fixture tests per harness from recorded CLI output.
- [x] Opt-in live smoke tests (skipped when the binary isn't installed).

### Phase 4: mcp
- [x] MCP server + tool registry over `ToolHost`.
- [x] Per-harness tool restriction; tests that a disallowed tool is refused for each harness.

### Phase 4b: cursor
- [x] Port recur's Cursor provider (cursor-sdk bridge, one pooled bridge per cwd) behind a `cursor` feature with `CursorConfig`.
- [x] `Provider::release_cwd` (default no-op) to drop per-cwd processes and state; `shutdown` stops all bridges.
- [x] The SDK patch (attribution, skills, summary deltas) is always applied to the PyPI-wheel install, with runtime switches `attribute_commits` / `attribute_prs` (default off) and `disable_skills`; `bridge_path` / `CURSOR_SDK_BRIDGE_BIN` bridges run as is.
- [x] Unit, golden, runner, turn, pool, install, bridge and Connect tests against a fake bridge; opt-in live smoke; restriction case.

### Phase 4c: sessions
- [x] `saddler-session` (core + store only): `Sessions::{run_turn, fork, rewind}` decide resume vs transcript inject vs App history per turn; state in session `config` under `saddler` (owning provider id, pending native fork). No `SessionStore` trait change.
- [x] Ported recur's fork preamble, compaction watermark, retry guard and `transcript_xml` with their tests; hermetic tests for resume, switch, App history, fork, rewind, compaction, retry, native fork and images.
- [x] `examples/chat`: `/switch`, `/fork`, `/rewind`.

### Phase 5: example + docs
- [x] `examples/minimal`: one turn with a real harness, one custom tool, memory store, events printed.
- [x] README: architecture, writing a store engine, writing a tool host.
- [ ] Tag 0.1.

## Later (separate plans)

- Move recur onto the SDK.
- Move selekt onto the SDK, including migrating its `chat_session` / `llm_message` / `llm_message_content` data.
- postgres engine if needed.

## Risks

- **API shaped by recur alone.** Check each core type against selekt's usage while porting; adoption will still surface gaps, so stay 0.x until both apps run on it.
- **Drift from recur.** recur keeps evolving its providers while the SDK is built. Record the recur commit each crate was ported from, and diff against it before the recur migration.
- **Store trait growth.** Keep it to the transcript; the JSONL test rule above decides.
