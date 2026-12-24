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
//! The `chatgpt` module (feature `chatgpt`) signs `compatible` in to a
//! ChatGPT account.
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
//!
//! The `remote-auth` feature adds `remote_auth`: the providers' logins for
//! agents that run in a sandbox.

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

/// The app's identity, which Codex and ACP agents receive in their
/// `initialize` handshake (Codex also stamps it on threads), and which the
/// Claude, Codex and ChatGPT usage requests send. Defaults to saddler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientInfo {
    /// A short machine name (`saddler`).
    pub name: String,
    /// The human name.
    pub title: String,
    /// The app's version.
    pub version: String,
}

impl Default for ClientInfo {
    fn default() -> Self {
        Self {
            name: "saddler".into(),
            title: "saddler".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }
}

#[cfg(feature = "acp")]
pub mod acp;
#[cfg(feature = "chatgpt")]
pub mod chatgpt;
#[cfg(feature = "compatible")]
pub mod compatible;
pub mod display;
#[cfg(any(
    feature = "compatible",
    feature = "cursor",
    all(feature = "usage", any(feature = "claude", feature = "codex"))
))]
mod http;
#[cfg(any(
    feature = "chatgpt",
    feature = "cursor",
    all(feature = "codex", any(feature = "remote-auth", feature = "usage")),
    all(feature = "compatible", feature = "usage")
))]
mod jwt;
#[cfg(any(feature = "chatgpt", feature = "cursor"))]
mod oauth;
#[cfg(any(feature = "codex", all(feature = "compatible", feature = "usage")))]
mod plan;
// Each provider uses its own part of it.
#[cfg(feature = "remote-auth")]
#[cfg_attr(
    not(all(
        feature = "claude",
        feature = "codex",
        feature = "cursor",
        feature = "acp",
        feature = "compatible"
    )),
    allow(dead_code)
)]
pub mod remote_auth;
#[cfg(any(feature = "claude", feature = "codex"))]
mod session_files;
#[cfg(feature = "usage")]
pub mod usage;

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
