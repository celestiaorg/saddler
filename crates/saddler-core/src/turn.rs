//! One agent turn: what the app asks for and the channels a provider talks
//! back through.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::attach::UserImage;
use crate::event::AgentEvent;
use crate::id::{MessageId, SessionId};
use crate::message::Message;
use crate::permission::{PermissionDecision, PermissionMode, PermissionRequest};
use crate::provider::Flags;

/// Everything the app decides for a turn. Empty string fields mean unset.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TurnRequest {
    /// The app's grouping key (workspace, connection, …); opaque to the SDK.
    pub scope: String,
    /// App data passed through untouched.
    pub meta: Value,
    /// The BARE provider model id (no `provider/` prefix, see
    /// [`crate::parse_model_ref`]); empty = provider default.
    pub model: String,
    /// The model dimensions picked for this turn (`effort`, `context`,
    /// `fast`, ACP `mode`, compatible flag ids), keyed by
    /// [`crate::FlagDimension::id`]. Unknown keys are ignored.
    pub flags: Flags,
    /// The app's system prompt. Claude appends it to its own prompt unless
    /// its config replaces Claude Code's prompt with it.
    pub system_prompt: String,
    /// Extra overlay concatenated after `system_prompt`.
    pub append_system_prompt: String,
    /// Per-turn context (the open tab, the editor's contents): sent with this
    /// turn only, after the prompt on the user message (every provider), so
    /// the system prompt and the prompt cache stay stable. It is not part of
    /// the stored user row, so transcript replays and history rebuilds never
    /// resend it.
    pub turn_append_prompt: String,
    /// Re-attach the system prompt and append notes in the user message even
    /// when resuming. See [`standing_in_user_prompt`].
    pub refresh_standing: bool,
    /// The scoped tool allowlist. `None` = no restriction (provider
    /// default); `Some(vec![])` = nothing allowed where the provider gates
    /// on it.
    pub allowed_tools: Option<Vec<String>>,
    /// Claude `--tools`: the complete built-in toolbox. `Some("")` disables
    /// all tools where [`crate::ProviderCaps::can_disable_tools`].
    pub tools: Option<String>,
    /// The turn must not change files, whatever `allowed_tools`, `tools` and
    /// `permission_mode` (even `Bypass`) allow.
    /// [`crate::ProviderCaps::read_only`] says how strictly the harness holds
    /// to it. The app's own tools stay as `allowed_tools` grants them.
    pub read_only: bool,
    /// What happens to a tool call outside `allowed_tools`. The default,
    /// `Deny`, refuses it; `Ask` routes it to a [`PermissionAsker`].
    pub permission_mode: PermissionMode,
    /// The full wire text, persisted as the user row; may contain
    /// `⟦attachment:<id>⟧` markers.
    pub prompt: String,
    /// An optional UI label for the user row.
    pub display_text: String,
    /// The durable id of this turn's user row, when the app stored one
    /// before the turn. [`crate::HistoryMode::App`] providers skip that row
    /// when they rebuild input (they append `prompt` themselves), so set it
    /// or the prompt is sent twice. Empty keeps every row, for a turn that
    /// continues the conversation with a prompt no row holds.
    pub user_message_id: MessageId,
    /// Pasted images, in marker order ([`crate::attach`]).
    pub images: Vec<UserImage>,
    /// The agent's working directory: the project it reads and edits. Use
    /// an absolute path.
    pub cwd: PathBuf,
    /// The app's tool server for this turn; `None` when tools are not served
    /// over MCP.
    pub host_mcp: Option<HostMcp>,
    /// Extra MCP servers. Never log headers or env.
    pub mcp_servers: Vec<McpAttach>,
    /// Environment variables removed from spawned CLIs (secrets).
    pub env_scrub: Vec<String>,
    /// The provider session handle to continue (a previous
    /// [`crate::TurnResult::session_id`]); empty starts fresh. Check
    /// [`crate::Provider::resume_handle_fits`] first. A handle the harness no
    /// longer knows falls back to a new session, which gets
    /// `resume_fallback_prompt`.
    pub resume_session: String,
    /// The prompt to send instead of `prompt` when `resume_session` is set
    /// but the harness no longer knows it and a fresh session starts
    /// (typically the stored transcript as a preamble, then `prompt`), so
    /// the model keeps the conversation. Empty = send `prompt`. Providers
    /// deliver it the way they deliver a `prompt_on_stdin` prompt. See
    /// [`TurnRequest::prompt_for`].
    pub resume_fallback_prompt: String,
    /// With `resume_session`, continue in a new provider session that
    /// branches from it. Only providers with
    /// [`crate::ProviderCaps::native_fork`] honor it.
    pub fork_session: bool,
    /// A one-off turn the harness does not keep: it leaves nothing in the
    /// CLI's own history and its handle is not resumable (Claude
    /// `--no-session-persistence`, a Codex ephemeral thread, ACP agents
    /// delete the session the turn opened: see the ACP provider's
    /// `AcpEphemeral`). Other providers ignore it.
    pub ephemeral: bool,
    /// Put the prompt on stdin so a large transcript cannot blow ARG_MAX.
    pub prompt_on_stdin: bool,
    /// Emit [`AgentEvent::TextDelta`] / [`AgentEvent::ThinkingDelta`] while
    /// blocks stream (providers with [`crate::ProviderCaps::partials`]).
    pub include_partials: bool,
    /// Turn reasoning off for cheap one-shots (Claude).
    pub skip_thinking: bool,
    /// Cap tool-loop rounds; 0 = provider default (unlimited).
    pub max_turns: u32,
    /// The store session this turn records into ([`crate::HistoryMode::App`]
    /// providers rebuild input from it).
    pub session_id: SessionId,
    /// Drop transcript messages through this id (inclusive) when rebuilding
    /// input or writing a history preamble. An unknown id drops nothing.
    pub history_after_id: MessageId,
    /// Constrain the final answer to a JSON Schema; the parsed answer comes
    /// back as [`crate::TurnResult::structured_output`]. Check
    /// [`crate::ProviderCaps::structured_output`] first.
    pub output_schema: Option<OutputSchema>,
}

impl TurnRequest {
    /// `prompt`, then `turn_append_prompt` after a blank line: the user
    /// message for providers that send the turn's context with it. The prompt
    /// is kept as given.
    pub fn with_turn_context(&self, prompt: &str) -> String {
        match self.turn_append_prompt.trim() {
            "" => prompt.to_owned(),
            ctx => format!("{}\n\n{ctx}", prompt.trim_end()),
        }
    }

    /// The prompt for the session the provider actually opened: `prompt`,
    /// or `resume_fallback_prompt` when a resume was asked for (`resumed`
    /// false with `resume_session` set) and the fallback is non-empty.
    pub fn prompt_for(&self, resumed: bool) -> &str {
        if !resumed && !self.resume_session.is_empty() && !self.resume_fallback_prompt.is_empty() {
            &self.resume_fallback_prompt
        } else {
            &self.prompt
        }
    }
}

/// A JSON Schema the turn's final answer must match.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputSchema {
    /// A short identifier (`[a-zA-Z0-9_-]`, OpenAI requires one).
    pub name: String,
    /// The JSON Schema of the answer (an object schema).
    pub schema: Value,
}

/// The app's MCP tool server for one turn. Tools appear to the model as
/// `mcp__<name>__<tool>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostMcp {
    /// The MCP server name (`[A-Za-z0-9_-]`), the `<name>` in tool names.
    pub name: String,
    /// `http://127.0.0.1:<port>/<token>/mcp`.
    pub url: String,
    /// Bare tool name → [`ToolSpec::title`], for the tools that set one.
    pub titles: std::collections::BTreeMap<String, String>,
}

impl HostMcp {
    /// The human name of `tool`: its title when it is one of this server's
    /// tools and has one, else [`crate::permission::tool_label`].
    pub fn tool_label(&self, tool: &str) -> String {
        tool.trim()
            .strip_prefix(&format!("mcp__{}__", self.name))
            .and_then(|bare| self.titles.get(bare))
            .cloned()
            .unwrap_or_else(|| crate::permission::tool_label(tool))
    }
}

/// One extra MCP server for a turn (`name` is the mcp config key). Set `url`
/// for HTTP or `command` for stdio.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpAttach {
    /// The MCP config key; tools appear as `mcp__<name>__<tool>`.
    pub name: String,
    /// The streamable-HTTP endpoint; empty for a stdio server.
    pub url: String,
    /// HTTP headers sent with every request (auth tokens).
    pub headers: std::collections::BTreeMap<String, String>,
    /// The stdio server's executable; empty for an HTTP server.
    pub command: String,
    /// Arguments for `command`.
    pub args: Vec<String>,
    /// Environment for `command`.
    pub env: std::collections::BTreeMap<String, String>,
}

/// Whether the system prompt and `append_system_prompt` notes ride in the user
/// message.
/// Claude uses CLI flags instead, and fences them in the user message only on
/// a remount (a resumed Claude session keeps the system prompt it started
/// with); Cursor has no system prompt API and Codex needs the append notes
/// in-band on a fresh thread. `resumed` is true only
/// when the turn actually continued a live provider session: a failed resume
/// that fell back to a new one must re-attach the notes.
pub fn standing_in_user_prompt(req: &TurnRequest, resumed: bool) -> bool {
    req.refresh_standing || !resumed
}

/// The channels a provider reports through during
/// [`crate::Provider::run_turn`].
pub struct TurnContext {
    /// Cancels the turn. The provider stops the harness and `run_turn`
    /// returns [`crate::ErrorKind::Canceled`].
    pub cancel: CancellationToken,
    /// Receives every [`AgentEvent`] of the turn.
    pub sink: Arc<dyn EventSink>,
    /// Mid-turn steers. Set it only when [`crate::ProviderCaps::steer`] is
    /// not `None`; others ignore it.
    pub steer: Option<SteerInbox>,
    /// Answers permission prompts for [`crate::PermissionRoute::Callback`]
    /// providers under [`PermissionMode::Ask`]. Absent: requests are
    /// refused.
    pub permissions: Option<Arc<dyn PermissionAsker>>,
    /// The stored transcript, for [`crate::HistoryMode::App`] providers.
    pub history: Option<Arc<dyn HistorySource>>,
    /// The app's tools, for [`crate::ToolTransport::InProcess`] providers.
    pub tools: Option<Arc<dyn ToolHost>>,
    /// Resolves when the model may see the prompt. Only set for providers
    /// whose
    /// [`crate::Provider::defers_prompt`] is true.
    pub ready: Option<Ready>,
}

/// See [`TurnContext::ready`].
pub type Ready = Pin<Box<dyn Future<Output = ()> + Send>>;

impl TurnContext {
    /// A context with only the required channels; set the optional ones
    /// after.
    pub fn new(cancel: CancellationToken, sink: Arc<dyn EventSink>) -> Self {
        Self {
            cancel,
            sink,
            steer: None,
            permissions: None,
            history: None,
            tools: None,
            ready: None,
        }
    }
}

/// Receives a turn's events synchronously and in order; never drops.
/// Any `Fn(AgentEvent) + Send + Sync` closure is a sink.
pub trait EventSink: Send + Sync {
    /// Handles one event. Called on the provider's task, so keep it quick
    /// (queue slow work).
    fn emit(&self, ev: AgentEvent);
}

impl<F: Fn(AgentEvent) + Send + Sync> EventSink for F {
    fn emit(&self, ev: AgentEvent) {
        self(ev)
    }
}

/// Mid-turn steers for a running turn: the receiving end of a channel the
/// app sends [`Steer`]s into.
pub struct SteerInbox(
    /// The app keeps the matching `mpsc::Sender<Steer>`.
    pub mpsc::Receiver<Steer>,
);

impl SteerInbox {
    /// The next steer, waiting for one.
    pub async fn recv(&mut self) -> Option<Steer> {
        self.0.recv().await
    }

    /// The next queued steer, without waiting.
    pub fn try_next(&mut self) -> Option<Steer> {
        self.0.try_recv().ok()
    }

    /// Every queued steer with a non-blank prompt; blank ones are nacked.
    pub fn drain(&mut self) -> Vec<Steer> {
        let mut out = Vec::new();
        while let Some(s) = self.try_next() {
            if s.prompt.trim().is_empty()
                && s.display.as_deref().is_none_or(|d| d.trim().is_empty())
            {
                s.ack(false);
            } else {
                out.push(s);
            }
        }
        out
    }
}

/// One steer. `display` set means a "plain" steer (a chat follow-up): the
/// text goes to the model as is, shows as a user row, and is acked only once
/// really delivered. `None` is an orchestrator steer: it gets the
/// [`STEER_PREFIX`] (or its own [`Steer::with_prefix`]) and is acked on
/// receipt.
#[derive(Debug)]
pub struct Steer {
    /// The text the model receives.
    pub prompt: String,
    /// `Some` for a plain steer: the user-row label (empty = the prompt).
    pub display: Option<String>,
    /// `true` = delivered into the running turn. Dropping the steer unacked
    /// answers `false` and the app falls back to a new turn.
    pub ack: oneshot::Sender<bool>,
    /// The line put above an orchestrator steer's text; `None` =
    /// [`STEER_PREFIX`], empty = none. Ignored on plain steers.
    pub prefix: Option<String>,
    /// Images named by `⟦attachment:<id>⟧` markers in `prompt`, as in
    /// [`TurnRequest::images`].
    pub images: Vec<UserImage>,
}

impl Steer {
    /// A steer and the receiver its delivery answer arrives on.
    pub fn new(
        prompt: impl Into<String>,
        display: Option<String>,
    ) -> (Self, oneshot::Receiver<bool>) {
        let (ack, rx) = oneshot::channel();
        (
            Self {
                prompt: prompt.into(),
                display,
                ack,
                prefix: None,
                images: Vec::new(),
            },
            rx,
        )
    }

    /// Sets [`Steer::prefix`].
    #[must_use]
    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = Some(prefix.into());
        self
    }

    /// Sets [`Steer::images`].
    #[must_use]
    pub fn with_images(mut self, images: Vec<UserImage>) -> Self {
        self.images = images;
        self
    }

    /// Whether `display` is set (a chat follow-up rather than an
    /// orchestrator steer).
    pub fn is_plain(&self) -> bool {
        self.display.is_some()
    }

    /// The trimmed model prompt and UI text of a plain steer. A blank prompt
    /// falls back to the display text; a blank display to the prompt.
    pub fn plain_parts(&self) -> (String, String) {
        let prompt = self.prompt.trim();
        let display = self.display.as_deref().unwrap_or_default().trim();
        if prompt.is_empty() {
            return (display.to_owned(), display.to_owned());
        }
        let display = if display.is_empty() { prompt } else { display };
        (prompt.to_owned(), display.to_owned())
    }

    /// The user-message body written into the running turn: the composer text
    /// for a plain steer, the prefixed summary otherwise.
    pub fn stdin_text(&self) -> String {
        if self.is_plain() {
            return self.plain_parts().0;
        }
        let msg = self.prompt.trim();
        if msg.is_empty() {
            return String::new();
        }
        self.prefixed(msg)
    }

    fn prefixed(&self, text: &str) -> String {
        match self.prefix.as_deref().unwrap_or(STEER_PREFIX) {
            "" => text.to_owned(),
            p => format!("{p}\n{text}"),
        }
    }

    /// The user row for a delivered plain steer; `None` for orchestrator steers
    /// and blank ones. `live_steer` is false when delivery started a new
    /// provider run.
    pub fn user_event(&self, live_steer: bool) -> Option<AgentEvent> {
        if !self.is_plain() {
            return None;
        }
        let (text, display) = self.plain_parts();
        if text.is_empty() {
            return None;
        }
        let display = if display == text {
            String::new()
        } else {
            display
        };
        let images = self.images.iter().map(|i| UserImage {
            data: String::new(),
            ..i.clone()
        });
        Some(AgentEvent::User {
            text,
            display,
            live_steer,
            images: images.collect(),
        })
    }

    /// Answers the app; a closed receiver is fine.
    pub fn ack(self, delivered: bool) {
        let _ = self.ack.send(delivered);
    }
}

/// The default line above an orchestrator steer.
pub const STEER_PREFIX: &str = "Steer (follow this; it supersedes earlier plan guidance):";

/// The canonical steer text, used as a new agent's prompt suffix and as an
/// in-flight user message.
pub fn format_steer_user_message(summary: &str) -> String {
    format!("{STEER_PREFIX}\n{summary}")
}

/// One follow-up user message for a batch of steers (for providers that must
/// cancel and send once). Plain steers join their prompts; orchestrator
/// steers share one prefix, the first one's.
pub fn follow_up_text(steers: &[Steer]) -> String {
    let parts: Vec<String> = if steers.iter().all(Steer::is_plain) {
        steers.iter().map(|s| s.plain_parts().0).collect()
    } else {
        steers.iter().map(|s| s.prompt.trim().to_owned()).collect()
    };
    let joined = parts
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    match steers.iter().find(|s| !s.is_plain()) {
        Some(s) if !joined.is_empty() => s.prefixed(&joined),
        _ => joined,
    }
}

/// Asks the human about a tool call. Returns promptly when the turn is
/// cancelled.
#[async_trait::async_trait]
pub trait PermissionAsker: Send + Sync {
    /// Blocks until the human answers, the turn ends, or the app's timeout
    /// denies. `Err` means the request was abandoned (the turn went away).
    async fn ask(&self, req: PermissionRequest) -> Result<PermissionDecision, PermissionAbandoned>;
}

/// The asking turn ended before an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("permission request abandoned")]
pub struct PermissionAbandoned;

/// The stored transcript for providers that rebuild history each turn.
#[async_trait::async_trait]
pub trait HistorySource: Send + Sync {
    /// The session's messages in order; empty when unavailable.
    async fn transcript(&self, session_id: &SessionId) -> Vec<Message>;
    /// The message id history is rebuilt after; empty when none.
    async fn history_after(&self, session_id: &SessionId) -> MessageId;
    /// The directory relative paths in stored `image` blocks resolve under
    /// (where the app keeps attachment bytes); `None` drops stored images
    /// from rebuilt history.
    fn image_root(&self) -> Option<std::path::PathBuf> {
        None
    }
}

/// The app's tools for in-process providers and the MCP server. Bound to one
/// turn.
#[async_trait::async_trait]
pub trait ToolHost: Send + Sync {
    /// The registry filtered by the turn's allowlist, under the names the
    /// model should call.
    fn tools(&self, allowed: Option<&[String]>) -> Vec<ToolSpec>;
    /// Runs one call. Unknown and disallowed tools come back as error
    /// outcomes with fixed wording. Calls to [`ToolSpec::read_only`] tools
    /// can overlap within a turn.
    async fn call(&self, name: &str, args: &str, meta: ToolCallMeta) -> ToolOutcome;
    /// How the model should use these tools together, sent as the MCP
    /// server's `instructions` when a client connects. In-process providers
    /// do not send it: put it in the system prompt there.
    fn instructions(&self) -> Option<String> {
        None
    }
}

/// One advertised tool.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolSpec {
    /// The bare tool name (`[A-Za-z0-9_-]`); MCP harnesses see it as
    /// `mcp__<server>__<name>`.
    pub name: String,
    /// The human label, used in permission prompts
    /// ([`HostMcp::tool_label`]) and sent as the MCP tool `title`; empty =
    /// derived from the name.
    pub title: String,
    /// What the tool does, for the model.
    pub description: String,
    /// The JSON schema of the arguments.
    pub schema: Value,
    /// The tool changes nothing. Over MCP it is sent as
    /// `annotations.readOnlyHint`, which lets Claude Code and Codex run its
    /// calls in parallel, as the compatible provider does: [`ToolHost::call`]
    /// then runs concurrently within a turn.
    pub read_only: bool,
}

/// Context for one [`ToolHost::call`].
#[derive(Debug, Clone)]
pub struct ToolCallMeta {
    /// The harness's tool-use id when it sends one (over MCP, Claude's
    /// `_meta` tool-use id); may be empty.
    pub call_id: String,
    /// Fires when the turn is cancelled or the caller went away; long tools
    /// should stop.
    pub cancel: CancellationToken,
}

/// The result of one [`ToolHost::call`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolOutcome {
    /// The output the model sees.
    pub text: String,
    /// Images the model sees after `text`. The MCP server sends them as
    /// image content; the compatible provider sends them in a user message
    /// after the results, or a note when the model takes no images.
    pub images: Vec<ToolImage>,
    /// Report the call as failed (the model sees an error result).
    pub is_error: bool,
    /// The tool ends the turn after this call (e.g. a question for the
    /// human); ignored with `is_error`. In-process providers (compatible)
    /// end the turn themselves and return `Ok`. Over MCP the server signals
    /// it on its `Registration::halted` token (`saddler_mcp`) and the app
    /// cancels the turn, treating the `Canceled` error as a halt.
    pub halt: bool,
}

/// An image in a [`ToolOutcome`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolImage {
    /// The MIME type, e.g. `image/png`.
    pub mime: String,
    /// The image bytes as standard base64 (no `data:` prefix).
    pub data: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_and_its_events_cross_the_wire() {
        let req = TurnRequest {
            prompt: "hi".into(),
            cwd: "/p".into(),
            host_mcp: Some(HostMcp {
                name: "app".into(),
                url: "http://127.0.0.1:1/t/mcp".into(),
                titles: [("ask".to_owned(), "Ask the human".to_owned())].into(),
            }),
            ..Default::default()
        };
        let json = serde_json::to_string(&req).unwrap();
        assert_eq!(serde_json::from_str::<TurnRequest>(&json).unwrap(), req);
        let host = req.host_mcp.unwrap();
        assert_eq!(host.tool_label("mcp__app__ask"), "Ask the human");
        assert_eq!(host.tool_label("mcp__app__list_all"), "List all");
        assert_eq!(host.tool_label("mcp__other__ask"), "Ask");
        let sparse: TurnRequest = serde_json::from_str(r#"{"prompt":"hi"}"#).unwrap();
        assert_eq!(sparse.prompt, "hi");
        let ev = AgentEvent::Step(crate::event::ToolStep {
            id: "t1".into(),
            ..Default::default()
        });
        let json = serde_json::to_string(&ev).unwrap();
        assert_eq!(serde_json::from_str::<AgentEvent>(&json).unwrap(), ev);
    }

    #[test]
    fn standing_in_user_prompt_cases() {
        let resume = TurnRequest {
            resume_session: "s".into(),
            ..Default::default()
        };
        assert!(
            standing_in_user_prompt(&TurnRequest::default(), false),
            "fresh turn"
        );
        assert!(!standing_in_user_prompt(&resume, true), "ordinary resume");
        assert!(
            standing_in_user_prompt(&resume, false),
            "failed resume fallback"
        );
        let remount = TurnRequest {
            refresh_standing: true,
            ..resume
        };
        assert!(standing_in_user_prompt(&remount, true), "mode remount");
    }

    #[test]
    fn prompt_for_cases() {
        let mut req = TurnRequest {
            prompt: "p".into(),
            resume_fallback_prompt: "history p".into(),
            ..Default::default()
        };
        assert_eq!(req.prompt_for(false), "p", "fresh turn: no resume asked");
        req.resume_session = "s".into();
        assert_eq!(req.prompt_for(true), "p", "resumed");
        assert_eq!(req.prompt_for(false), "history p", "resume fell back");
        req.resume_fallback_prompt.clear();
        assert_eq!(req.prompt_for(false), "p", "no fallback set");
    }

    #[test]
    fn steer_text() {
        let (plain, _) = Steer::new(" do it ", Some("Do it".into()));
        assert_eq!(plain.stdin_text(), "do it");
        assert_eq!(
            plain.user_event(true),
            Some(AgentEvent::User {
                text: "do it".into(),
                display: "Do it".into(),
                live_steer: true,
                images: Vec::new(),
            })
        );
        let (same, _) = Steer::new("x", Some(String::new()));
        assert_eq!(same.plain_parts(), ("x".into(), "x".into()));
        assert!(
            matches!(same.user_event(false), Some(AgentEvent::User { ref display, .. }) if display.is_empty())
        );
        let (blank, _) = Steer::new(" ", Some("shown".into()));
        assert_eq!(blank.plain_parts(), ("shown".into(), "shown".into()));
        let (conductor, _) = Steer::new(" tighten ", None);
        assert_eq!(
            conductor.stdin_text(),
            "Steer (follow this; it supersedes earlier plan guidance):\ntighten"
        );
        assert_eq!(conductor.user_event(true), None);
        assert_eq!(follow_up_text(&[plain, same]), "do it\n\nx");
        let (a, _) = Steer::new("a", None);
        let (b, _) = Steer::new(" ", None);
        let (c, _) = Steer::new("c", None);
        assert_eq!(
            follow_up_text(&[a, b, c]),
            format_steer_user_message("a\n\nc")
        );
        assert_eq!(follow_up_text(&[]), "");
        let (own, _) = Steer::new("go", None);
        let own = own.with_prefix("From the conductor:");
        assert_eq!(own.stdin_text(), "From the conductor:\ngo");
        assert_eq!(follow_up_text(&[own]), "From the conductor:\ngo");
        let (bare, _) = Steer::new("go", None);
        assert_eq!(bare.with_prefix("").stdin_text(), "go");
    }

    #[tokio::test]
    async fn steer_ack_and_drop() {
        let (tx, rx) = mpsc::channel(4);
        let mut inbox = SteerInbox(rx);
        let (s1, a1) = Steer::new("one", None);
        let (s2, a2) = Steer::new("  ", None);
        let (s3, a3) = Steer::new("three", None);
        for s in [s1, s2, s3] {
            tx.send(s).await.unwrap();
        }
        let got = inbox.drain();
        assert_eq!(got.len(), 2);
        assert!(!a2.await.unwrap());
        let mut got = got.into_iter();
        got.next().unwrap().ack(true);
        drop(got);
        assert!(a1.await.unwrap());
        assert!(
            a3.await.is_err(),
            "dropped unacked steer reads as not delivered"
        );
    }
}
