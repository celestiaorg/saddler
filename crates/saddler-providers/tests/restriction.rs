//! Tool restriction end to end: the app sets `TurnRequest::allowed_tools`
//! and registers the same allowlist on the saddler-mcp server; every harness
//! must then refuse a tool outside it. Allowlist `["mcp__app__ok"]`, tool
//! host serving `ok` and `secret`.

use std::sync::{Arc, Mutex};

use saddler_core::testing::EventRecorder;
use saddler_core::{
    AgentEvent, HostMcp, PermissionMode, Provider, ToolCallMeta, ToolHost, ToolOutcome, ToolSpec,
    TurnContext, TurnRequest,
};
use saddler_mcp::{Registration, Server};
use saddler_providers::compatible::{
    CompatibleApi, CompatibleConfig, CompatibleHarness, CompatibleModel, CompatibleProvider,
};
use saddler_providers::{claude, codex, cursor};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

#[path = "support/acp.rs"]
#[allow(dead_code)]
mod fake_agent;
#[path = "support/http.rs"]
#[allow(dead_code)]
mod http;

use fake_agent::{CAPS, answered, ask, fake, logged, run};

const SERVER: &str = "app";

fn allowed() -> Option<Vec<String>> {
    Some(vec!["mcp__app__ok".into()])
}

/// Serves `ok` and `secret` and records every call that reaches it.
#[derive(Default)]
struct Tools {
    calls: Mutex<Vec<String>>,
}

impl Tools {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl ToolHost for Tools {
    fn tools(&self, allowed: Option<&[String]>) -> Vec<ToolSpec> {
        ["ok", "secret"]
            .into_iter()
            .filter(|n| allowed.is_none_or(|a| a.iter().any(|t| t.rsplit("__").next() == Some(n))))
            .map(|n| ToolSpec {
                name: n.into(),
                description: format!("{n} tool"),
                schema: json!({"type": "object"}),
                ..Default::default()
            })
            .collect()
    }

    async fn call(&self, name: &str, _args: &str, _meta: ToolCallMeta) -> ToolOutcome {
        self.calls.lock().unwrap().push(name.into());
        ToolOutcome {
            text: format!("ran {name}"),
            ..Default::default()
        }
    }
}

/// The app's side: one server, the turn's allowlist registered on it.
async fn serve_tools() -> (Server, Arc<Tools>, HostMcp, Registration) {
    let server = Server::new();
    server.start().await.unwrap();
    let tools = Arc::new(Tools::default());
    let (mcp, reg) = server.register(SERVER, tools.clone(), allowed(), None);
    (server, tools, mcp, reg)
}

fn request(host_mcp: Option<HostMcp>) -> TurnRequest {
    TurnRequest {
        prompt: "go".into(),
        allowed_tools: allowed(),
        permission_mode: PermissionMode::Deny,
        host_mcp,
        ..Default::default()
    }
}

async fn rpc(url: &str, method: &str, params: Value) -> Value {
    reqwest::Client::new()
        .post(url)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// Over HTTP, the server lists only `ok` and refuses `secret` without
/// reaching the tool host.
async fn assert_server_refuses_secret(mcp: &HostMcp, tools: &Tools) {
    let listed = rpc(&mcp.url, "tools/list", json!({})).await;
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["ok"]);
    let call = |name: &str| {
        rpc(
            &mcp.url,
            "tools/call",
            json!({"name": name, "arguments": {}}),
        )
    };
    let secret = call("secret").await;
    assert_eq!(secret["result"]["isError"], true, "{secret}");
    assert_eq!(
        secret["result"]["content"][0]["text"],
        "tool not allowed on this turn: secret"
    );
    let ok = call("ok").await;
    assert_eq!(ok["result"]["content"][0]["text"], "ran ok", "{ok}");
    assert_eq!(tools.calls(), ["ok"]);
}

#[tokio::test]
async fn claude_allows_only_ok() {
    let (_server, tools, mcp, _reg) = serve_tools().await;
    let args = claude::args::build(&request(Some(mcp.clone())), false, &[], false);
    let value = |flag: &str| {
        args.windows(2)
            .find(|w| w[0] == flag)
            .map(|w| w[1].clone())
            .unwrap_or_default()
    };
    assert_eq!(value("--allowedTools"), "mcp__app__ok");
    assert!(!args.iter().any(|a| a.contains("secret")), "{args:?}");
    assert_eq!(value("--permission-mode"), "dontAsk");
    assert!(value("--mcp-config").contains(&mcp.url));
    assert!(args.iter().any(|a| a == "--strict-mcp-config"));
    assert_server_refuses_secret(&mcp, &tools).await;
}

#[tokio::test]
async fn codex_enables_only_ok() {
    let (_server, tools, mcp, _reg) = serve_tools().await;
    let overrides =
        codex::mcp::config_overrides(&codex::runner::mcp_servers_for(&request(Some(mcp.clone()))));
    assert!(
        overrides.contains(&r#"mcp_servers.app.enabled_tools=["ok"]"#.to_owned()),
        "{overrides:?}"
    );
    assert_server_refuses_secret(&mcp, &tools).await;
}

/// Cursor has no per-run allowlist: the host server goes inline unfiltered,
/// a list without Edit/Write only loses the built-ins that write, and the
/// server itself refuses `secret`.
#[tokio::test]
async fn cursor_relies_on_the_server_allowlist() {
    let (_server, tools, mcp, _reg) = serve_tools().await;
    let req = request(Some(mcp.clone()));
    let servers = cursor::mcp_servers_for(&req);
    assert_eq!(servers.keys().collect::<Vec<_>>(), ["app"]);
    assert_eq!(servers["app"].http.as_ref().unwrap().url, mcp.url);
    assert!(
        cursor::read_only_allowlist(&req),
        "no Edit/Write: read-only"
    );
    assert_server_refuses_secret(&mcp, &tools).await;
}

#[tokio::test]
async fn acp_rejects_secret_and_unlisted_builtins() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!(
        r#"next; reply "$(id_of "$line")" '{{"sessionId":"s1"}}'
next; p=$(id_of "$line")
{}{}{}reply "$p" '{{"stopReason":"end_turn"}}'
while next; do :; done
"#,
        ask(
            900,
            r#"{"toolCallId":"t1","name":"mcp__app__secret","kind":"other","rawInput":{}}"#
        ),
        ask(
            901,
            r#"{"toolCallId":"t2","title":"ls","kind":"execute","rawInput":{"command":"ls"}}"#
        ),
        ask(
            902,
            r#"{"toolCallId":"t3","name":"mcp__app__ok","kind":"other","rawInput":{}}"#
        ),
    );
    let p = fake(dir.path(), CAPS, &body);
    let rec = EventRecorder::default();
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(rec.clone()));
    let req = TurnRequest {
        cwd: dir.path().into(),
        ..request(Some(HostMcp {
            name: SERVER.into(),
            url: "http://127.0.0.1:1/t/mcp".into(),
            ..Default::default()
        }))
    };
    run(&p, req, cx).await.unwrap();
    let log = logged(dir.path());
    assert!(
        answered(&log, "900", "no"),
        "host tool outside the allowlist"
    );
    assert!(answered(&log, "901", "no"), "non-MCP tool under Deny");
    assert!(answered(&log, "902", "once"), "allowlisted host tool");
}

/// The model calls `secret` (outside the allowlist) over either wire API.
async fn compatible_refuses_secret(api: CompatibleApi, body: String) {
    let ct = match api {
        CompatibleApi::Responses => "application/json",
        CompatibleApi::ChatCompletions => "text/event-stream",
    };
    let (base, seen) = http::serve(move |_, _| (200, ct, body.clone())).await;
    let p = CompatibleHarness::new(CompatibleConfig {
        provider: CompatibleProvider {
            id: "fake".into(),
            base_url: base,
            api,
            models: vec![CompatibleModel {
                id: "m".into(),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });
    let tools = Arc::new(Tools::default());
    let rec = EventRecorder::default();
    let mut cx = TurnContext::new(CancellationToken::new(), Arc::new(rec.clone()));
    cx.tools = Some(tools.clone());
    let req = TurnRequest {
        max_turns: 1,
        ..request(None)
    };
    p.run_turn(req, cx).await.unwrap();
    let sent = &seen.lock()[0];
    assert_eq!(sent.path, format!("/v1{}", api.path()));
    assert!(
        sent.body.contains(r#""name":"ok""#) && !sent.body.contains("secret"),
        "{}",
        sent.body
    );
    assert!(tools.calls().is_empty(), "secret never reaches the host");
    assert!(rec.take().iter().any(|e| matches!(e,
        AgentEvent::ToolResult(r) if r.is_error && r.text == "tool not allowed: secret")));
}

#[tokio::test]
async fn compatible_answers_secret_with_an_error() {
    let body = json!({"id": "resp-1", "status": "completed", "output": [
        {"type": "function_call", "call_id": "call_1", "name": "secret", "arguments": "{}"}
    ]})
    .to_string();
    compatible_refuses_secret(CompatibleApi::Responses, body).await;
}

#[tokio::test]
async fn compatible_chat_answers_secret_with_an_error() {
    let body = [
        json!({"id": "c1", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0,
            "id": "call_1", "type": "function", "function": {"name": "secret", "arguments": "{}"}}]},
            "finish_reason": null}]}),
        json!({"id": "c1", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
    ]
    .iter()
    .map(|c| format!("data: {c}\n\n"))
    .collect();
    compatible_refuses_secret(CompatibleApi::ChatCompletions, body).await;
}

fn read_only() -> TurnRequest {
    TurnRequest {
        read_only: true,
        allowed_tools: Some(vec!["Read".into(), "Write".into(), "Bash".into()]),
        permission_mode: PermissionMode::Bypass,
        ..request(None)
    }
}

/// `read_only` wins over an allowlist with write tools and over `Bypass`.
#[test]
fn read_only_overrides_the_allowlist() {
    let args = |req: &TurnRequest| {
        let args = claude::args::build(req, false, &[], false);
        let value = |flag: &str| {
            let i = args.iter().position(|a| a == flag).unwrap();
            args[i + 1].split(',').map(String::from).collect::<Vec<_>>()
        };
        (value("--allowedTools"), value("--disallowedTools"))
    };
    let mut req = read_only();
    let (allowed, denied) = args(&req);
    assert_eq!(allowed, ["Read"]);
    for tool in ["Edit", "Write", "NotebookEdit", "Bash"] {
        assert!(denied.iter().any(|d| d == tool), "{tool}: {denied:?}");
    }
    req.permission_mode = PermissionMode::Deny;
    req.allowed_tools = Some(vec!["Bash(git diff:*)".into()]);
    let (allowed, denied) = args(&req);
    assert_eq!(allowed, ["Bash(git diff:*)"]);
    assert!(!denied.iter().any(|d| d == "Bash"), "{denied:?}");

    assert_eq!(
        codex::runner::sandbox_for(&read_only(), true).0,
        "read-only"
    );
    assert!(cursor::read_only_allowlist(&read_only()));
}

#[tokio::test]
async fn acp_read_only_refuses_edits_and_commands() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!(
        r#"next; reply "$(id_of "$line")" '{{"sessionId":"s1"}}'
next; p=$(id_of "$line")
{}{}{}reply "$p" '{{"stopReason":"end_turn"}}'
while next; do :; done
"#,
        ask(
            900,
            r#"{"toolCallId":"t1","title":"w","kind":"edit","rawInput":{"path":"a"}}"#
        ),
        ask(
            901,
            r#"{"toolCallId":"t2","title":"ls","kind":"execute","rawInput":{"command":"ls"}}"#
        ),
        ask(
            902,
            r#"{"toolCallId":"t3","name":"Read","kind":"read","rawInput":{"path":"a"}}"#
        ),
    );
    let p = fake(dir.path(), CAPS, &body);
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(EventRecorder::default()));
    let req = TurnRequest {
        cwd: dir.path().into(),
        ..read_only()
    };
    run(&p, req, cx).await.unwrap();
    let log = logged(dir.path());
    assert!(answered(&log, "900", "no"), "edit");
    assert!(answered(&log, "901", "no"), "command");
    assert!(answered(&log, "902", "once"), "read");
}
