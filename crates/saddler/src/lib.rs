//! The saddler agent SDK in one crate. The core types (`Provider`,
//! `TurnRequest`, `AgentEvent`, `ToolHost`, ...) sit at the root; the other
//! SDK crates are modules. Features pick the harnesses (`claude`, `codex`,
//! `cursor`, `acp`, `compatible`) and store engines (`sqlite`, `jsonl`,
//! `memory`); the defaults are every harness and SQLite. `chatgpt` adds
//! ChatGPT sign-in for the `compatible` harness, `usage` subscription quota
//! readings, `remote-auth` the providers' logins for sandboxed agents and
//! `coding-tools` file, search and shell tools for the `compatible` harness.
//!
//! ```no_run
//! use saddler::providers::claude::{ClaudeConfig, ClaudeProvider};
//! use saddler::{Provider, TurnRequest};
//!
//! let provider = ClaudeProvider::new(ClaudeConfig::default());
//! let req = TurnRequest {
//!     prompt: "Summarize this repo".into(),
//!     ..Default::default()
//! };
//! # let _ = (provider.id(), req);
//! ```

/// Read, Edit, Write, Glob, Grep and Bash as a [`ToolHost`]
/// ([`saddler_coding_tools`]).
#[cfg(feature = "coding-tools")]
pub use saddler_coding_tools as coding_tools;
pub use saddler_core::*;
/// MCP server for the app's tools ([`saddler_mcp`]).
pub use saddler_mcp as mcp;
/// The harnesses ([`saddler_providers`]).
pub use saddler_providers as providers;
/// Sessions: resume, provider switching, fork, rewind ([`saddler_session`]).
pub use saddler_session as session;
/// Transcript storage and the recorder ([`saddler_store`]).
pub use saddler_store as store;

#[cfg(doctest)]
#[doc = include_str!("../../../README.md")]
struct ReadmeDoctests;
