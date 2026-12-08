# Port provenance

Each crate records the source commit it was ported from. Diff against these
before moving an app onto saddler.

| Crate | Source | Commit |
|---|---|---|
| saddler-core | recur `crates/agent`, `crates/domain` (session, model, escalation) | b19c9003f75eb1cf9bec915d95c856c5f6e02501 |
| saddler-providers `claude` | recur `providers/claude`; selekt (ca94a48b) `src/ai/{mod,claude}.rs` (binary discovery, login hint, `ENABLE_TOOL_SEARCH`) | b19c9003f75eb1cf9bec915d95c856c5f6e02501 |
| saddler-providers `codex` | recur `providers/codex`; selekt (ca94a48b) `src/ai/{mod,codex}.rs` (binary discovery, login hint) | b19c9003f75eb1cf9bec915d95c856c5f6e02501 |
