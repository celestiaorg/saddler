# Port provenance

Each crate records the source commit it was ported from. Diff against these
before moving an app onto saddler.

| Crate | Source | Commit |
|---|---|---|
| saddler-core | recur `crates/agent`, `crates/domain` (session, model, escalation) | b19c9003f75eb1cf9bec915d95c856c5f6e02501 |
| saddler-mcp | recur `crates/mcp`, generic half of `crates/agent-tools` (`json`, permission_request tool), `crates/domain/src/mcp.rs` (`McpServer`, `valid_mcp_id`) | b19c9003f75eb1cf9bec915d95c856c5f6e02501 |
| saddler-store | recur `crates/store/migrations` (0002 + message columns), `crates/engine/src/turn/mirror.rs`; selekt `src-tauri/migrations` (V2, V7, V10), `src-tauri/src/recorder.rs` | recur b19c9003f75eb1cf9bec915d95c856c5f6e02501, selekt ca94a48b309bbc8b7f601626dec8eab60f03096e |
| saddler-providers `claude` | recur `providers/claude`; selekt (ca94a48b) `src/ai/{mod,claude}.rs` (binary discovery, login hint, `ENABLE_TOOL_SEARCH`) | b19c9003f75eb1cf9bec915d95c856c5f6e02501 |
| saddler-providers `codex` | recur `providers/codex`; selekt (ca94a48b) `src/ai/{mod,codex}.rs` (binary discovery, login hint) | b19c9003f75eb1cf9bec915d95c856c5f6e02501 |
| saddler-providers `cursor` | recur `providers/cursor`, `docs/cursor-provider.md`; `Provider::release_cwd` from recur's `release_worktree`. Since re-pinned to cursor-sdk 1.5.6 (recur pins 1.5.0) with structured output; recur-patched bridge trees are migrated (`tests/fixtures/cursor/recur-patched.json` is cut from recur's patch output). `cursor::login` from recur `crates/usage/src/{cursor/oauth.rs, cursor/session.rs, connect.rs}`, the session refresh in `cursor/mod.rs` and the revoke in `poller.rs` (`disconnect_cursor`); the token file format is unchanged. The bridge pool gates cold starts per cwd (recur holds the pool lock across a start, so one cwd's start stalls the others) | b19c9003f75eb1cf9bec915d95c856c5f6e02501 |
| saddler-providers `acp` | recur `providers/acp`, `crates/domain/src/acp.rs`; selekt `src-tauri/src/ai/{acp,mod}.rs` (Grok agent, binary discovery dirs, risky-kind permission guard, `_meta` usage) | recur b19c9003f75eb1cf9bec915d95c856c5f6e02501, selekt ca94a48b309bbc8b7f601626dec8eab60f03096e |
| saddler-providers `compatible` | recur `providers/compatible`, `crates/domain/src/compatible.rs`, `crates/agent-tools` (`bare_name`, turn tool allowlist) | b19c9003f75eb1cf9bec915d95c856c5f6e02501 |
| saddler-session | recur `crates/engine/src/chat/fork.rs` (`fork_history_preamble`, `fork_replay_messages` compact-block watermark, preamble-row skip, `apply_chat_fork` / `finish_chat_fork`) and its tests in `chat/tests/fork.rs`; `crates/engine/src/turn/transcript.rs` (`FORK_PREAMBLE_LEAD`); `crates/domain/src/transcript.rs` (`transcript_xml`, `TranscriptOptions`, tests); `crates/engine/src/chat_shared.rs` (`resume_fits_provider`) and the resume-vs-inject wiring in `chat/send.rs`. recur's `SessionContext` watermark has no saddler counterpart; only compact blocks set it | b19c9003f75eb1cf9bec915d95c856c5f6e02501 |
