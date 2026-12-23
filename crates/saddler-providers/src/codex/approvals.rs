//! App-server approval requests routed to the human.
//!
//! With permissions not bypassed the thread runs `approval_policy =
//! on-request`, and sandbox exceptions arrive as server requests
//! (`item/commandExecution/requestApproval`,
//! `item/fileChange/requestApproval`, `item/permissions/requestApproval`,
//! legacy `execCommandApproval` / `applyPatchApproval`). They become the
//! same permission cards as Claude's prompt tool. `Deny` declines
//! without asking, and so does `Ask` with nobody to ask.
//!
//! MCP elicitations, which are also how Codex asks before an MCP tool runs,
//! are accepted for the app's own server; the other servers' go to the human
//! ([`elicitation`]).

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use saddler_core::permission::summary;
use saddler_core::{PermissionAsker, PermissionDecision, PermissionMode, PermissionRequest};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::codex::rpc::sort_keys;
use crate::codex::server::auto_approve;

/// `fileChange` items by id from `item/started`: approval requests carry only
/// the item id, the patch lives on the item.
pub type FileItems = Arc<Mutex<HashMap<String, String>>>;

/// `never` for bypass and deny, `on-request` for ask.
pub fn approval_policy(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Bypass | PermissionMode::Deny => "never",
        PermissionMode::Ask => "on-request",
    }
}

/// The permission-card tool for an approval method; `None` for requests the
/// human never sees.
pub fn approval_tool(method: &str) -> Option<&'static str> {
    match method {
        "item/commandExecution/requestApproval"
        | "commandExecution/requestApproval"
        | "execCommandApproval" => Some("Bash"),
        "item/fileChange/requestApproval" | "fileChange/requestApproval" | "applyPatchApproval" => {
            Some("Edit")
        }
        "item/permissions/requestApproval" => Some("Permissions"),
        _ => None,
    }
}

/// The app-server answer for a decision.
pub fn approval_response(method: &str, d: &PermissionDecision, params: &str) -> Value {
    if method == "item/permissions/requestApproval" {
        if !d.allow {
            return json!({"permissions": {}});
        }
        let scope = if d.remember { "session" } else { "turn" };
        let perms = serde_json::from_str::<Value>(params)
            .ok()
            .and_then(|v| v.get("permissions").cloned())
            .map_or_else(|| json!({}), sort_keys);
        return json!({"permissions": perms, "scope": scope});
    }
    if method == "execCommandApproval" {
        return json!({"decision": if d.allow { "approved" } else { "denied" }});
    }
    let decision = match (d.allow, d.remember) {
        (false, _) => "decline",
        (true, false) => "accept",
        (true, true) => "acceptForSession",
    };
    json!({"decision": decision})
}

/// Answers one server request for a turn.
pub async fn handle(
    method: &str,
    params: &str,
    mode: PermissionMode,
    asker: Option<&Arc<dyn PermissionAsker>>,
    cancel: &CancellationToken,
    file_items: &FileItems,
) -> Value {
    let Some(tool) = approval_tool(method) else {
        return auto_approve(method, params).unwrap_or_default();
    };
    let Some(asker) = asker.filter(|_| mode != PermissionMode::Deny) else {
        return approval_response(method, &PermissionDecision::default(), params);
    };
    let input = enrich_params(method, params, file_items);
    let req = PermissionRequest {
        tool: tool.into(),
        summary: summary(tool, &input),
        input,
        ..Default::default()
    };
    approval_response(method, &ask(asker, req, cancel).await, params)
}

async fn ask(
    asker: &Arc<dyn PermissionAsker>,
    req: PermissionRequest,
    cancel: &CancellationToken,
) -> PermissionDecision {
    tokio::select! {
        d = asker.ask(req) => d.unwrap_or_default(),
        _ = cancel.cancelled() => PermissionDecision::default(),
    }
}

/// What a turn allows of its MCP servers.
#[derive(Debug, Clone, Default)]
pub struct McpRules {
    /// The app's own server, always accepted.
    pub host: String,
    /// [`saddler_core::TurnRequest::allowed_tools`].
    pub allowed: Vec<String>,
    /// [`saddler_core::TurnRequest::permission_mode`].
    pub mode: PermissionMode,
}

/// Whether the allowlist grants every tool of `server` (`mcp__<server>` or
/// `mcp__<server>__*`).
pub fn allows_server(allowed: &[String], server: &str) -> bool {
    allowed.iter().any(|a| {
        a.strip_prefix("mcp__")
            .and_then(|a| a.strip_prefix(server))
            .is_some_and(|rest| matches!(rest, "" | "__*"))
    })
}

/// Answers `mcpServer/elicitation/request`: a question of a server's own, or
/// Codex asking before it calls the tool named in `_meta`. Codex takes no
/// "remember" for either.
pub async fn elicitation(
    params: &str,
    rules: &McpRules,
    asker: Option<&Arc<dyn PermissionAsker>>,
    cancel: &CancellationToken,
) -> Value {
    let p: Value = serde_json::from_str(params).unwrap_or_default();
    let server = p["serverName"].as_str().unwrap_or_default();
    let meta = &p["_meta"];
    let tool = meta["tool_name"]
        .as_str()
        .filter(|_| meta["codex_approval_kind"] == "mcp_tool_call");
    let name = match tool {
        Some(tool) => format!("mcp__{server}__{tool}"),
        None => format!("mcp__{server}"),
    };
    let listed = tool.is_some()
        && (rules.allowed.contains(&name) || allows_server(&rules.allowed, server));
    let host = !server.is_empty() && server == rules.host;
    let allow = if host || listed || rules.mode == PermissionMode::Bypass {
        true
    } else if let Some(asker) = asker.filter(|_| rules.mode == PermissionMode::Ask) {
        let input = match tool {
            Some(_) => meta["tool_params"].to_string(),
            None => p.to_string(),
        };
        let message = p["message"].as_str().unwrap_or_default();
        let req = PermissionRequest {
            summary: match tool {
                Some(_) => summary(&name, &input),
                None => message.to_owned(),
            },
            tool: name,
            input,
            ..Default::default()
        };
        ask(asker, req, cancel).await.allow
    } else {
        false
    };
    match allow {
        true => json!({"action": "accept", "content": {}}),
        false => json!({"action": "decline"}),
    }
}

/// Copies the matching `fileChange` item's changes (kind, path, diff,
/// movePath) onto an Edit approval, whose params only carry
/// itemId/reason/grantRoot.
pub fn enrich_params(method: &str, params: &str, file_items: &FileItems) -> String {
    if approval_tool(method) != Some("Edit") {
        return params.to_owned();
    }
    let head: Map<String, Value> = serde_json::from_str(params).unwrap_or_default();
    let field = |k: &str| head.get(k).and_then(Value::as_str).unwrap_or_default();
    if !field("path").is_empty() || !field("file_path").is_empty() || !field("diff").is_empty() {
        return params.to_owned();
    }
    let Some(item) = file_items.lock().get(field("itemId")).cloned() else {
        return params.to_owned();
    };
    let Some(extra) = file_change_permission_input(&item) else {
        return params.to_owned();
    };
    let mut out = head;
    out.extend(extra);
    serde_json::to_string(&sort_keys(Value::Object(out))).unwrap_or_else(|_| params.to_owned())
}

/// `{changes, path, file_path, diff}` for a permission card from a
/// `fileChange` item; `None` without changes.
pub fn file_change_permission_input(item: &str) -> Option<Map<String, Value>> {
    let parsed: Value = serde_json::from_str(item).ok()?;
    let changes = parsed.get("changes")?.as_array()?;
    if changes.is_empty() {
        return None;
    }
    let mut paths = Vec::new();
    let mut diffs = String::new();
    for c in changes {
        if let Some(p) = c
            .get("path")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
        {
            paths.push(p);
        }
        if let Some(d) = c.get("diff").and_then(Value::as_str) {
            diffs.push_str(d);
        }
    }
    let mut out = Map::new();
    out.insert("changes".into(), Value::Array(changes.clone()));
    if !paths.is_empty() {
        let joined = paths.join(", ");
        out.insert("path".into(), joined.clone().into());
        out.insert("file_path".into(), joined.into());
    }
    if !diffs.is_empty() {
        out.insert("diff".into(), diffs.into());
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use saddler_core::PermissionAbandoned;

    use super::*;

    struct Recorder {
        asked: Mutex<Vec<PermissionRequest>>,
        answer: PermissionDecision,
    }

    #[async_trait::async_trait]
    impl PermissionAsker for Recorder {
        async fn ask(
            &self,
            req: PermissionRequest,
        ) -> Result<PermissionDecision, PermissionAbandoned> {
            self.asked.lock().push(req);
            Ok(self.answer.clone())
        }
    }

    fn recorder(allow: bool, remember: bool) -> Arc<Recorder> {
        Arc::new(Recorder {
            asked: Mutex::default(),
            answer: PermissionDecision {
                allow,
                remember,
                ..Default::default()
            },
        })
    }

    fn decision(allow: bool, remember: bool) -> PermissionDecision {
        PermissionDecision {
            allow,
            remember,
            ..Default::default()
        }
    }

    #[test]
    fn policy() {
        assert_eq!(approval_policy(PermissionMode::Bypass), "never");
        assert_eq!(approval_policy(PermissionMode::Ask), "on-request");
        assert_eq!(approval_policy(PermissionMode::Deny), "never");
    }

    #[test]
    fn responses() {
        let cmd = "item/commandExecution/requestApproval";
        assert_eq!(
            approval_response(cmd, &decision(true, true), "")["decision"],
            "acceptForSession"
        );
        assert_eq!(
            approval_response(cmd, &decision(true, false), "")["decision"],
            "accept"
        );
        assert_eq!(
            approval_response(cmd, &decision(false, false), "")["decision"],
            "decline"
        );
        let params = r#"{"permissions":{"fileSystem":{"write":["/tmp"]}}}"#;
        let perms = "item/permissions/requestApproval";
        let got = approval_response(perms, &decision(true, true), params);
        assert_eq!(got["scope"], "session");
        assert_eq!(got["permissions"]["fileSystem"]["write"][0], "/tmp");
        assert_eq!(
            approval_response(perms, &decision(true, false), params)["scope"],
            "turn"
        );
        assert_eq!(
            approval_response(perms, &decision(false, false), params),
            json!({"permissions": {}})
        );
        assert_eq!(
            approval_response("execCommandApproval", &decision(false, false), "")["decision"],
            "denied"
        );
    }

    #[tokio::test]
    async fn asks_human() {
        let rec = recorder(true, true);
        let asker: Arc<dyn PermissionAsker> = rec.clone();
        let got = handle(
            "item/commandExecution/requestApproval",
            r#"{"command":"curl localhost:3000"}"#,
            PermissionMode::Ask,
            Some(&asker),
            &CancellationToken::new(),
            &FileItems::default(),
        )
        .await;
        let asked = rec.asked.lock()[0].clone();
        assert_eq!(asked.tool, "Bash");
        assert!(asked.summary.contains("curl localhost:3000"));
        assert_eq!(got["decision"], "acceptForSession");
    }

    #[tokio::test]
    async fn elicitations_follow_the_mode() {
        let params = |server: &str, meta: Value| {
            json!({"serverName": server, "message": "Sure?", "_meta": meta}).to_string()
        };
        let call = json!({"codex_approval_kind": "mcp_tool_call", "tool_name": "send", "tool_params": {"to": "ann"}});
        let rules = |mode, allowed: &[&str]| McpRules {
            host: "app".into(),
            allowed: allowed.iter().map(|a| (*a).to_owned()).collect(),
            mode,
        };
        use PermissionMode::{Ask, Bypass, Deny};
        for (server, rules, human, want, asks) in [
            ("app", rules(Deny, &[]), true, "accept", false),
            ("mail", rules(Deny, &[]), true, "decline", false),
            ("mail", rules(Bypass, &[]), true, "accept", false),
            ("mail", rules(Ask, &[]), true, "accept", true),
            ("mail", rules(Ask, &[]), false, "decline", true),
            ("mail", rules(Ask, &["mcp__mail__send"]), false, "accept", false),
            ("mail", rules(Ask, &["mcp__mail__*"]), false, "accept", false),
            ("mail", rules(Ask, &["mcp__mailer"]), false, "decline", true),
            ("", McpRules { mode: Deny, ..Default::default() }, true, "decline", false),
        ] {
            let rec = recorder(human, false);
            let asker: Arc<dyn PermissionAsker> = rec.clone();
            let cancel = CancellationToken::new();
            let got = elicitation(&params(server, call.clone()), &rules, Some(&asker), &cancel).await;
            assert_eq!(got["action"], want, "{server} {rules:?}");
            let asked = rec.asked.lock().clone();
            assert_eq!(asked.len(), usize::from(asks), "{server} {rules:?}");
            if let Some(a) = asked.first() {
                assert_eq!((a.tool.as_str(), a.input.as_str()), ("mcp__mail__send", r#"{"to":"ann"}"#));
            }
            if asks {
                let got = elicitation(&params(server, call.clone()), &rules, None, &cancel).await;
                assert_eq!(got["action"], "decline", "nobody to ask");
            }
        }
        let rec = recorder(true, false);
        let asker: Arc<dyn PermissionAsker> = rec.clone();
        let question = params("mail", Value::Null);
        let listed = rules(Ask, &["mcp__mail"]);
        elicitation(&question, &listed, Some(&asker), &CancellationToken::new()).await;
        let asked = rec.asked.lock()[0].clone();
        assert_eq!((asked.tool.as_str(), asked.summary.as_str()), ("mcp__mail", "Sure?"));
    }

    #[tokio::test]
    async fn deny_mode_declines() {
        let rec = recorder(true, false);
        let asker: Arc<dyn PermissionAsker> = rec.clone();
        let items = FileItems::default();
        let cancel = CancellationToken::new();
        let deny = PermissionMode::Deny;
        let got = handle(
            "item/fileChange/requestApproval",
            r#"{"itemId":"fc1"}"#,
            deny,
            Some(&asker),
            &cancel,
            &items,
        )
        .await;
        assert_eq!(got["decision"], "decline");
        assert!(rec.asked.lock().is_empty(), "no prompt in Deny");
        let got = handle(
            "item/commandExecution/requestApproval",
            "{}",
            PermissionMode::Ask,
            None,
            &cancel,
            &items,
        )
        .await;
        assert_eq!(got["decision"], "decline", "nobody to ask");
    }

    #[tokio::test]
    async fn cancelled_turn_declines() {
        struct Never;
        #[async_trait::async_trait]
        impl PermissionAsker for Never {
            async fn ask(
                &self,
                _: PermissionRequest,
            ) -> Result<PermissionDecision, PermissionAbandoned> {
                std::future::pending().await
            }
        }
        let asker: Arc<dyn PermissionAsker> = Arc::new(Never);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let got = handle(
            "item/commandExecution/requestApproval",
            "{}",
            PermissionMode::Ask,
            Some(&asker),
            &cancel,
            &FileItems::default(),
        )
        .await;
        assert_eq!(got["decision"], "decline");
    }

    #[tokio::test]
    async fn file_change_includes_patch() {
        let items = FileItems::default();
        items.lock().insert(
            "fc1".into(),
            r#"{"id":"fc1","type":"fileChange","changes":[{"path":"/tmp/a.ts","kind":{"type":"update"},"diff":"@@ -1 +1 @@\n-a\n+b\n"}]}"#.into(),
        );
        let rec = recorder(true, false);
        let asker: Arc<dyn PermissionAsker> = rec.clone();
        let params =
            r#"{"threadId":"thr","turnId":"turn","itemId":"fc1","reason":"sandbox write"}"#;
        let got = handle(
            "item/fileChange/requestApproval",
            params,
            PermissionMode::Ask,
            Some(&asker),
            &CancellationToken::new(),
            &items,
        )
        .await;
        let asked = rec.asked.lock()[0].clone();
        assert_eq!(asked.tool, "Edit");
        assert!(asked.summary.contains("/tmp/a.ts"), "{}", asked.summary);
        assert!(asked.input.contains("/tmp/a.ts") && asked.input.contains("@@"));
        assert!(asked.input.contains(r#""kind""#) && asked.input.contains(r#""update""#));
        assert_eq!(got["decision"], "accept");
        assert_eq!(
            asked.input,
            r#"{"changes":[{"diff":"@@ -1 +1 @@\n-a\n+b\n","kind":{"type":"update"},"path":"/tmp/a.ts"}],"diff":"@@ -1 +1 @@\n-a\n+b\n","file_path":"/tmp/a.ts","itemId":"fc1","path":"/tmp/a.ts","reason":"sandbox write","threadId":"thr","turnId":"turn"}"#
        );
    }

    #[test]
    fn permission_input_keeps_kinds() {
        let item = r#"{"changes":[
            {"path":"/tmp/old.ts","kind":{"type":"update","movePath":"/tmp/new.ts"},"diff":"@@ -1 +1 @@\n-a\n+b\n"},
            {"path":"/tmp/a.ts","kind":{"type":"add"},"diff":"hello\n"},
            {"path":"/tmp/gone.ts","kind":{"type":"delete"}}
        ]}"#;
        let got = file_change_permission_input(item).unwrap();
        assert_eq!(got["path"], "/tmp/old.ts, /tmp/a.ts, /tmp/gone.ts");
        let s = serde_json::to_string(&got["changes"]).unwrap();
        assert!(s.contains(r#""type":"update""#) && s.contains(r#""movePath":"/tmp/new.ts""#));
        assert!(s.contains(r#""type":"add""#) && s.contains(r#""type":"delete""#));
        assert!(file_change_permission_input("{}").is_none());
    }
}
