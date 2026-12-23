//! saddler-core: the types and traits every saddler crate shares. No I/O.
//!
//! - [`Provider`]: one agent backend (Claude Code, Codex, Cursor, ACP,
//!   OpenAI-compatible). [`ProviderCaps`] says what it supports, so apps
//!   never compare provider ids.
//! - [`TurnRequest`]: what the app asks for in one turn (prompt, model,
//!   allowlist, permission mode, resume handle, output schema).
//! - [`TurnContext`]: the channels a provider reports through: an
//!   [`EventSink`] for [`AgentEvent`]s, plus optional [`PermissionAsker`],
//!   [`HistorySource`], [`ToolHost`] and [`SteerInbox`].
//! - [`TurnResult`] / [`ProviderError`]: how the turn ended;
//!   [`ProviderError::transient`] says whether Retry is worth offering.
//! - [`Message`] / [`ContentBlock`]: the provider-neutral transcript that
//!   `saddler-store` persists.
//!
//! The app implements [`ToolHost`] for its own tools and any
//! `Fn(AgentEvent)` closure is an [`EventSink`]:
//!
//! ```
//! use std::sync::Arc;
//!
//! use saddler_core::{
//!     AgentEvent, Provider, ProviderError, ToolCallMeta, ToolHost, ToolOutcome, ToolSpec,
//!     TurnContext, TurnRequest, TurnResult,
//! };
//! use tokio_util::sync::CancellationToken;
//!
//! struct Clock;
//!
//! #[async_trait::async_trait]
//! impl ToolHost for Clock {
//!     fn tools(&self, _allowed: Option<&[String]>) -> Vec<ToolSpec> {
//!         vec![ToolSpec {
//!             name: "now".into(),
//!             description: "The current unix time in seconds.".into(),
//!             schema: serde_json::json!({"type": "object", "properties": {}}),
//!             ..Default::default()
//!         }]
//!     }
//!
//!     async fn call(&self, name: &str, _args: &str, _meta: ToolCallMeta) -> ToolOutcome {
//!         if name != "now" {
//!             return ToolOutcome { text: format!("unknown tool {name}"), is_error: true, ..Default::default() };
//!         }
//!         let secs = std::time::UNIX_EPOCH.elapsed().unwrap_or_default().as_secs();
//!         ToolOutcome { text: secs.to_string(), ..Default::default() }
//!     }
//! }
//!
//! /// Runs one turn on any provider, printing text as it streams.
//! async fn ask(provider: &dyn Provider, prompt: &str) -> Result<TurnResult, ProviderError> {
//!     let sink = |ev: AgentEvent| match ev {
//!         AgentEvent::TextDelta { text, .. } => print!("{text}"),
//!         AgentEvent::Step(s) => println!("\n→ {} {}", s.name, s.input),
//!         _ => {}
//!     };
//!     let cx = TurnContext::new(CancellationToken::new(), Arc::new(sink));
//!     let req = TurnRequest {
//!         prompt: prompt.into(),
//!         cwd: std::env::current_dir().unwrap_or_default(),
//!         include_partials: true,
//!         ..Default::default()
//!     };
//!     provider.run_turn(req, cx).await
//! }
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() {
//! let out = Clock.call("now", "{}", ToolCallMeta {
//!     call_id: String::new(),
//!     cancel: CancellationToken::new(),
//! }).await;
//! assert!(!out.is_error);
//! # }
//! ```
//!
//! MCP harnesses reach a [`ToolHost`] through `saddler_mcp::Server`; the
//! compatible provider calls it in process through [`TurnContext::tools`].

pub mod attach;
pub mod catalog;
pub mod error;
pub mod event;
pub mod id;
pub(crate) mod json;
pub mod message;
pub mod permission;
pub mod provider;
#[cfg(feature = "testing")]
pub mod testing;
pub mod turn;

pub use attach::UserImage;
pub use catalog::{FlagDimension, FlagOption, ModelChoice, ModelGroup, ModelRef, parse_model_ref};
pub use error::{ErrorKind, Failure, ProviderError};
pub use event::{
    AgentEvent, ContextUsageTracker, McpServerStatus, TokenUsage, ToolResultEvent, ToolStep,
    TurnResult,
};
pub use id::{MessageId, SessionId};
pub use message::{ContentBlock, Message, Role, StreamStatus, ToolCall};
pub use permission::{PermissionDecision, PermissionMode, PermissionRequest};
pub use provider::{
    Availability, Flags, HistoryMode, InstallPhase, InstallProgress, McpTransports, PendingLogin,
    PermissionRoute, Problem, Provider, ProviderCaps, ProviderStatus, ReadOnlySupport,
    SHORT_CALL_HOLD, SteerSupport, ToolDisplay, ToolTransport,
};
pub use turn::{
    EventSink, HistorySource, HostMcp, McpAttach, OutputSchema, PermissionAbandoned,
    PermissionAsker, Ready, Steer, SteerInbox, ToolCallMeta, ToolHost, ToolImage, ToolOutcome,
    ToolSpec, TurnContext, TurnRequest, standing_in_user_prompt,
};
