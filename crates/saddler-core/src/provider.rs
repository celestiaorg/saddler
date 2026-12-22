//! The `Provider` trait: everything an app asks of an agent backend. Every
//! behavior that depends on the provider is a capability or a method here, so
//! apps never compare provider ids. Each provider takes its own config
//! struct at construction; nothing here reads app settings.

use std::path::Path;
use std::time::Duration;

use crate::catalog::ModelChoice;
use crate::error::{ErrorKind, ProviderError};
use crate::event::TurnResult;
use crate::turn::{TurnContext, TurnRequest};

/// Provider-owned model dimensions (effort, context, fast, …). Empty keys
/// are ignored.
pub type Flags = std::collections::BTreeMap<String, String>;

/// One agent backend. Build one from its config
/// (`saddler_providers::claude::ClaudeProvider::new(...)`), keep it for the
/// app's lifetime, and call [`Provider::run_turn`] per turn.
#[async_trait::async_trait]
pub trait Provider: Send + Sync + 'static {
    /// The persisted slug (`claude-code`, `codex`, an ACP agent id, a
    /// compatible provider's id).
    fn id(&self) -> &str;
    /// The human label (`Claude Code`, `Codex`, …).
    fn label(&self) -> &str;
    /// What this provider supports; branch on these instead of the id.
    fn caps(&self) -> &ProviderCaps;

    /// Whether this provider can run turns under its config. Never falls
    /// back to another provider: `Unavailable` is the visible turn error.
    fn availability(&self) -> Availability;

    /// Install / login state for a status card.
    async fn status(&self) -> ProviderStatus;

    /// The live model list; providers without a catalog API return a static
    /// one.
    async fn models(&self) -> Result<Vec<ModelChoice>, ProviderError>;
    /// The last good list (offline fallback).
    fn cached_models(&self) -> Vec<ModelChoice> {
        Vec::new()
    }
    /// The wire model id from a bare id and flags (Claude `[1m]` suffix).
    fn resolve_model(&self, model: &str, _flags: &Flags) -> String {
        model.to_owned()
    }
    /// The context window; 0 = unknown.
    fn context_window(&self, _model: &str, _flags: &Flags) -> i64 {
        0
    }
    /// A human model label.
    fn model_label(&self, model: &str) -> String {
        model.to_owned()
    }
    /// Flags for cheap one-shot turns (titles, commit messages).
    fn oneshot_flags(&self, _model: &str) -> Flags {
        Flags::new()
    }

    /// One agent turn. Events go to `cx.sink` synchronously and in order, each
    /// run through a [`crate::ContextUsageTracker`]; every provider result
    /// frame is also emitted as [`crate::AgentEvent::TurnEnd`]. On cancel the
    /// provider stops the remote run, emits nothing further, and returns
    /// [`ProviderError::canceled`] carrying the partial result.
    async fn run_turn(
        &self,
        req: TurnRequest,
        cx: TurnContext,
    ) -> Result<TurnResult, ProviderError>;

    /// Starts up before [`TurnContext::ready`] resolves and holds the prompt
    /// until it does, so turn setup overlaps the CLI's boot. Otherwise the
    /// app awaits its own readiness before [`Provider::run_turn`]. Leaving
    /// `ready` unset is always fine: the prompt goes out at once.
    fn defers_prompt(&self) -> bool {
        false
    }

    /// Whether a stored resume handle belongs to this provider and can still
    /// resume. False makes the app drop the handle and start fresh.
    fn resume_handle_fits(&self, _handle: &str) -> bool {
        true
    }

    /// A raw tool call in a common vocabulary for display. Default:
    /// passthrough.
    fn display_tool(&self, name: &str, input: &str) -> ToolDisplay {
        ToolDisplay {
            name: name.to_owned(),
            input: input.to_owned(),
        }
    }

    /// A working directory is going away: drop pooled processes and
    /// provider-side state bound to it.
    async fn release_cwd(&self, _cwd: &Path) -> Result<(), ProviderError> {
        Ok(())
    }

    /// A raw tool result as a transcript shows it. Default: passthrough.
    fn display_tool_result(&self, _name: &str, result: &str) -> String {
        result.to_owned()
    }

    /// Stops pooled processes.
    async fn shutdown(&self) {}
}

/// A tool call renamed into a common vocabulary (`Bash`, `Read`, `Edit`, …).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolDisplay {
    /// The common tool name (`Bash`, `Read`, `Edit`, `Task`, ...), or the
    /// raw name when there is no mapping.
    pub name: String,
    /// The input JSON reshaped to that tool's common fields (`command`,
    /// `file_path`, ...).
    pub input: String,
}

/// What a provider supports. Apps read these instead of provider ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderCaps {
    /// How tool permission prompts reach the human.
    pub permission: PermissionRoute,
    /// Mid-turn steering. `None` makes the app queue the steer as a new turn.
    pub steer: SteerSupport,
    /// Who owns conversation history across turns.
    pub history: HistoryMode,
    /// How app tools reach the agent.
    pub tool_transport: ToolTransport,
    /// Native fork of a resumed session (Claude `--fork-session`).
    pub native_fork: bool,
    /// Accepts `TurnRequest.images`.
    pub images: bool,
    /// `tools = Some("")` really disables tools.
    pub can_disable_tools: bool,
    /// Honors `TurnRequest.max_turns`.
    pub max_turns: bool,
    /// Streams `ThinkingDelta`/`TextDelta` when `include_partials`.
    pub partials: bool,
    /// Extra MCP server transports it can wire.
    pub user_mcp: McpTransports,
    /// Honors `TurnRequest.output_schema`. Providers without it fail a turn
    /// that sets one instead of ignoring it.
    pub structured_output: bool,
    /// How long the harness safely holds a call to the app's MCP server open
    /// (a tool waiting on a human); `None` when no limit matters. Past it the
    /// harness may fail the call on its own, so the app should answer before
    /// (e.g. end the call and ask again later).
    pub mcp_call_hold: Option<Duration>,
    /// How strictly it enforces [`TurnRequest::read_only`].
    pub read_only: ReadOnlySupport,
}

/// [`ProviderCaps::mcp_call_hold`] of a harness on the MCP SDK's 60 second
/// request timeout, or whose limit is unknown.
pub const SHORT_CALL_HOLD: Duration = Duration::from_secs(45);

impl ProviderCaps {
    /// A provider with no optional capability: no permission prompts, no
    /// steering, provider-kept history, tools over MCP. Start from it so a
    /// capability added later does not break the provider:
    ///
    /// ```
    /// use saddler_core::{ProviderCaps, SteerSupport};
    ///
    /// const CAPS: ProviderCaps = ProviderCaps {
    ///     steer: SteerSupport::Live,
    ///     images: true,
    ///     ..ProviderCaps::BASELINE
    /// };
    /// assert!(!CAPS.structured_output);
    /// ```
    pub const BASELINE: Self = Self {
        permission: PermissionRoute::None,
        steer: SteerSupport::None,
        history: HistoryMode::Native,
        tool_transport: ToolTransport::Mcp,
        native_fork: false,
        images: false,
        can_disable_tools: false,
        max_turns: false,
        partials: false,
        user_mcp: McpTransports {
            http: false,
            stdio: false,
        },
        structured_output: false,
        mcp_call_hold: None,
        read_only: ReadOnlySupport::None,
    };

    /// Fails a request that needs a capability `label` lacks, so it is not
    /// silently ignored. Call first in [`Provider::run_turn`].
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Unavailable`] naming the missing capability.
    pub fn check(&self, req: &TurnRequest, label: &str) -> Result<(), ProviderError> {
        if req.output_schema.is_some() && !self.structured_output {
            return Err(ProviderError::new(
                ErrorKind::Unavailable,
                format!("{label} does not support structured output (output_schema)"),
            ));
        }
        if req.read_only && self.read_only == ReadOnlySupport::None {
            return Err(ProviderError::new(
                ErrorKind::Unavailable,
                format!("{label} does not support read-only turns (read_only)"),
            ));
        }
        Ok(())
    }
}

impl Default for ProviderCaps {
    /// [`ProviderCaps::BASELINE`].
    fn default() -> Self {
        Self::BASELINE
    }
}

/// How a provider asks the human about a tool call under
/// [`crate::PermissionMode::Ask`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PermissionRoute {
    /// The app's MCP server serves [`crate::permission::prompt_tool`] and the
    /// provider passes it as the CLI prompt tool (Claude).
    McpPromptTool,
    /// The provider calls `cx.permissions` itself (Codex approvals, ACP
    /// permission requests).
    Callback,
    /// No prompts: the allowlist and the app's own tool checks decide
    /// (Cursor, compatible).
    None,
}

/// Whether a running turn accepts [`crate::Steer`]s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SteerSupport {
    /// No steering (ACP): send the follow-up as the next turn.
    None,
    /// A steer enters the running turn (Claude stdin after the next
    /// tool_result, Codex `turn/steer`, compatible between rounds).
    Live,
    /// Live when the backend allows, else cancel-and-follow-up inside the
    /// same `run_turn`.
    LiveOrRestart,
}

/// What holds a [`TurnRequest::read_only`] turn back from writing. The app's
/// own tools are never part of it: allow only read-only ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReadOnlySupport {
    /// Not enforced: [`ProviderCaps::check`] fails the turn.
    None,
    /// The harness's own plan mode, which the model follows and the harness
    /// may not enforce for every command (Cursor).
    Mode,
    /// The harness's edit tools are refused, and so is its shell except for
    /// commands the allowlist names (Claude `Bash(git diff:*)`) or a human
    /// approves under [`crate::PermissionMode::Ask`] (Claude, ACP). The
    /// compatible harness has no tools of its own.
    Tools,
    /// An OS sandbox blocks writes; read-only shell commands still run
    /// (Codex).
    Sandbox,
}

/// Who keeps the conversation between turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HistoryMode {
    /// The provider keeps the conversation; a resume handle continues it.
    Native,
    /// The provider rebuilds input from the stored transcript every turn
    /// (compatible).
    App,
}

/// How the app's tools reach the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ToolTransport {
    /// App tools over the MCP server (`TurnRequest.host_mcp`).
    Mcp,
    /// App tools run in-process through `cx.tools` (compatible harness).
    InProcess,
}

/// Which kinds of [`crate::McpAttach`] servers a provider can wire.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct McpTransports {
    /// Streamable-HTTP servers (`url`).
    pub http: bool,
    /// Stdio servers (`command`).
    pub stdio: bool,
}

/// Whether a provider can run turns right now (cheap, no I/O beyond a
/// binary lookup).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Availability {
    /// The binary or endpoint is configured. Login is not checked; see
    /// [`Provider::status`].
    Ready,
    /// The exact user-facing reason.
    Unavailable(String),
}

/// Install and login state. Each provider fills the fields it has.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ProviderStatus {
    /// The CLI binary was found, or the endpoint is configured.
    pub installed: bool,
    /// The resolved binary.
    pub path: String,
    /// The CLI or bridge version, when it reports one.
    pub version: String,
    /// Logged in / the key works / the ping succeeded.
    pub authenticated: bool,
    /// The API provider label (Claude: "Anthropic API").
    pub provider: String,
    /// Login or plan label.
    pub login_method: String,
    /// The account's organization, when reported.
    pub organization: String,
    /// The signed-in email, when reported.
    pub email: String,
    /// The subscription plan, when reported.
    pub plan: String,
    /// A short identity (email or API key name).
    pub account: String,
    /// How many models the key may use.
    pub model_count: i64,
    /// The command that logs in (`claude auth login`), when not logged in.
    pub login_hint: String,
    /// A user-facing reason when not ready.
    pub error: String,
    /// What `error` is about, for apps with their own wording; `None` when
    /// ready.
    pub problem: Option<Problem>,
}

/// Why a provider is not ready ([`ProviderStatus::problem`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Problem {
    /// The CLI or bridge is missing.
    NotInstalled,
    /// The provider's config lacks something (a base URL).
    NotConfigured,
    /// No login or key, or it was refused.
    NotSignedIn,
    /// Anything else: a probe timed out or failed, the endpoint is down.
    Other,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::OutputSchema;

    #[test]
    fn check_rejects_an_unenforced_schema() {
        let caps = ProviderCaps::BASELINE;
        let schema = TurnRequest {
            output_schema: Some(OutputSchema::default()),
            ..Default::default()
        };
        assert!(caps.check(&TurnRequest::default(), "X").is_ok());
        let err = caps.check(&schema, "X").unwrap_err();
        assert_eq!(err.kind, ErrorKind::Unavailable);
        assert_eq!(
            err.message,
            "X does not support structured output (output_schema)"
        );
        let on = ProviderCaps {
            structured_output: true,
            ..caps
        };
        assert!(on.check(&schema, "X").is_ok());
        let ro = TurnRequest {
            read_only: true,
            ..Default::default()
        };
        assert!(caps.check(&ro, "X").is_err());
        let on = ProviderCaps {
            read_only: ReadOnlySupport::Tools,
            ..caps
        };
        assert!(on.check(&ro, "X").is_ok());
    }
}
