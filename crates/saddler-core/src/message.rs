//! The provider-neutral transcript: a session owns ordered [`Message`]s, each
//! message owns typed [`ContentBlock`]s.

use std::collections::{BTreeMap, HashMap};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::event::TokenUsage;
use crate::id::{MessageId, SessionId};
use crate::json::{is_false, is_zero, null_default};

// Content-block types. The set is OPEN: a stored type a reader doesn't
// recognize must round-trip, never error.
/// The `type` of a [`TextPayload`].
pub const BLOCK_TEXT: &str = "text";
/// The `type` of a [`ThinkingPayload`].
pub const BLOCK_THINKING: &str = "thinking";
/// The `type` of a [`ToolUsePayload`].
pub const BLOCK_TOOL_USE: &str = "tool_use";
/// The `type` of a [`ToolResultPayload`].
pub const BLOCK_TOOL_RESULT: &str = "tool_result";
/// The `type` of an [`ImagePayload`].
pub const BLOCK_IMAGE: &str = "image";
/// The `type` of a [`CompactPayload`].
pub const BLOCK_COMPACT: &str = "compact";
/// The `type` of a [`FallbackPayload`].
pub const BLOCK_FALLBACK: &str = "fallback";

/// Who a [`Message`] is from. Tool results are `User` messages, following
/// Anthropic's conversation shape.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// The human's prompt, a delivered steer, or tool results.
    #[default]
    User,
    /// Model output: text, thinking and tool calls.
    Assistant,
    /// App-written context. The recorder never writes it; the compatible
    /// history rebuild replays it like user text.
    System,
}

impl Role {
    /// The lowercase name (`user`, `assistant`, `system`), as stored.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::System => "system",
        }
    }

    /// The inverse of [`Role::as_str`]; `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

/// A message is `Pending`/`Streaming` while its turn runs, `Complete` once its
/// final block is written, `Error` if the turn failed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamStatus {
    /// Written but nothing streamed yet.
    #[default]
    Pending,
    /// The turn is still writing blocks into it.
    Streaming,
    /// Finished normally.
    Complete,
    /// The turn failed, was cancelled, or its result reported an error.
    Error,
}

impl StreamStatus {
    /// The lowercase name, as stored.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Streaming => "streaming",
            Self::Complete => "complete",
            Self::Error => "error",
        }
    }

    /// The inverse of [`StreamStatus::as_str`]; `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(Self::Pending),
            "streaming" => Some(Self::Streaming),
            "complete" => Some(Self::Complete),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

/// One turn element, stamped with the model and provider that produced it so
/// history is self-describing across mid-session model changes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Message {
    /// A UUIDv7 minted by the store unless the writer chose one.
    pub id: MessageId,
    /// The session that first wrote this message (differs from the reader's
    /// session for messages shared through a fork).
    pub origin_session_id: SessionId,
    /// Who the message is from.
    pub role: Role,
    /// The model that wrote an assistant message; empty on user messages.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// The [`crate::Provider::id`] that ran the turn.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub provider: String,
    /// Whether the message is still being written, and how it ended.
    pub stream_status: StreamStatus,
    /// The context meter's last-request footprint.
    pub usage: TokenUsage,
    /// Tokens billed across the turn this message ended.
    pub total: TokenUsage,
    /// The wall time of the turn this message ended; 0 on every message but
    /// the last of a turn.
    #[serde(skip_serializing_if = "is_zero")]
    pub duration_ms: i64,
    /// Unix ms.
    pub created_at: i64,
    /// Unix ms when the store completed it; 0 while streaming.
    #[serde(skip_serializing_if = "is_zero")]
    pub completed_at: i64,
    /// In block order.
    pub content: Vec<ContentBlock>,
}

/// One typed part of a message. The payload is normalized JSON text
/// (`content_json`); `type` is an open set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ContentBlock {
    /// Minted by the store when empty.
    pub id: String,
    /// One of the `BLOCK_*` constants, or any other type an app stores
    /// (it round-trips untouched). Decode with the `as_*` methods.
    pub r#type: String,
    /// Raw JSON payload text. Empty serializes as `null`.
    #[serde(rename = "content", with = "crate::json::raw")]
    pub content_json: String,
    /// When the block was written (unix ms); set by the store.
    #[serde(skip_serializing_if = "is_zero")]
    pub created_at: i64,
}

/// A `text` block.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TextPayload {
    /// Full wire (provider replay).
    #[serde(deserialize_with = "null_default")]
    pub text: String,
    /// UI-only; providers ignore.
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub display_text: String,
}

/// A `thinking` block; the signature is preserved for the Anthropic
/// round-trip. EstimatedTokens annotates REDACTED thinking (empty text +
/// signature) so the UI can still render "Thought ~N tokens".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThinkingPayload {
    /// The reasoning text; empty when redacted.
    #[serde(deserialize_with = "null_default")]
    pub thinking: String,
    /// The provider's signature, replayed to Anthropic as is.
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub signature: String,
    /// The token estimate of redacted thinking; 0 when the text is present.
    #[serde(skip_serializing_if = "is_zero", deserialize_with = "null_default")]
    pub estimated_tokens: i64,
}

/// A `tool_use` block. It carries BOTH an internal id and the provider's
/// tool-use id (the dual-ID trick that makes cross-provider replay
/// tractable).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolUsePayload {
    /// The internal id the recorder minted; the matching
    /// [`ToolResultPayload::tool_use_id`] holds it.
    #[serde(deserialize_with = "null_default")]
    pub id: String,
    /// The harness's own call id, which may repeat across provider runs.
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub provider_tool_use_id: String,
    /// The provider tool_use id of a parent Task when a multiplexed subagent
    /// made this call. Empty for top-level.
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub parent_tool_use_id: String,
    /// The raw tool name ([`crate::ToolStep::name`]).
    #[serde(deserialize_with = "null_default")]
    pub name: String,
    /// Raw JSON input. Empty is omitted.
    #[serde(skip_serializing_if = "String::is_empty", with = "crate::json::raw")]
    pub input: String,
}

/// A `tool_result` block. tool_use_id is the INTERNAL id it answers (the
/// one-result-per-call unique index keys on it).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolResultPayload {
    /// The [`ToolUsePayload::id`] this answers.
    #[serde(deserialize_with = "null_default")]
    pub tool_use_id: String,
    /// The tool output text.
    #[serde(deserialize_with = "null_default")]
    pub result: String,
    /// The tool failed or was refused.
    #[serde(skip_serializing_if = "is_false", deserialize_with = "null_default")]
    pub is_error: bool,
    /// The PROVIDER clipped this result for size.
    #[serde(skip_serializing_if = "is_false", deserialize_with = "null_default")]
    pub truncated: bool,
    /// Raw JSON arguments the provider only reported on completion, in
    /// transcripts recorded before saddler wrote them to the `tool_use`
    /// block. [`tool_calls`] and [`late_tool_inputs`] cover both. Empty is
    /// omitted.
    #[serde(skip_serializing_if = "String::is_empty", with = "crate::json::raw")]
    pub input: String,
    /// The output's images, which the compatible provider replays.
    // simplify: base64 in the row; move the bytes under the image root if
    // transcripts get too large to load.
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_default"
    )]
    pub images: Vec<crate::ToolImage>,
}

/// An `image` block for a user-pasted chat attachment. The bytes live on
/// disk under the app's data root; the block holds only the path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImagePayload {
    /// The attachment id its `⟦attachment:<id>⟧` marker names.
    #[serde(deserialize_with = "null_default")]
    pub id: String,
    /// The original file name, for display.
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub name: String,
    /// The MIME type (one of [`crate::attach::CHAT_IMAGE_MIME`]).
    #[serde(deserialize_with = "null_default")]
    pub mime: String,
    /// The file, relative to the app's data root (the compatible provider's
    /// `data_dir` when it replays history).
    #[serde(deserialize_with = "null_default")]
    pub path: String,
}

/// A `compact` block: the inline "compacted here" marker. It is UI only;
/// history rebuilds skip it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompactPayload {
    /// started | done.
    #[serde(deserialize_with = "null_default")]
    pub status: String,
    /// auto | manual.
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub trigger: String,
    /// Provider summary text when present.
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "null_default"
    )]
    pub summary: String,
    /// Tokens before compact, when reported.
    #[serde(
        rename = "preTokens",
        skip_serializing_if = "is_zero",
        deserialize_with = "null_default"
    )]
    pub pre_tokens: i64,
}

/// A `fallback` block: a model declined and another continued the turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FallbackPayload {
    /// Requested / declining model id.
    #[serde(deserialize_with = "null_default")]
    pub from: String,
    /// Model that continued.
    #[serde(deserialize_with = "null_default")]
    pub to: String,
}

fn block<T: Serialize>(typ: &str, payload: &T) -> ContentBlock {
    ContentBlock {
        r#type: typ.to_owned(),
        // The payloads are plain structs; marshal cannot fail in practice.
        content_json: serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_owned()),
        ..Default::default()
    }
}

impl ContentBlock {
    /// A normalized text block.
    pub fn text(text: &str) -> Self {
        Self::text_display(text, "")
    }

    /// A text block with optional UI-only display_text. Providers and session
    /// rebuild read Text; the chat flatten uses DisplayText when set.
    pub fn text_display(text: &str, display: &str) -> Self {
        block(
            BLOCK_TEXT,
            &TextPayload {
                text: text.to_owned(),
                display_text: display.to_owned(),
            },
        )
    }

    /// A thinking block. tokens is the running estimate for redacted thinking
    /// (0 when the text itself is present).
    pub fn thinking(thinking: &str, signature: &str, tokens: i64) -> Self {
        block(
            BLOCK_THINKING,
            &ThinkingPayload {
                thinking: thinking.to_owned(),
                signature: signature.to_owned(),
                estimated_tokens: tokens,
            },
        )
    }

    /// A tool_use block. `input` is raw JSON text.
    pub fn tool_use(internal_id: &str, provider_id: &str, name: &str, input: &str) -> Self {
        Self::tool_use_nested(internal_id, provider_id, "", name, input)
    }

    /// [`ContentBlock::tool_use`] with an optional parent Task provider id.
    pub fn tool_use_nested(
        internal_id: &str,
        provider_id: &str,
        parent_provider_id: &str,
        name: &str,
        input: &str,
    ) -> Self {
        block(
            BLOCK_TOOL_USE,
            &ToolUsePayload {
                id: internal_id.to_owned(),
                provider_tool_use_id: provider_id.to_owned(),
                parent_tool_use_id: parent_provider_id.to_owned(),
                name: name.to_owned(),
                input: input.to_owned(),
            },
        )
    }

    /// A tool_result block answering the internal tool_use id.
    pub fn tool_result(internal_id: &str, result: &str, is_error: bool) -> Self {
        Self::truncated_tool_result(internal_id, result, is_error, false)
    }

    /// [`ContentBlock::tool_result`] for a result the provider clipped.
    pub fn truncated_tool_result(
        internal_id: &str,
        result: &str,
        is_error: bool,
        truncated: bool,
    ) -> Self {
        block(
            BLOCK_TOOL_RESULT,
            &ToolResultPayload {
                tool_use_id: internal_id.to_owned(),
                result: result.to_owned(),
                is_error,
                truncated,
                ..Default::default()
            },
        )
    }

    /// A block of any type from a serializable payload.
    pub fn from_payload<T: Serialize>(typ: &str, payload: &T) -> Self {
        block(typ, payload)
    }

    /// An image block for a chat attachment.
    pub fn image(id: &str, name: &str, mime: &str, path: &str) -> Self {
        block(
            BLOCK_IMAGE,
            &ImagePayload {
                id: id.to_owned(),
                name: name.to_owned(),
                mime: mime.to_owned(),
                path: path.to_owned(),
            },
        )
    }

    /// A compact block.
    pub fn compact(status: &str, trigger: &str, summary: &str, pre_tokens: i64) -> Self {
        block(
            BLOCK_COMPACT,
            &CompactPayload {
                status: status.to_owned(),
                trigger: trigger.to_owned(),
                summary: summary.to_owned(),
                pre_tokens,
            },
        )
    }

    /// A model-fallback block.
    pub fn fallback(from: &str, to: &str) -> Self {
        block(
            BLOCK_FALLBACK,
            &FallbackPayload {
                from: from.to_owned(),
                to: to.to_owned(),
            },
        )
    }

    /// Stores an unknown/opaque block type verbatim so it round-trips.
    pub fn raw(typ: &str, payload: &str) -> Self {
        Self {
            r#type: typ.to_owned(),
            content_json: payload.to_owned(),
            ..Default::default()
        }
    }

    fn decode<T: DeserializeOwned + Default>(&self, typ: &str) -> Option<T> {
        if self.r#type != typ {
            return None;
        }
        decode_doc(&self.content_json)
    }

    /// The text payload; `None` for other types or an undecodable payload.
    pub fn as_text(&self) -> Option<TextPayload> {
        self.decode(BLOCK_TEXT)
    }

    /// The thinking payload; `None` for other types or an undecodable
    /// payload.
    pub fn as_thinking(&self) -> Option<ThinkingPayload> {
        self.decode(BLOCK_THINKING)
    }

    /// The tool_use payload; `None` for other types or an undecodable
    /// payload.
    pub fn as_tool_use(&self) -> Option<ToolUsePayload> {
        self.decode(BLOCK_TOOL_USE)
    }

    /// The tool_result payload; `None` for other types or an undecodable
    /// payload.
    pub fn as_tool_result(&self) -> Option<ToolResultPayload> {
        self.decode(BLOCK_TOOL_RESULT)
    }

    /// The image payload; `None` for other types or an undecodable payload.
    pub fn as_image(&self) -> Option<ImagePayload> {
        self.decode(BLOCK_IMAGE)
    }

    /// The compact payload; `None` for other types or an undecodable
    /// payload.
    pub fn as_compact(&self) -> Option<CompactPayload> {
        self.decode(BLOCK_COMPACT)
    }

    /// The fallback payload; `None` for other types or an undecodable
    /// payload.
    pub fn as_fallback(&self) -> Option<FallbackPayload> {
        self.decode(BLOCK_FALLBACK)
    }

    /// The provider tool-use id of the Agent/Task call this block belongs
    /// to. Empty means the block is from the parent agent.
    pub fn parent_tool_use_id(&self) -> String {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Head {
            #[serde(deserialize_with = "null_default")]
            parent_tool_use_id: String,
        }
        decode_doc::<Head>(&self.content_json)
            .map(|h| h.parent_tool_use_id.trim().to_owned())
            .unwrap_or_default()
    }

    /// Stamps parent_tool_use_id onto the payload so nested subagent output
    /// can be reconstructed without a schema migration. The payload
    /// is re-encoded with sorted keys. Blank parents and payloads that are
    /// not JSON objects are left unchanged.
    #[must_use]
    pub fn with_parent(self, parent: &str) -> Self {
        let parent = parent.trim();
        if parent.is_empty() {
            return self;
        }
        match serde_json::to_string(parent) {
            Ok(p) => self.with_field("parent_tool_use_id", p),
            Err(_) => self,
        }
    }

    /// Replaces a `tool_use` block's arguments with `input` (raw JSON text),
    /// re-encoding the payload with sorted keys. Other block types and
    /// invalid JSON leave the block unchanged.
    #[must_use]
    pub fn with_tool_input(self, input: &str) -> Self {
        if self.r#type != BLOCK_TOOL_USE {
            return self;
        }
        self.with_field("input", input.to_owned())
    }

    fn with_field(mut self, key: &str, raw: String) -> Self {
        let Ok(mut m) = serde_json::from_str::<BTreeMap<String, Box<RawValue>>>(&self.content_json)
        else {
            return self;
        };
        let Ok(v) = RawValue::from_string(raw) else {
            return self;
        };
        m.insert(key.to_owned(), v);
        if let Ok(raw) = serde_json::to_string(&m) {
            self.content_json = raw;
        }
        self
    }
}

/// Whether raw tool arguments hold nothing (blank or `{}`).
pub fn blank_input(input: &str) -> bool {
    matches!(input.trim(), "" | "{}")
}

/// One tool call of a transcript with its result ([`tool_calls`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolCall {
    /// The `tool_use` payload, its `input` being the final arguments.
    pub call: ToolUsePayload,
    /// The answer; `None` while the call runs or when the turn stopped first.
    pub result: Option<ToolResultPayload>,
}

/// Every tool call in `msgs`, in order, paired with its result and final
/// arguments. A result sits in a later message than its call, so pass the
/// whole transcript.
pub fn tool_calls(msgs: &[Message]) -> Vec<ToolCall> {
    let blocks = || msgs.iter().flat_map(|m| &m.content);
    let mut results: HashMap<String, ToolResultPayload> = blocks()
        .filter_map(ContentBlock::as_tool_result)
        .map(|r| (r.tool_use_id.clone(), r))
        .collect();
    blocks()
        .filter_map(ContentBlock::as_tool_use)
        .map(|mut call| {
            let result = results.remove(&call.id);
            if let Some(r) = &result
                && blank_input(&call.input)
                && !blank_input(&r.input)
            {
                call.input.clone_from(&r.input);
            }
            ToolCall { call, result }
        })
        .collect()
}

/// Internal tool-use id → the arguments stored on the call's result
/// ([`ToolResultPayload::input`]), for readers that walk blocks themselves.
pub fn late_tool_inputs(msgs: &[Message]) -> HashMap<String, String> {
    msgs.iter()
        .flat_map(|m| &m.content)
        .filter_map(ContentBlock::as_tool_result)
        .filter(|r| !blank_input(&r.input))
        .map(|r| (r.tool_use_id, r.input))
        .collect()
}

/// Decodes a struct: a JSON `null` document decodes to the zero value instead
/// of failing.
fn decode_doc<T: DeserializeOwned + Default>(raw: &str) -> Option<T> {
    if raw.trim() == "null" {
        return Some(T::default());
    }
    serde_json::from_str(raw).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_block_round_trips() {
        let b = ContentBlock::raw("widget", r#"{"x":[1,2]}"#);
        let json = serde_json::to_string(&b).unwrap();
        assert_eq!(serde_json::from_str::<ContentBlock>(&json).unwrap(), b);
        assert!(b.as_text().is_none());
    }

    #[test]
    fn typed_payloads() {
        let b = ContentBlock::tool_use("i1", "p1", "Bash", r#"{"command":"ls"}"#).with_parent("t0");
        let p = b.as_tool_use().unwrap();
        assert_eq!((p.id.as_str(), p.name.as_str()), ("i1", "Bash"));
        assert_eq!(b.parent_tool_use_id(), "t0");
        assert_eq!(ContentBlock::text("hi").as_text().unwrap().text, "hi");
    }

    #[test]
    fn tool_input_is_replaced_in_place() {
        let b =
            ContentBlock::tool_use_nested("i1", "p1", "t0", "q", "").with_tool_input("{\"a\":1}");
        let p = b.as_tool_use().unwrap();
        assert_eq!((p.id.as_str(), p.input.as_str()), ("i1", "{\"a\":1}"));
        assert_eq!(p.parent_tool_use_id, "t0");
        assert_eq!(b.clone().with_tool_input("not json"), b);
        let text = ContentBlock::text("hi");
        assert_eq!(text.clone().with_tool_input("{}"), text);
    }

    #[test]
    fn calls_pair_with_results_and_late_arguments() {
        let late = ContentBlock::from_payload(
            BLOCK_TOOL_RESULT,
            &ToolResultPayload {
                tool_use_id: "a".into(),
                result: "ok".into(),
                input: r#"{"q":1}"#.into(),
                ..Default::default()
            },
        );
        let msg = |content| Message {
            content,
            ..Default::default()
        };
        let msgs = [
            msg(vec![
                ContentBlock::tool_use("a", "", "q", "{}"),
                ContentBlock::tool_use("b", "", "Bash", r#"{"command":"ls"}"#),
            ]),
            msg(vec![late]),
        ];
        let calls = tool_calls(&msgs);
        assert_eq!(calls[0].call.input, r#"{"q":1}"#);
        assert_eq!(calls[0].result.as_ref().unwrap().result, "ok");
        assert_eq!(calls[1].call.input, r#"{"command":"ls"}"#);
        assert!(calls[1].result.is_none(), "still running");
        assert_eq!(late_tool_inputs(&msgs)["a"], r#"{"q":1}"#);
    }
}
