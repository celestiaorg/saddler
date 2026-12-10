//! Request, tool, input, usage and event types for `POST /v1/responses`.

use serde::Serialize;
use serde_json::{Map, Value};

/// The JSON body for `POST /v1/responses`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Request {
    /// The model id.
    pub model: String,
    /// The system prompt; empty is omitted.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub instructions: String,
    /// The conversation so far plus this turn's user message.
    pub input: Vec<InputItem>,
    /// Function tools the model may call.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Tool>,
    /// `auto`, `none` or `required`; empty is omitted.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tool_choice: String,
    /// Ask for server-sent events.
    #[serde(skip_serializing_if = "is_false")]
    pub stream: bool,
    /// Let the server keep the response (always false: history is rebuilt).
    pub store: bool,
    /// Allow several calls in one round.
    #[serde(skip_serializing_if = "is_false")]
    pub parallel_tool_calls: bool,
    /// Caps generated tokens; 0 is omitted.
    #[serde(skip_serializing_if = "is_zero")]
    pub max_output_tokens: i64,
    /// Sampling temperature; `None` is omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Reasoning settings, from flags.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Reasoning>,
    /// Text settings (verbosity), from flags.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<TextConfig>,
}

/// The Responses reasoning configuration object.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Reasoning {
    /// `none` … `xhigh`; empty is omitted.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub effort: String,
    /// `auto`, `concise` or `detailed`; empty is omitted.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub summary: String,
}

/// The Responses text configuration object.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TextConfig {
    /// `low`, `medium` or `high`; empty is omitted.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub verbosity: String,
}

/// A function tool advertised to the model.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Tool {
    /// Always `function`.
    pub r#type: String,
    /// The tool name the model calls.
    pub name: String,
    /// What the tool does, for the model.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// The JSON schema; `None` is omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Value>,
}

/// One Responses input item (message, function_call, or output).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct InputItem {
    /// `message`, `function_call` or `function_call_output`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub r#type: String,
    /// `user` or `assistant` (messages only).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub role: String,
    /// The message parts (messages only).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<InputContent>,
    /// Pairs a `function_call` with its `function_call_output`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub call_id: String,
    /// The function name (`function_call` only).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// The arguments JSON (`function_call` only).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub arguments: String,
    /// `None` omits the key. `Some("")` stays: `function_call_output` requires
    /// `output` even when the tool returned nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// The output item id, when replaying one the server minted.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// A server output item replayed verbatim (encrypted reasoning
    /// included), which the stateless ChatGPT route needs on the next tool
    /// round. The other fields stay empty.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub raw: Option<Map<String, Value>>,
}

/// One part of a message item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct InputContent {
    /// `input_text`, `output_text` or `input_image`.
    pub r#type: String,
    /// The text of a text part.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// A `data:` URL of an image part.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub image_url: String,
}

/// One completed function_call output item from the model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FunctionCall {
    /// The output item id.
    pub id: String,
    /// Pairs the call with its output.
    pub call_id: String,
    /// The function name.
    pub name: String,
    /// The arguments JSON.
    pub arguments: String,
}

/// Token accounting from a completed response.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// Prompt tokens.
    pub input_tokens: i64,
    /// Generated tokens.
    pub output_tokens: i64,
    /// Prompt tokens served from cache.
    pub cache_read_tokens: i64,
    /// All tokens.
    pub total_tokens: i64,
}

/// One parsed stream (or final JSON) event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Event {
    /// The event type (`response.output_text.delta`,
    /// `response.output_item.done`, `response.completed`, `error`, ...).
    pub r#type: String,
    /// The response id, once known.
    pub response_id: String,
    /// Streamed text.
    pub delta: String,
    /// The output item the delta belongs to.
    pub item_id: String,
    /// A completed function call.
    pub call: Option<FunctionCall>,
    /// Token accounting, on completion.
    pub usage: Option<Usage>,
    /// The response status on completion (`completed`, `incomplete`, `failed`).
    pub status: String,
    /// Why an `incomplete` response stopped (`max_output_tokens`,
    /// `content_filter`); empty when the server did not say.
    pub incomplete_reason: String,
    /// Why the response failed.
    pub error_message: String,
    /// The final text of a non-streamed response.
    pub output_text: String,
    /// Output items to replay: the `response.output_item.done` item, or a
    /// terminal response's whole output.
    pub output: Vec<Value>,
}

/// A function tool descriptor; a missing schema becomes an empty object
/// schema.
pub fn function_tool(name: &str, description: &str, schema: Option<Value>) -> Tool {
    let schema = schema
        .filter(|s| !s.is_null())
        .unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}}));
    Tool {
        r#type: "function".into(),
        name: name.into(),
        description: description.into(),
        parameters: Some(schema),
    }
}

/// A user message with plain text.
pub fn user_text(text: &str) -> InputItem {
    InputItem {
        role: "user".into(),
        content: vec![InputContent {
            r#type: "input_text".into(),
            text: text.into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// An assistant message with output text.
pub fn assistant_text(text: &str) -> InputItem {
    InputItem {
        role: "assistant".into(),
        content: vec![InputContent {
            r#type: "output_text".into(),
            text: text.into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// A prior model function_call to replay in input.
pub fn function_call_item(call_id: &str, name: &str, arguments: &str) -> InputItem {
    InputItem {
        r#type: "function_call".into(),
        call_id: call_id.into(),
        name: name.into(),
        arguments: arguments.into(),
        ..Default::default()
    }
}

/// The tool result for a prior function_call.
pub fn function_output_item(call_id: &str, output: &str) -> InputItem {
    InputItem {
        r#type: "function_call_output".into(),
        call_id: call_id.into(),
        output: Some(output.to_owned()),
        ..Default::default()
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}
