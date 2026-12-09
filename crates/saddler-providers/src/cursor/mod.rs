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
//! without Edit/Write/NotebookEdit runs the agent in Cursor's plan mode, and
//! the host MCP server enforces its own `mcp__<name>__*` entries.

mod attribution;
mod bridge;
mod catalog;
mod client;
mod connect;
mod context;
mod events;
mod install;
mod locate;
pub mod login;
mod pool;
mod projectdirs;
mod provider;
mod runner;
mod status;
mod steer;
mod tools;
mod turn;
mod wire;

#[cfg(test)]
mod golden_tests;
#[cfg(test)]
mod smoke_tests;
#[cfg(test)]
mod testserver;

pub use attribution::{
    ATTRIBUTION_CONFIG_FILE, PatchError, attribution_config_path, ensure_attribution_patch,
    write_attribution_config,
};
pub use bridge::{Bridge, BridgeConfig, Discovery, ENV_ATTRIBUTION_PATH};
pub use catalog::{cursor_catalog_models, cursor_model_choice};
pub use client::{
    AgentOptions, DISALLOWED_BUILTINS, HttpMcpServer, Image, LocalOptions, McpServer, Model,
    ModelParameterChoice, ModelParameterDefinition, ModelParameterValue, ModelSelection,
    ModelVariant, ProtoTime, RunSnapshot, SETTING_SOURCE_ALL, SETTING_SOURCE_MDM,
    SETTING_SOURCE_PLUGINS, SETTING_SOURCE_PROJECT, SETTING_SOURCE_TEAM, SETTING_SOURCE_USER,
    SETTING_SOURCES_MINIMAL, STEER_COMPLETE_DELIVERED, SandboxOptions, StdioMcpServer, User,
    VersionInfo, run_created_on_this_bridge,
};
pub use connect::{Client, ConnectError, Error, encode_connect_frame};
pub use context::{
    ContextLimits, VENDOR_ORDER, base_context_window, limits_for, parse_context_flag,
    resolve_context_window, vendor,
};
pub use events::*;
pub use install::{
    InstallPhase, InstallProgress, PINNED_SDK_VERSION, check_pin_drift, install_error_payload,
    latest_sdk_version,
};
pub use locate::{
    BRIDGE_DIR_NAME, ENV_BRIDGE_BIN, bridge_root, launcher_rel_path, locate, owned_bridge_root,
    resolve_launcher, sdk_version,
};
pub use login::{AuthEndpoints, CursorLogin, CursorSession};
pub use projectdirs::{
    cursor_project_slug, ensure_cursor_project_dirs, remove_cursor_project_dirs,
};
pub use provider::{CursorConfig, CursorProvider, LOGIN_HINT};
pub use runner::{mcp_servers_for, read_only_allowlist, wrap_attached_images_for_cursor};
pub use status::CursorStatus;
pub use tools::{canonical_tool, cursor_tool_input, cursor_tool_result_text, display_tool};
#[cfg(feature = "testing")]
#[doc(hidden)]
pub use turn::replay_frames;

/// The pinned wheel's PyPI metadata URL.
pub fn pypi_pinned_project() -> String {
    install::pypi_pinned_project()
}

/// Installs and patches the pinned bridge into `<install_dir>/cursor-bridge`
/// without a provider.
pub async fn install(
    install_dir: &std::path::Path,
    cancel: &tokio_util::sync::CancellationToken,
    progress: &(dyn Fn(InstallProgress) + Send + Sync),
) -> Result<std::path::PathBuf, String> {
    install::install(install_dir, cancel, progress).await
}
