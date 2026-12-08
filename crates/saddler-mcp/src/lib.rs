//! saddler-mcp: an in-process MCP server that serves an app's
//! [`saddler_core::ToolHost`] to agent harnesses over HTTP on 127.0.0.1.
//!
//! The SDK ships no tools. Each turn registers its tool host, allowlist and
//! optional [`saddler_core::PermissionAsker`] with [`Server::register`] and
//! gets a [`saddler_core::HostMcp`] (name + tokenized URL) to put in the
//! harness's MCP config; dropping the [`Registration`] revokes the URL.
//!
//! Register the turn's [`saddler_core::TurnRequest::allowed_tools`] here and
//! set the same list on the request: providers scope each harness to it
//! (Claude `--allowedTools`, Codex `enabled_tools`, ACP permission replies,
//! the compatible tool loop), and this server refuses anything outside it.

mod config;
mod json;
mod protocol;
mod server;

pub use config::{MCP_TRANSPORT_HTTP, MCP_TRANSPORT_STDIO, McpServer, valid_mcp_id};
pub use server::{Registration, Server, ServerError};
