# saddler

Shared agent SDK ported from recur (`~/Development/recur/recur`) and selekt (`~/Development/codecrafting/postgres-gui/src-tauri`). The plan is `AGENT_SDK_PLAN.md`.

- Port by copying recur code, then stripping app types per the plan's "Porting recur types" table. Do not edit recur or selekt.
- No recur/selekt names in public API or docs (`Recur`, `Maestro`, `workspace`, `mcp__recur__`). The host MCP server name comes from `TurnRequest.host_mcp.name`.
- Record the source commit of each ported crate in `PORTED_FROM.md`.
- Shared workspace deps live in the root `Cargo.toml`; prefer them.
- Check before finishing: `cargo fmt --all && cargo clippy --workspace --all-targets --all-features -- -D warnings && cargo test --workspace --all-features`.
