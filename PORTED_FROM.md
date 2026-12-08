# Port provenance

Each crate records the source commit it was ported from. Diff against these
before moving an app onto saddler.

| Crate | Source | Commit |
|---|---|---|
| saddler-core | recur `crates/agent`, `crates/domain` (session, model, escalation) | b19c9003f75eb1cf9bec915d95c856c5f6e02501 |
| saddler-mcp | recur `crates/mcp`, generic half of `crates/agent-tools` (`json`, permission_request tool), `crates/domain/src/mcp.rs` (`McpServer`, `valid_mcp_id`) | b19c9003f75eb1cf9bec915d95c856c5f6e02501 |
| saddler-store | recur `crates/store/migrations` (0002 + message columns), `crates/engine/src/turn/mirror.rs`; selekt `src-tauri/migrations` (V2, V7, V10), `src-tauri/src/recorder.rs` | recur b19c9003f75eb1cf9bec915d95c856c5f6e02501, selekt ca94a48b309bbc8b7f601626dec8eab60f03096e |
