//! saddler-core: the types and traits every saddler crate shares. No I/O.
//!
//! - [`Provider`]: one agent backend (Claude Code, Codex, ACP, compatible).
//! - [`AgentEvent`]: the normalized event stream of a running turn.
//! - [`TurnRequest`] / [`TurnContext`]: what the app asks for and the
//!   channels a provider reports through ([`EventSink`], [`ToolHost`],
//!   [`PermissionAsker`], [`HistorySource`], [`SteerInbox`]).
//! - [`Message`] / [`ContentBlock`]: the provider-neutral transcript.

pub mod attach;
pub mod catalog;
pub mod error;
pub mod event;
pub(crate) mod json;
pub mod message;
pub mod permission;
pub mod provider;
#[cfg(feature = "testing")]
pub mod testing;
pub mod turn;

pub use attach::UserImage;
pub use catalog::{FlagDimension, FlagOption, ModelChoice, ModelGroup, ModelRef, parse_model_ref};
pub use error::{ErrorKind, ProviderError};
pub use event::{
    AgentEvent, ContextUsageTracker, McpServerStatus, TokenUsage, ToolResultEvent, ToolStep,
    TurnResult,
};
pub use message::{ContentBlock, Message, Role, StreamStatus};
pub use permission::{PermissionDecision, PermissionMode, PermissionRequest};
pub use provider::{
    Availability, Flags, HistoryMode, McpTransports, PermissionRoute, Provider, ProviderCaps,
    ProviderStatus, SteerSupport, ToolDisplay, ToolTransport,
};
pub use turn::{
    EventSink, HistorySource, HostMcp, McpAttach, OutputSchema, PermissionAbandoned,
    PermissionAsker, Ready, Steer, SteerInbox, ToolCallMeta, ToolHost, ToolOutcome, ToolSpec,
    TurnContext, TurnRequest, standing_in_user_prompt,
};
