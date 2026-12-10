//! App-server wire types. Field order and `omitempty` keep requests in the
//! app-server's expected shape.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;

fn is_false(b: &bool) -> bool {
    !*b
}

/// A durable Codex conversation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Thread {
    /// The thread id; store it as the resume handle.
    pub id: String,
    /// The thread's working directory.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cwd: String,
}

/// One unit of agent work.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Turn {
    /// The turn id (for `turn/interrupt`).
    pub id: String,
    /// `inProgress`, `completed`, `interrupted` or `failed`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub status: String,
}

/// The cumulative or last-request footprint from
/// `thread/tokenUsage/updated`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TokenUsage {
    /// All tokens counted.
    pub total_tokens: i64,
    /// Prompt tokens, cached ones included (OpenAI-style).
    pub input_tokens: i64,
    /// Prompt tokens served from cache.
    pub cached_input_tokens: i64,
    /// Prompt tokens written to cache.
    pub cache_write_input_tokens: i64,
    /// Generated tokens, reasoning included.
    pub output_tokens: i64,
    /// Generated reasoning tokens.
    pub reasoning_output_tokens: i64,
}

/// One `model/list` entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Model {
    /// The catalog id.
    pub id: String,
    /// The model id `thread/start` and `turn/start` take.
    pub model: String,
    /// The picker label.
    pub display_name: String,
    /// A one-line description.
    pub description: String,
    /// Not shown in Codex's own picker.
    pub hidden: bool,
    /// Codex's default model.
    pub is_default: bool,
    /// The effort used when none is set.
    pub default_reasoning_effort: String,
    /// The effort levels the model accepts.
    #[serde(rename = "supportedReasoningEfforts")]
    pub supported_reasoning_effort: Vec<ReasoningEffort>,
    /// Input kinds (`text`, `image`).
    pub input_modalities: Vec<String>,
    /// Extra speed tiers (legacy `fast`).
    pub additional_speed_tiers: Vec<String>,
    /// Speed / priority tiers.
    pub service_tiers: Vec<ServiceTier>,
    /// The tier used when none is set.
    pub default_service_tier: String,
}

/// One selectable effort level on a model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ReasoningEffort {
    /// The `effort` value.
    pub reasoning_effort: String,
    /// A one-line description.
    pub description: String,
}

/// One speed / priority tier from `model/list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServiceTier {
    /// The `serviceTier` value.
    pub id: String,
    /// The picker label.
    pub name: String,
    /// A one-line description.
    pub description: String,
}

/// The `account/read` account.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Account {
    /// `chatgpt` or `apiKey`.
    #[serde(rename = "type")]
    pub typ: String,
    /// The ChatGPT account email.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub email: String,
    /// The ChatGPT plan key ([`format_plan`]).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub plan_type: String,
}

/// The `account/read` result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AccountReadResult {
    /// The signed-in account; `None` when signed out.
    pub account: Option<Account>,
    /// The server needs an OpenAI login (or key) before turns.
    pub requires_openai_auth: bool,
}

/// The managed ChatGPT browser login returned by `account/login/start`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LoginStartResult {
    /// Pass to `account/login/cancel`; matches the completion notification.
    pub login_id: String,
    /// The URL to open in the browser.
    pub auth_url: String,
}

/// The `account/login/completed` notification.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LoginCompleted {
    /// The sign-in it completes.
    pub login_id: String,
    /// Whether the sign-in succeeded.
    pub success: bool,
    /// Why it failed.
    pub error: String,
}

/// `thread/start` params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadStartParams {
    /// The model id; empty = Codex's default.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// The thread's working directory.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    /// `never`, `on-request`, `on-failure` or `untrusted`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub approval_policy: String,
    /// `read-only`, `workspace-write` or `danger-full-access`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub sandbox: String,
    /// Instructions added to Codex's own system prompt.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub developer_instructions: String,
    /// Replaces Codex's own system prompt.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub base_instructions: String,
    /// The client name Codex records for the thread.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub service_name: String,
    /// `Some(true)`: the thread is not persisted (probes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ephemeral: Option<bool>,
}

/// One `turn/start` / `turn/steer` input item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UserInput {
    /// `text`, `image` (url) or `localImage` (path).
    #[serde(rename = "type")]
    pub typ: String,
    /// The text of a `text` item.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// The image URL of an `image` item.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// The file of a `localImage` item.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub path: String,
}

impl UserInput {
    /// A `text` item.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            typ: "text".into(),
            text: text.into(),
            ..Default::default()
        }
    }

    /// An `image` item carrying the bytes as a `data:` URL.
    pub fn image_data(mime: &str, base64: &str) -> Self {
        Self {
            typ: "image".into(),
            url: format!("data:{mime};base64,{base64}"),
            ..Default::default()
        }
    }
}

/// The turn's sandbox override. `network_access` is omitted when false so
/// the default (blocked) stays off the wire unless the app opts in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxPolicy {
    /// `readOnly`, `workspaceWrite` or `dangerFullAccess`.
    #[serde(rename = "type")]
    pub typ: String,
    /// Allow network access under `workspaceWrite`.
    #[serde(skip_serializing_if = "is_false")]
    pub network_access: bool,
}

/// `turn/start` params.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnStartParams {
    /// The thread to run in.
    pub thread_id: String,
    /// The user message.
    pub input: Vec<UserInput>,
    /// Overrides the thread's model for this turn.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// Overrides the thread's working directory.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    /// Overrides the thread's approval policy.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub approval_policy: String,
    /// Overrides the thread's sandbox.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_policy: Option<SandboxPolicy>,
    /// Reasoning effort.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub effort: String,
    /// Speed / priority tier.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub service_tier: String,
    /// Collaboration mode (`plan`), passed through raw.
    #[serde(rename = "collaborationMode", skip_serializing_if = "Option::is_none")]
    pub collaboration: Option<Box<RawValue>>,
    /// Constrains the turn's final agent message to this JSON Schema.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
}

/// `turn/steer` params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnSteerParams {
    /// The thread whose running turn receives the input.
    pub thread_id: String,
    /// The running turn; Codex refuses a steer for any other.
    pub expected_turn_id: String,
    /// The steer message.
    pub input: Vec<UserInput>,
}

/// `turn/interrupt` params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnInterruptParams {
    /// The thread.
    pub thread_id: String,
    /// The running turn to stop.
    pub turn_id: String,
}

/// Maps Codex `planType` / ChatGPT `plan_type` keys to the CLI's display
/// names; unknown keys pass through trimmed.
pub fn format_plan(raw: &str) -> String {
    match raw.trim().to_lowercase().as_str() {
        "" => "",
        "free" => "Free",
        "go" => "Go",
        "plus" => "Plus",
        "pro" => "Pro",
        "prolite" => "Pro Lite",
        "team" => "Team",
        "self_serve_business_prolite" => "Self Serve Business ProLite",
        "self_serve_business_usage_based" => "Self Serve Business Usage Based",
        "business" => "Business",
        "ent26" | "enterprise" | "hc" => "Enterprise",
        "enterprise_cbp_automation" => "Enterprise (Automation)",
        "enterprise_cbp_usage_based" => "Enterprise CBP Usage Based",
        "education" | "edu" => "Edu",
        "edu_plus" => "Edu Plus",
        "edu_pro" => "Edu Pro",
        _ => return raw.trim().to_owned(),
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans() {
        for (input, want) in [
            ("", ""),
            ("  ", ""),
            ("free", "Free"),
            ("go", "Go"),
            ("plus", "Plus"),
            ("pro", "Pro"),
            ("PRO", "Pro"),
            ("prolite", "Pro Lite"),
            ("team", "Team"),
            ("self_serve_business_prolite", "Self Serve Business ProLite"),
            (
                "self_serve_business_usage_based",
                "Self Serve Business Usage Based",
            ),
            ("business", "Business"),
            ("ent26", "Enterprise"),
            ("enterprise", "Enterprise"),
            ("hc", "Enterprise"),
            ("enterprise_cbp_automation", "Enterprise (Automation)"),
            ("enterprise_cbp_usage_based", "Enterprise CBP Usage Based"),
            ("edu", "Edu"),
            ("education", "Edu"),
            ("edu_plus", "Edu Plus"),
            ("edu_pro", "Edu Pro"),
            ("mystery_plan", "mystery_plan"),
        ] {
            assert_eq!(format_plan(input), want, "{input:?}");
        }
    }

    #[test]
    fn params_encode_like_go() {
        let p = TurnStartParams {
            thread_id: "t".into(),
            input: vec![UserInput::text("hi")],
            sandbox_policy: Some(SandboxPolicy {
                typ: "workspaceWrite".into(),
                network_access: false,
            }),
            effort: "high".into(),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&p).unwrap(),
            r#"{"threadId":"t","input":[{"type":"text","text":"hi"}],"sandboxPolicy":{"type":"workspaceWrite"},"effort":"high"}"#
        );
        let s = ThreadStartParams {
            model: "m".into(),
            service_name: "saddler".into(),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&s).unwrap(),
            r#"{"model":"m","serviceName":"saddler"}"#
        );
    }
}
