# saddler

Shared agent SDK for recur (`~/Development/recur/recur`) and selekt (`~/Development/codecrafting/postgres-gui/src-tauri`). Do not edit recur or selekt from here.

- No recur/selekt names in public API or docs (`Recur`, `Maestro`, `workspace`, `mcp__recur__`). The host MCP server name comes from `TurnRequest.host_mcp.name`.
- Shared workspace deps live in the root `Cargo.toml`; prefer them.
- Check before finishing: `cargo fmt --all && cargo clippy --workspace --all-targets --all-features -- -D warnings && cargo test --workspace --all-features`.
