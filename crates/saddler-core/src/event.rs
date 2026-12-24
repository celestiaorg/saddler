//! Normalized agent events and turn results.
//!
//! Events carry the provider's RAW tool vocabulary: a step's name and input
//! and a result's text are verbatim provider data, because the session store
//! is the lossless record of what the provider did. Rendering them in the
//! common cross-provider vocabulary happens at the display boundary
//! ([`crate::Provider::display_tool`]).
//!
//! MCP calls are the exception: every provider reports them as
//! `mcp__<server>__<tool>` with the tool's own arguments as input and its
//! text as the result, whatever envelope the harness wraps them in, so apps
//! and allowlists can key on one name.
//!
//! Empty string fields mean absent. `parent` is the provider tool-use id of the
//! Task subagent an event belongs to (Claude `parent_tool_use_id`); empty for
//! the parent turn. `uuid` is the provider frame id used for fallback
//! retraction.

use serde::{Deserialize, Serialize};

use crate::json::is_zero;

/// [`AgentEvent::Compact`] `status` when compaction begins (live only; the
/// recorder does not store it).
pub const COMPACT_STARTED: &str = "started";
/// [`AgentEvent::Compact`] `status` when compaction finished; the recorder
/// stores it as a `compact` block.
pub const COMPACT_DONE: &str = "done";
/// [`AgentEvent::Compact`] `status` when compaction failed and the context is
/// unchanged (live only; the recorder does not store it).
pub const COMPACT_FAILED: &str = "failed";

/// One `system/init` `mcp_servers[]` entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerStatus {
    /// The MCP config key the harness reports (the host server's
    /// [`crate::HostMcp::name`] or an [`crate::McpAttach::name`]).
    pub name: String,
    /// connected | failed | pending.
    pub status: String,
}

/// Prompt-side token footprint for the context meter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TokenUsage {
    /// Uncached prompt tokens.
    #[serde(skip_serializing_if = "is_zero")]
    pub input_tokens: i64,
    /// Generated tokens (including reasoning where the provider counts it).
    #[serde(skip_serializing_if = "is_zero")]
    pub output_tokens: i64,
    /// Prompt tokens written to the provider's prompt cache.
    #[serde(skip_serializing_if = "is_zero")]
    pub cache_creation_tokens: i64,
    /// Prompt tokens served from the provider's prompt cache.
    #[serde(skip_serializing_if = "is_zero")]
    pub cache_read_tokens: i64,
    /// The model limit in tokens when known; 0 = unknown.
    #[serde(skip_serializing_if = "is_zero")]
    pub context_window: i64,
}

impl TokenUsage {
    /// Fresh input plus cache read/create. Output tokens do not occupy the
    /// window.
    pub fn context_used(&self) -> i64 {
        self.input_tokens + self.cache_read_tokens + self.cache_creation_tokens
    }

    /// Overlays the latest per-inference footprint onto a terminal result.
    /// Claude/Cursor result usage is cumulative billing across the turn and can
    /// exceed the window; the composer meter needs the latest footprint.
    /// `context_window` is left untouched.
    pub fn prefer_context(&mut self, latest: &TokenUsage) {
        if latest.context_used() <= 0 {
            return;
        }
        self.input_tokens = latest.input_tokens;
        self.output_tokens = latest.output_tokens;
        self.cache_creation_tokens = latest.cache_creation_tokens;
        self.cache_read_tokens = latest.cache_read_tokens;
    }
}

/// The final outcome of an agent turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TurnResult {
    /// The resume handle to store (Claude session, Codex thread, Cursor
    /// agent id, last Responses id).
    pub session_id: String,
    /// success | error_max_turns | error_during_execution |
    /// error_structured_output | ... (the harness's own result subtype).
    pub subtype: String,
    /// The harness finished but reported failure (max turns, an execution
    /// error, an answer that did not match `output_schema`). Unlike an `Err`
    /// from [`crate::Provider::run_turn`], the turn did run; `text` or
    /// `subtype` says why.
    pub is_error: bool,
    /// Model rounds (inference + tool calls) the turn took, when reported.
    pub num_turns: i64,
    /// The provider-measured turn wall time; 0 = no real turn end.
    pub duration_ms: i64,
    /// Final assistant text (success only).
    pub text: String,
    /// The latest per-inference footprint, not cumulative billing.
    #[serde(flatten)]
    pub usage: TokenUsage,
    /// Tokens billed across the whole turn; empty when the provider reports
    /// no turn total.
    #[serde(skip)]
    pub total: TokenUsage,
    /// Tail of the CLI's stderr: usage refusals, auth failures and outages
    /// land there, which is what separates transient failures from genuine
    /// ones.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stderr: String,
    /// The final answer as JSON when the turn asked for one
    /// ([`crate::TurnRequest::output_schema`]); it matches that schema.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<serde_json::Value>,
}

/// A tool call.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolStep {
    /// The provider's tool-use id; the recorder mints its own.
    pub id: String,
    /// The tool name as the harness reports it: a builtin (`Bash`,
    /// `shell`, `edit`) or `mcp__<server>__<tool>`. Render it through
    /// [`crate::Provider::display_tool`].
    pub name: String,
    /// One-line human summary of the input for the feed (provider-computed).
    pub summary: String,
    /// The verbatim input JSON; empty = none.
    pub input: String,
    /// The provider tool-use id of the Task subagent that made this call;
    /// empty for the parent turn.
    pub parent: String,
    /// The provider frame id, used for fallback retraction.
    pub uuid: String,
}

/// A tool result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolResultEvent {
    /// The provider tool-use id this answers.
    pub id: String,
    /// The tool name when the provider reports it (Claude does not).
    pub name: String,
    /// Full arguments when the provider only attaches them on completion
    /// (Codex MCP); empty otherwise. Those also came as an
    /// [`AgentEvent::ToolInput`] just before.
    pub input: String,
    /// The tool output as text, verbatim from the harness.
    pub text: String,
    /// The tool failed or was refused.
    pub is_error: bool,
    /// The provider clipped this result for size.
    pub truncated: bool,
    /// The provider tool-use id of the Task subagent this result belongs
    /// to; empty for the parent turn.
    pub parent: String,
    /// The provider frame id, used for fallback retraction.
    pub uuid: String,
    /// The output's images, from the compatible provider only.
    pub images: Vec<crate::ToolImage>,
}

/// One normalized event of a running turn, delivered to
/// [`crate::TurnContext::sink`] in order.
///
/// `parent` fields name the Task subagent an event belongs to (empty for the
/// parent turn; see [`AgentEvent::nested`]). `uuid` fields are provider frame
/// ids that a later [`AgentEvent::Fallback`] may retract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum AgentEvent {
    /// The harness started (or resumed) its session. Usually first.
    Init {
        /// The provider's resume handle so far (Claude session, Codex
        /// thread, ...); the recorder stores it as the session's
        /// `provider_ref`. Empty when not known yet.
        session_id: String,
        /// The model the harness runs, when reported.
        model: String,
        /// Connection state of each MCP server the harness loaded, when it
        /// reports them (Claude, Codex). A `failed` host server means the
        /// app's tools are missing this turn.
        mcp_servers: Vec<McpServerStatus>,
    },
    /// A complete assistant text block. Repeats any `TextDelta`s that
    /// streamed it; a UI that printed the deltas replaces them with this.
    Text {
        /// The block's full text.
        text: String,
        /// The provider frame id.
        uuid: String,
        /// The Task subagent this belongs to; empty for the parent turn.
        parent: String,
    },
    /// Streamed assistant text, only with
    /// [`crate::TurnRequest::include_partials`] on a provider with
    /// [`crate::ProviderCaps::partials`]. Live only: not recorded.
    TextDelta {
        /// The next fragment.
        text: String,
        /// The Task subagent this belongs to; empty for the parent turn.
        parent: String,
    },
    /// A complete thinking block. Redacted thinking has empty text and a
    /// signature.
    Thinking {
        /// The reasoning text; empty when redacted.
        text: String,
        /// The provider's signature, kept for replay (Anthropic).
        signature: String,
        /// The provider frame id.
        uuid: String,
        /// The Task subagent this belongs to; empty for the parent turn.
        parent: String,
    },
    /// Streamed thinking text (live only, like `TextDelta`).
    ThinkingDelta {
        /// The next fragment.
        text: String,
        /// The Task subagent this belongs to; empty for the parent turn.
        parent: String,
    },
    /// Cumulative thinking-token estimate (headless Claude redacts the text).
    /// Show "thinking ~N tokens"; the recorder stamps the estimate on the
    /// following `Thinking` block.
    ThinkingTokens {
        /// The running estimate for the current thinking block.
        tokens: i64,
        /// The provider frame id.
        uuid: String,
        /// The Task subagent this belongs to; empty for the parent turn.
        parent: String,
    },
    /// The model called a tool. Its [`ToolResult`](AgentEvent::ToolResult)
    /// follows with the same `id`.
    Step(ToolStep),
    /// The final arguments of an earlier `Step`, from a provider that only
    /// has them once the call ends (Codex MCP calls). Comes before the
    /// call's [`ToolResult`](AgentEvent::ToolResult); replace the arguments
    /// shown so far. The recorder updates the stored `tool_use` block.
    ToolInput {
        /// The [`ToolStep::id`] this belongs to.
        id: String,
        /// The verbatim input JSON.
        input: String,
    },
    /// A tool finished.
    ToolResult(ToolResultEvent),
    /// Latest context footprint (live meter; not recorded).
    Usage(TokenUsage),
    /// Status text for the UI (API retry, steer drain); not transcript.
    Notice {
        /// The line to show.
        text: String,
    },
    /// Provider context compaction. A `started` event can show a spinner;
    /// `done` or `failed` ends it. The `done` one is recorded as a `compact`
    /// block.
    Compact {
        /// [`COMPACT_STARTED`] | [`COMPACT_DONE`] | [`COMPACT_FAILED`].
        status: String,
        /// auto | manual, when reported.
        trigger: String,
        /// The provider's summary of the compacted context, when it streams
        /// one.
        summary: String,
        /// The context size before compaction, when reported.
        pre_tokens: i64,
        /// The provider frame id.
        uuid: String,
        /// The Task subagent this belongs to; empty for the parent turn.
        parent: String,
    },
    /// A user row produced inside the turn: a delivered plain
    /// [`crate::Steer`]. The recorder closes the current message and writes
    /// a user message.
    User {
        /// The text the model received.
        text: String,
        /// UI label when it differs from `text`.
        display: String,
        /// `true`: delivered into the running provider run. `false`: a new
        /// provider run started (cancel and follow up), so tool ids may
        /// repeat.
        live_steer: bool,
        /// [`crate::Steer::images`] without their bytes; stored as `image`
        /// blocks.
        #[serde(default)]
        images: Vec<crate::UserImage>,
    },
    /// Model handoff, and/or provider frames to retract (Claude). Drop the
    /// rows whose `uuid` is listed and show the switch.
    Fallback {
        /// The model that declined.
        from_model: String,
        /// The model that continues; empty when this only retracts.
        to_model: String,
        /// Frame uuids whose output is void.
        retracted_uuids: Vec<String>,
        /// The provider frame id.
        uuid: String,
    },
    /// A plan proposed through a provider-native tool (Cursor `createPlan`).
    /// Not recorded; show it for approval if the app has a plan flow.
    PlanProposal {
        /// The plan as markdown.
        body: String,
    },
    /// A provider result frame. Usually last, but a restart steer
    /// ([`crate::SteerSupport::LiveOrRestart`]) can end one provider run and
    /// start another inside the same `run_turn`; `duration_ms > 0` marks the
    /// real turn end. The recorder completes the open message with its usage.
    TurnEnd(TurnResult),
}

impl AgentEvent {
    /// The event kind's name.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Init { .. } => "init",
            Self::Text { .. } => "text",
            Self::TextDelta { .. } => "text_delta",
            Self::Thinking { .. } => "thinking",
            Self::ThinkingDelta { .. } => "thinking_delta",
            Self::ThinkingTokens { .. } => "thinking_tokens",
            Self::Step(_) => "step",
            Self::ToolInput { .. } => "tool_input",
            Self::ToolResult(_) => "tool_result",
            Self::Usage(_) => "usage",
            Self::Notice { .. } => "notice",
            Self::Compact { .. } => "compact",
            Self::User { .. } => "user",
            Self::Fallback { .. } => "fallback",
            Self::PlanProposal { .. } => "plan_proposal",
            Self::TurnEnd(_) => "result",
        }
    }

    /// The parent Task tool-use id of a multiplexed subagent event; empty for
    /// the parent turn.
    pub fn parent(&self) -> &str {
        match self {
            Self::Text { parent, .. }
            | Self::TextDelta { parent, .. }
            | Self::Thinking { parent, .. }
            | Self::ThinkingDelta { parent, .. }
            | Self::ThinkingTokens { parent, .. }
            | Self::Compact { parent, .. } => parent,
            Self::Step(s) => &s.parent,
            Self::ToolResult(r) => &r.parent,
            _ => "",
        }
    }

    /// Whether this event belongs to a nested Task subagent.
    pub fn nested(&self) -> bool {
        !self.parent().is_empty()
    }

    /// The provider frame id, when the event carries one.
    pub fn uuid(&self) -> &str {
        match self {
            Self::Text { uuid, .. }
            | Self::Thinking { uuid, .. }
            | Self::ThinkingTokens { uuid, .. }
            | Self::Compact { uuid, .. }
            | Self::Fallback { uuid, .. } => uuid,
            Self::Step(s) => &s.uuid,
            Self::ToolResult(r) => &r.uuid,
            _ => "",
        }
    }
}

/// Remembers the latest `Usage` footprint so a following `TurnEnd` stamps the
/// meter with it instead of cumulative result usage. Providers run every event
/// through `observe` before emitting it.
#[derive(Debug, Clone, Default)]
pub struct ContextUsageTracker {
    last: TokenUsage,
}

impl ContextUsageTracker {
    /// Remembers a `Usage` footprint, or stamps the last one onto a
    /// `TurnEnd`'s `usage`. Other events pass through untouched.
    pub fn observe(&mut self, ev: &mut AgentEvent) {
        match ev {
            AgentEvent::Usage(u) if u.context_used() > 0 => self.last = u.clone(),
            AgentEvent::TurnEnd(r) => r.usage.prefer_context(&self.last),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_json_matches_go_tags() {
        let r = TurnResult {
            session_id: "s".into(),
            subtype: "success".into(),
            num_turns: 2,
            duration_ms: 10,
            text: "ok".into(),
            usage: TokenUsage {
                input_tokens: 5,
                context_window: 200_000,
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            r#"{"sessionId":"s","subtype":"success","isError":false,"numTurns":2,"durationMs":10,"text":"ok","inputTokens":5,"contextWindow":200000}"#
        );
    }

    #[test]
    fn tracker_prefers_last_usage() {
        let mut t = ContextUsageTracker::default();
        let usage = |i, c| {
            AgentEvent::Usage(TokenUsage {
                input_tokens: i,
                cache_read_tokens: c,
                ..Default::default()
            })
        };
        t.observe(&mut usage(50, 10_000));
        t.observe(&mut usage(200, 90_000));
        t.observe(&mut usage(0, 0));
        let mut end = AgentEvent::TurnEnd(TurnResult {
            usage: TokenUsage {
                input_tokens: 250,
                cache_read_tokens: 100_000,
                context_window: 1_000_000,
                ..Default::default()
            },
            total: TokenUsage {
                input_tokens: 250,
                cache_read_tokens: 100_000,
                ..Default::default()
            },
            ..Default::default()
        });
        t.observe(&mut end);
        let AgentEvent::TurnEnd(r) = end else {
            unreachable!()
        };
        assert_eq!(
            (
                r.usage.input_tokens,
                r.usage.cache_read_tokens,
                r.usage.context_window
            ),
            (200, 90_000, 1_000_000)
        );
        assert_eq!(r.usage.context_used(), 90_200);
        assert_eq!(r.total.context_used(), 100_250, "total untouched");
    }
}
