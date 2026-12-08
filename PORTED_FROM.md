# Port provenance

Each crate records the source commit it was ported from. Diff against these
before moving an app onto saddler.

| Crate | Source | Commit |
|---|---|---|
| saddler-core | recur `crates/agent`, `crates/domain` (session, model, escalation) | b19c9003f75eb1cf9bec915d95c856c5f6e02501 |
| saddler-mcp | recur `crates/mcp`, generic half of `crates/agent-tools` (`json`, permission_request tool), `crates/domain/src/mcp.rs` (`McpServer`, `valid_mcp_id`) | b19c9003f75eb1cf9bec915d95c856c5f6e02501 |
