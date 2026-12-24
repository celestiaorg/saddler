//! Cursor provider, driven through the `cursor-sdk` bridge: a local
//! Connect/JSON server shipped in Cursor's Python SDK wheel (a bundled Node
//! runtime running the TypeScript SDK). One bridge process per working
//! directory, pooled; agents on that directory are multiplexed by agent id.
//!
//! The bridge comes from [`CursorProvider::install`] (the pinned PyPI wheel,
//! unpacked into [`CursorConfig::install_dir`]), from
//! [`CursorConfig::bridge_path`], or from `$CURSOR_SDK_BRIDGE_BIN`. Only the
//! installed copy is patched, so only it honors
//! [`CursorConfig::attribute_commits`], [`CursorConfig::attribute_prs`] and
//! [`CursorConfig::disable_skills`]; the others run as is.
//!
//! Credentials: [`CursorConfig::api_key`], or a browser sign-in
//! ([`CursorProvider::start_login`]) whose session and minted API key live
//! in [`CursorConfig::auth_file`].
//!
//! Cursor has no system prompt API (the system prompt rides in the first
//! user message of an agent) and no per-run tool allowlist: an allowlist
//! without Edit/Write/NotebookEdit removes the built-ins that write files (a
//! listed `Bash` keeps the shell), and the host MCP server enforces its own `mcp__<name>__*` entries.

mod attribution;
mod bridge;
mod catalog;
mod client;
mod connect;
mod context;
mod events;
mod install;
mod locate;
mod login;
mod pool;
mod projectdirs;
mod provider;
#[cfg(feature = "remote-auth")]
mod remote_auth;
mod runner;
mod status;
mod steer;
mod tools;
mod turn;
#[cfg(feature = "usage")]
mod usage;
mod wire;

#[cfg(test)]
mod golden_tests;
#[cfg(test)]
mod smoke_tests;
#[cfg(test)]
mod testserver;

pub use client::DISALLOWED_BUILTINS;
pub use install::{PINNED_SDK_VERSION, install_error_payload};
pub use login::{AuthEndpoints, CursorKeyEvent, CursorLogin, CursorSession};
pub use provider::{CursorConfig, CursorProvider, LOGIN_HINT};
#[cfg(feature = "testing")]
#[doc(hidden)]
pub use runner::{mcp_servers_for, read_only_allowlist};
pub use saddler_core::{InstallPhase, InstallProgress};
pub use status::CursorStatus;
#[cfg(feature = "testing")]
#[doc(hidden)]
pub use turn::replay_frames;

pub(crate) use tools::cursor_tool_result_text;

/// Installs and patches the pinned bridge into `<install_dir>/cursor-bridge`
/// without a provider.
///
/// # Errors
///
/// [`saddler_core::ErrorKind::Canceled`] when `cancel` fires, else
/// [`saddler_core::ErrorKind::Failed`] with the step that failed.
pub async fn install(
    install_dir: &std::path::Path,
    cancel: &tokio_util::sync::CancellationToken,
    progress: &(dyn Fn(InstallProgress) + Send + Sync),
) -> Result<std::path::PathBuf, saddler_core::ProviderError> {
    use saddler_core::{ErrorKind, ProviderError};
    install::install(install_dir, cancel, progress)
        .await
        .map_err(|e| {
            let kind = if cancel.is_cancelled() {
                ErrorKind::Canceled
            } else {
                ErrorKind::Failed
            };
            ProviderError::new(kind, e)
        })
}
