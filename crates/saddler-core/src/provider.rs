//! The `Provider` trait: everything an app asks of an agent backend. Every
//! behavior that depends on the provider is a capability or a method here, so
//! apps never compare provider ids. Each provider takes its own config
//! struct at construction; nothing here reads app settings.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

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

    /// Starts a browser sign-in and returns the URL to open; then await
    /// [`Provider::wait_login`].
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Unavailable`] without
    /// [`ProviderCaps::browser_login`] or when the provider's config lacks
    /// something it needs, [`ErrorKind::Auth`] when it cannot start.
    async fn start_login(&self) -> Result<PendingLogin, ProviderError> {
        Err(lacks(self.label(), "browser sign-in"))
    }

    /// Waits for a sign-in, then reports the new [`Provider::status`].
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Auth`] when it fails, expires, is cancelled or
    /// `login_id` is unknown.
    async fn wait_login(&self, _login_id: &str) -> Result<ProviderStatus, ProviderError> {
        Err(lacks(self.label(), "browser sign-in"))
    }

    /// Stops a pending sign-in.
    async fn cancel_login(&self, _login_id: &str) {}

    /// Installs what the provider runs and returns its path.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Unavailable`] without [`ProviderCaps::install`],
    /// [`ErrorKind::Canceled`] when `cancel` fires, else
    /// [`ErrorKind::Failed`] with the step that failed.
    async fn install(
        &self,
        _cancel: &CancellationToken,
        _progress: &(dyn Fn(InstallProgress) + Send + Sync),
    ) -> Result<PathBuf, ProviderError> {
        Err(lacks(self.label(), "installing"))
    }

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
    /// Has [`Provider::start_login`]. Without it, `status().login_hint` names
    /// the command that signs in.
    pub browser_login: bool,
    /// Has [`Provider::install`].
    pub install: bool,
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
        browser_login: false,
        install: false,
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
    /// No steering here: send the follow-up as the next turn.
    None,
    /// A steer enters the running turn (Claude stdin after the next
    /// tool_result, Codex `turn/steer`, ACP a second prompt or the agent's
    /// own request, compatible between rounds).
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
    /// may not enforce for every command (Cursor), or tool denials that no
    /// live test has confirmed (ACP agents an app describes).
    Mode,
    /// The harness's edit tools are refused, and so is its shell except for
    /// commands the allowlist names (Claude `Bash(git diff:*)`) or a human
    /// approves under [`crate::PermissionMode::Ask`] (Claude, OpenCode,
    /// Antigravity, Grok). ACP agents refuse the whole shell under `Deny`, as they do
    /// not read scoped rules. The compatible harness has no tools of its own.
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

fn lacks(label: &str, what: &str) -> ProviderError {
    ProviderError::new(
        ErrorKind::Unavailable,
        format!("{label} does not support {what} from the app"),
    )
}

/// A sign-in waiting for the user ([`Provider::start_login`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PendingLogin {
    /// Pass to [`Provider::wait_login`] / [`Provider::cancel_login`].
    pub login_id: String,
    /// The URL to open in the browser.
    pub auth_url: String,
}

/// One step of [`Provider::install`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum InstallPhase {
    /// Looking up the pinned release.
    Resolving,
    /// Downloading the release.
    Downloading,
    /// Checking its checksum.
    Verifying,
    /// Unpacking it.
    Extracting,
    /// Installed.
    Done,
}

impl InstallPhase {
    /// The lowercase name.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Resolving => "resolving",
            Self::Downloading => "downloading",
            Self::Verifying => "verifying",
            Self::Extracting => "extracting",
            Self::Done => "done",
        }
    }
}

/// One [`Provider::install`] progress tick; `total` is 0 when unknown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallProgress {
    /// The current step.
    pub phase: InstallPhase,
    /// A human line for the step.
    pub message: String,
    /// Bytes done so far.
    pub current: i64,
    /// Bytes in total; 0 when unknown.
    pub total: i64,
}

impl InstallProgress {
    /// 0..100, or -1 when the total is unknown.
    pub fn percent(&self) -> i64 {
        if self.total <= 0 {
            return -1;
        }
        self.current * 100 / self.total
    }

    /// A JSON progress payload:
    /// `{phase, message, current, total, percent}` (keys sorted).
    pub fn event_payload(&self) -> serde_json::Value {
        let m: std::collections::BTreeMap<&str, serde_json::Value> = [
            ("current", self.current.into()),
            ("message", self.message.clone().into()),
            ("percent", self.percent().into()),
            ("phase", self.phase.as_str().into()),
            ("total", self.total.into()),
        ]
        .into_iter()
        .collect();
        serde_json::to_value(m).unwrap_or_default()
    }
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

    #[cfg(feature = "testing")]
    #[tokio::test]
    async fn sign_in_and_install_are_optional() {
        let p: &dyn Provider = &crate::testing::ScriptedProvider::new(Vec::new());
        assert!(!p.caps().browser_login && !p.caps().install);
        let err = p.start_login().await.unwrap_err();
        assert_eq!(err.kind, ErrorKind::Unavailable);
        assert!(err.message.contains("browser sign-in"), "{}", err.message);
        let err = p.install(&CancellationToken::new(), &|_| {}).await;
        assert_eq!(err.unwrap_err().kind, ErrorKind::Unavailable);
    }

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
