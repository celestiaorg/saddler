# Port provenance

Each crate records the source commit it was ported from. Diff against these
before moving an app onto saddler.

| Crate | Source | Commit |
|---|---|---|
| saddler-core | recur `crates/agent`, `crates/domain` (session, model, escalation) | b19c9003f75eb1cf9bec915d95c856c5f6e02501 |
| saddler-providers `acp` | recur `providers/acp`, `crates/domain/src/acp.rs`; selekt `src-tauri/src/ai/{acp,mod}.rs` (Grok agent, binary discovery dirs, risky-kind permission guard, `_meta` usage) | recur b19c9003f75eb1cf9bec915d95c856c5f6e02501, selekt ca94a48b309bbc8b7f601626dec8eab60f03096e |
| saddler-providers `compatible` | recur `providers/compatible`, `crates/domain/src/compatible.rs`, `crates/agent-tools` (`bare_name`, turn tool allowlist) | b19c9003f75eb1cf9bec915d95c856c5f6e02501 |
