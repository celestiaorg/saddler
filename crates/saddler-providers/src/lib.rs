//! Agent harnesses behind [`saddler_core::Provider`], one feature each.
//!
//! | Module | Provider | Config | Harness |
//! |---|---|---|---|
//! | [`claude`] | [`ClaudeProvider`](claude::ClaudeProvider) | [`ClaudeConfig`](claude::ClaudeConfig) | `claude -p` stream-json, spawned per turn |
//! | [`codex`] | [`CodexProvider`](codex::CodexProvider) | [`CodexConfig`](codex::CodexConfig) | `codex app-server` JSON-RPC, spawned per turn |
//! | [`cursor`] | [`CursorProvider`](cursor::CursorProvider) | [`CursorConfig`](cursor::CursorConfig) | the `cursor-sdk` bridge, pooled per working directory |
//! | [`acp`] | [`AcpProvider`](acp::AcpProvider) | [`AcpConfig`](acp::AcpConfig) | any Agent Client Protocol agent (OpenCode, Antigravity, Grok), spawned per turn |
//! | [`compatible`] | [`CompatibleHarness`](compatible::CompatibleHarness) | [`CompatibleConfig`](compatible::CompatibleConfig) | an in-process agent loop over an OpenAI-compatible API |
//!
//! Build a provider once from its config, keep it for the app's lifetime,
//! and branch on [`saddler_core::Provider::caps`] rather than its id. The
//! README's provider sections cover install, login and quirks per harness.
//!
//! ```no_run
//! use std::sync::Arc;
//!
//! use saddler_core::{AgentEvent, Availability, Provider, TurnContext, TurnRequest};
//! use saddler_providers::claude::{ClaudeConfig, ClaudeProvider};
//! use tokio_util::sync::CancellationToken;
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let provider = ClaudeProvider::new(ClaudeConfig::default());
//! if let Availability::Unavailable(why) = provider.availability() {
//!     return Err(why.into()); // not installed: show the reason
//! }
//!
//! let sink = |ev: AgentEvent| {
//!     if let AgentEvent::Text { text, .. } = ev {
//!         println!("{text}");
//!     }
//! };
//! let cx = TurnContext::new(CancellationToken::new(), Arc::new(sink));
//! let req = TurnRequest {
//!     prompt: "Summarize README.md in one sentence.".into(),
//!     cwd: std::env::current_dir()?,
//!     allowed_tools: Some(vec!["Read".into()]),
//!     ..Default::default()
//! };
//! match provider.run_turn(req, cx).await {
//!     Ok(r) => println!("done: {} (resume with {})", r.subtype, r.session_id),
//!     Err(e) => {
//!         let hint = provider.status().await.login_hint;
//!         eprintln!("failed: {e}; retry? {}; login: {hint}", e.transient());
//!     }
//! }
//! # Ok(())
//! # }
//! ```
//!
//! The other providers swap in the same way:
//! `CodexProvider::new(CodexConfig::default())`,
//! `AcpProvider::new(AcpConfig { agent: acp::builtin_agent("opencode").unwrap(), ..Default::default() })`,
//! `CursorProvider::new(CursorConfig { api_key, install_dir, .. })` and
//! `CompatibleHarness::new(CompatibleConfig { provider, .. })`.

#![warn(missing_docs)]

/// Declares modules integration tests reach into: `pub` and hidden under the
/// `testing` feature, private otherwise.
#[allow(unused_macros)]
macro_rules! internal_mods {
    ($($m:ident),* $(,)?) => {$(
        #[cfg(feature = "testing")]
        #[doc(hidden)]
        pub mod $m;
        #[cfg(not(feature = "testing"))]
        mod $m;
    )*};
}

#[cfg(doctest)]
#[doc = include_str!("../../../README.md")]
struct ReadmeDoctests;

#[cfg(feature = "acp")]
pub mod acp;
#[cfg(feature = "compatible")]
pub mod compatible;
pub mod display;
#[cfg(any(feature = "compatible", feature = "cursor"))]
mod http;

#[cfg(feature = "claude")]
pub mod claude;
#[cfg(feature = "codex")]
pub mod codex;
#[cfg(feature = "cursor")]
pub mod cursor;
#[cfg(any(
    feature = "claude",
    feature = "codex",
    feature = "cursor",
    feature = "acp"
))]
pub mod discover;
