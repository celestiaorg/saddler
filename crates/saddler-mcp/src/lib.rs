//! saddler-mcp: an in-process MCP server that serves an app's
//! [`saddler_core::ToolHost`] to agent harnesses over HTTP on 127.0.0.1.
//!
//! The SDK ships no tools. Start one [`Server`] per app. Each turn registers
//! its tool host, allowlist and optional [`saddler_core::PermissionAsker`]
//! with [`Server::register`] and gets a [`saddler_core::HostMcp`] (name +
//! tokenized URL) to put on [`saddler_core::TurnRequest::host_mcp`];
//! dropping the [`Registration`] revokes the URL.
//!
//! Register the turn's [`saddler_core::TurnRequest::allowed_tools`] here and
//! set the same list on the request: providers scope each harness to it
//! (Claude `--allowedTools`, Codex `enabled_tools`, ACP permission replies),
//! and this server lists and runs only the `mcp__<name>__<tool>` entries it
//! grants, answering anything else with "tool not allowed on this turn".
//!
//! A [`saddler_core::ToolOutcome`]'s images follow its text as MCP image
//! content. A `tools/call` still running after 15 s, from a client that
//! accepts `text/event-stream`, is answered as an event stream: a keepalive
//! every 15 s (`notifications/progress` when the request carries a
//! `_meta.progressToken`, an SSE comment otherwise), then the result.
//! Dropping the stream cancels the call. Everything else is plain JSON.
//!
//! With an asker, the server also serves Claude Code's permission prompt
//! tool ([`saddler_core::permission::prompt_tool`]), so under
//! [`saddler_core::PermissionMode::Ask`] Claude's questions reach the asker.
//!
//! ```
//! use std::sync::Arc;
//!
//! use saddler_core::{ToolCallMeta, ToolHost, ToolOutcome, ToolSpec, TurnRequest};
//!
//! struct Echo;
//!
//! #[async_trait::async_trait]
//! impl ToolHost for Echo {
//!     fn tools(&self, _allowed: Option<&[String]>) -> Vec<ToolSpec> {
//!         vec![ToolSpec {
//!             name: "echo".into(),
//!             description: "Returns its input.".into(),
//!             schema: serde_json::json!({"type": "object", "properties": {"text": {"type": "string"}}}),
//!             ..Default::default()
//!         }]
//!     }
//!
//!     async fn call(&self, _name: &str, args: &str, _meta: ToolCallMeta) -> ToolOutcome {
//!         ToolOutcome { text: args.into(), ..Default::default() }
//!     }
//! }
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), saddler_mcp::ServerError> {
//! let server = saddler_mcp::Server::new();
//! server.start().await?;
//!
//! // Per turn: the allowlist names the tool as the model sees it.
//! let allowed = Some(vec!["mcp__app__echo".to_string()]);
//! let (host_mcp, registration) = server.register("app", Arc::new(Echo), allowed.clone(), None);
//! assert!(host_mcp.url.starts_with("http://127.0.0.1:"));
//! let req = TurnRequest {
//!     prompt: "Echo hello.".into(),
//!     host_mcp: Some(host_mcp),
//!     allowed_tools: allowed,
//!     ..Default::default()
//! };
//! // provider.run_turn(req, cx).await ... then:
//! drop(registration);
//! server.close().await?;
//! # let _ = req;
//! # Ok(())
//! # }
//! ```

mod config;
mod json;
mod protocol;
mod server;

pub use config::{MCP_TRANSPORT_HTTP, MCP_TRANSPORT_STDIO, McpServer, valid_mcp_id};
pub use server::{Registration, Server, ServerError};
