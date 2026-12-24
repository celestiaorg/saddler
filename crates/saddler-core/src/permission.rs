//! Permission prompts: the request/decision types, the mode, and the
//! human-facing prompt text shared by every provider that asks (Claude's
//! prompt tool, Codex approvals, ACP permission requests).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The MCP tool Claude Code calls to ask permission under
/// [`PermissionMode::Ask`], on the host MCP server named `server`. Claude
/// invokes it itself, so it never appears in a turn's allowlist.
pub fn prompt_tool(server: &str) -> String {
    format!("mcp__{server}__{PROMPT_TOOL_NAME}")
}

/// The bare name of the permission prompt tool on the host MCP server.
pub const PROMPT_TOOL_NAME: &str = "permission_request";

/// The bare tool names a turn's allowlist
/// ([`crate::TurnRequest::allowed_tools`]) grants on the MCP server `server`:
/// its `mcp__<server>__<tool>` entries. `None` is unrestricted: no allowlist,
/// or one that grants the whole server ([`allows_server`]); `Some` is always a
/// (possibly empty) restriction. Every harness gates the host server's tools
/// with this one rule.
pub fn server_tools(server: &str, allowed_tools: Option<&[String]>) -> Option<BTreeSet<String>> {
    let prefix = format!("mcp__{server}__");
    allowed_tools
        .filter(|a| !allows_server(a, server))
        .map(|a| {
            a.iter()
                .filter_map(|t| t.strip_prefix(&prefix))
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
                .collect()
        })
}

/// Whether the allowlist grants every tool of the MCP server `server`
/// (`mcp__<server>` or `mcp__<server>__*`).
pub fn allows_server(allowed: &[String], server: &str) -> bool {
    allowed.iter().any(|a| {
        a.strip_prefix("mcp__")
            .and_then(|a| a.strip_prefix(server))
            .is_some_and(|rest| matches!(rest, "" | "__*"))
    })
}

/// How tool permission prompts are handled for a turn. Defaults to `Deny`
/// (fail closed).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionMode {
    /// Run every tool without asking.
    Bypass,
    /// Ask the human through the provider's permission route.
    Ask,
    /// Refuse anything not pre-approved.
    #[default]
    Deny,
}

impl PermissionMode {
    /// The Claude Code `--permission-mode` value.
    pub fn claude_flag(self) -> &'static str {
        match self {
            Self::Bypass => "bypassPermissions",
            Self::Ask => "default",
            Self::Deny => "dontAsk",
        }
    }
}

/// One live "may I run this tool?" question.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PermissionRequest {
    /// The harness's id for the request or tool call; may be empty.
    pub id: String,
    /// The tool being requested, e.g. "Bash" or "Write".
    pub tool: String,
    /// The tool's arguments as raw JSON.
    pub input: String,
    /// A one-line human rendering of tool + input ([`summary`]).
    pub summary: String,
}

/// The human's answer to a [`PermissionRequest`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PermissionDecision {
    /// A denial carries `reason` back to the model so it can adapt.
    pub allow: bool,
    /// Why the human refused (shown to the model); ignored on an allow.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// On an allow, ask the harness not to ask again: Codex accepts for the
    /// session (`acceptForSession`), ACP picks the agent's `allow_always`
    /// option. Claude's prompt tool ignores it.
    #[serde(skip_serializing_if = "crate::json::is_false")]
    pub remember: bool,
}

/// The human-facing tool name: `mcp__server__tool` names become a spaced
/// tool segment, everything else (Bash, Write) stays as is.
pub fn tool_label(tool: &str) -> String {
    let tool = tool.trim();
    if tool.is_empty() {
        return String::new();
    }
    if tool.starts_with("mcp__") {
        return humanize_snake(tool.rsplit("__").next().unwrap_or_default());
    }
    tool.to_owned()
}

fn humanize_snake(s: &str) -> String {
    let s = s.replace('_', " ");
    let s = s.trim();
    let mut c = s.chars();
    match c.next() {
        Some(f) if f.is_ascii_lowercase() => format!("{}{}", f.to_ascii_uppercase(), c.as_str()),
        _ => s.to_owned(),
    }
}

/// One line per tool call: the label plus the field that tells the human
/// what will happen, so the yes/no is informed without expanding anything.
pub fn summary(tool: &str, input: &str) -> String {
    summary_labeled(&tool_label(tool), input)
}

/// [`summary`] under the app's own label for the tool
/// ([`crate::HostMcp::tool_label`]).
pub fn summary_labeled(label: &str, input: &str) -> String {
    let label = label.to_owned();
    let fields = match serde_json::from_str::<Value>(input) {
        Ok(Value::Object(m)) if !m.is_empty() => m,
        _ => return label,
    };
    for k in [
        "command",
        "file_path",
        "path",
        "url",
        "pattern",
        "query",
        "status",
        "summary",
        "message",
        "finding_id",
        "name",
        "role",
        "instruction",
        "step_id",
        "plan",
        "title",
    ] {
        if let Some(Value::String(s)) = fields.get(k)
            && !s.trim().is_empty()
        {
            return format!("{label}: {}", truncate_line(s, 160));
        }
    }
    let mut keys: Vec<&str> = fields.keys().map(String::as_str).collect();
    keys.sort_unstable();
    format!("{label} ({})", keys.join(", "))
}

fn truncate_line(s: &str, max: usize) -> String {
    let mut s = s.trim().to_owned();
    if let Some(i) = s.find('\n') {
        s.truncate(i);
        s.push_str(" …");
    }
    if s.len() > max {
        return format!("{}…", &s[..s.floor_char_boundary(max)]);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_tools_scopes() {
        let allowed = [
            "Read",
            "mcp__app__list_findings",
            "mcp__app__list_skills",
            "mcp__other__done",
        ]
        .map(String::from);
        assert_eq!(
            server_tools("app", Some(&allowed)),
            Some(BTreeSet::from([
                "list_findings".into(),
                "list_skills".into()
            ]))
        );
        assert_eq!(server_tools("app", None), None);
        assert_eq!(
            server_tools("app", Some(&["Read".into(), "mcp__app__".into()])),
            Some(BTreeSet::new()),
            "no mcp__app__ names: scope to nothing, not unrestricted"
        );
        for whole in ["mcp__app", "mcp__app__*"] {
            let allowed = [whole.to_owned()];
            assert_eq!(server_tools("app", Some(&allowed)), None, "{whole}");
            assert_eq!(
                server_tools("apps", Some(&allowed)),
                Some(BTreeSet::new()),
                "{whole}"
            );
        }
    }

    #[test]
    fn labels() {
        for (tool, want) in [
            ("Bash", "Bash"),
            ("mcp__app__list_findings", "List findings"),
            ("mcp__app__unknown_widget", "Unknown widget"),
            ("mcp__other__do_thing", "Do thing"),
            ("  ", ""),
        ] {
            assert_eq!(tool_label(tool), want, "{tool}");
        }
    }

    #[test]
    fn summary_shows_the_deciding_detail() {
        for (tool, input, want) in [
            (
                "Bash",
                r#"{"command":"rm -rf build","description":"clean"}"#,
                "Bash: rm -rf build",
            ),
            (
                "Write",
                r#"{"file_path":"/tmp/x.go","content":"package x"}"#,
                "Write: /tmp/x.go",
            ),
            (
                "WebFetch",
                r#"{"url":"https://example.com"}"#,
                "WebFetch: https://example.com",
            ),
            ("Weird", r#"{"zeta":1,"alpha":2}"#, "Weird (alpha, zeta)"),
            ("Broken", "not json", "Broken"),
            ("Empty", "{}", "Empty"),
            (
                "mcp__app__list_findings",
                r#"{"status":"open"}"#,
                "List findings: open",
            ),
        ] {
            assert_eq!(summary(tool, input), want, "{tool} {input}");
        }
        let got = summary("Bash", r#"{"command":"line one\nline two"}"#);
        assert_eq!(got, "Bash: line one …");
    }

    #[test]
    fn summary_caps_long_values() {
        let got = summary("Bash", &format!(r#"{{"command":"{}"}}"#, "x".repeat(200)));
        assert_eq!(got, format!("Bash: {}…", "x".repeat(160)));
    }
}
