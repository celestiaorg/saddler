use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use saddler_core::{ToolImage, ToolOutcome};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

const NAME: &str = "app";

/// Records every call; `done` halts the turn, or errors without a summary;
/// `list_skills` returns an image too; arguments with `wait` wait for
/// `release`.
#[derive(Default)]
struct Tools {
    calls: Mutex<Vec<(String, String, String)>>,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl ToolHost for Tools {
    fn tools(&self, _allowed: Option<&[String]>) -> Vec<ToolSpec> {
        let spec = |name: &str| ToolSpec {
            name: name.into(),
            description: format!("{name} tool"),
            schema: json!({"type": "object"}),
            ..Default::default()
        };
        vec![
            spec("list_findings"),
            spec("update_finding"),
            spec("done"),
            // Advertised under its full MCP name; served bare.
            ToolSpec {
                title: "Skills".into(),
                read_only: true,
                ..spec("mcp__app__list_skills")
            },
            // Shadowed by the server's own prompt tool.
            spec(PROMPT_TOOL_NAME),
            ToolSpec {
                schema: Value::Null,
                ..spec("no_schema")
            },
        ]
    }

    async fn call(&self, name: &str, args: &str, meta: ToolCallMeta) -> ToolOutcome {
        self.calls
            .lock()
            .unwrap()
            .push((name.into(), args.into(), meta.call_id));
        if args.contains("wait") {
            self.release.notified().await;
        }
        let is_error = name == "done" && !args.contains("summary");
        let images = if name == "mcp__app__list_skills" {
            vec![ToolImage {
                mime: "image/png".into(),
                data: "iVBORw0KGgo=".into(),
            }]
        } else {
            Vec::new()
        };
        ToolOutcome {
            text: format!("ran {name}"),
            images,
            is_error,
            halt: name == "done",
        }
    }

    fn instructions(&self) -> Option<String> {
        Some("Call done last.".into())
    }
}

type OnAsk = Box<
    dyn Fn(
            PermissionRequest,
        )
            -> Pin<Box<dyn Future<Output = Result<PermissionDecision, PermissionAbandoned>> + Send>>
        + Send
        + Sync,
>;

/// Records every request; allows unless `on_ask` decides.
#[derive(Default)]
struct Asker {
    asks: Mutex<Vec<PermissionRequest>>,
    on_ask: Option<OnAsk>,
}

#[async_trait::async_trait]
impl PermissionAsker for Asker {
    async fn ask(&self, req: PermissionRequest) -> Result<PermissionDecision, PermissionAbandoned> {
        self.asks.lock().unwrap().push(req.clone());
        match &self.on_ask {
            None => Ok(PermissionDecision {
                allow: true,
                ..Default::default()
            }),
            Some(f) => f(req).await,
        }
    }
}

fn turn(allowed: Option<&[&str]>, asker: Option<Arc<Asker>>) -> (Arc<Tools>, Turn) {
    let tools = Arc::new(Tools::default());
    let allowed_tools: Option<Vec<String>> =
        allowed.map(|a| a.iter().map(|s| s.to_string()).collect());
    let t = Turn {
        mcp: HostMcp {
            name: NAME.into(),
            titles: [("list_skills".into(), "Skills".into())].into(),
            ..Default::default()
        },
        host: tools.clone(),
        allowed: server_tools(NAME, allowed_tools.as_deref()),
        allowed_tools,
        asker: asker.map(|a| a as Arc<dyn PermissionAsker>),
        halted: CancellationToken::new(),
    };
    (tools, t)
}

fn tools_call(id: &str, name: &str, args: &str) -> RpcRequest {
    RpcRequest {
        jsonrpc: "2.0".into(),
        id: id.into(),
        method: "tools/call".into(),
        params: format!(r#"{{"name":{},"arguments":{args}}}"#, json!(name)),
    }
}

/// tools/call straight through dispatch (no HTTP), so framing and handler are
/// tested in isolation.
async fn call_ctx(cancel: &CancellationToken, t: &Turn, name: &str, args: Value) -> CallToolResult {
    let resp = dispatch(cancel, &tools_call("1", name, &args.to_string()), t)
        .await
        .expect("tools/call is not a notification");
    match resp.body {
        Ok(RpcResult::CallTool(r)) => r,
        other => panic!("tools/call {name}: {other:?}"),
    }
}

async fn call(t: &Turn, name: &str, args: Value) -> CallToolResult {
    call_ctx(&CancellationToken::new(), t, name, args).await
}

fn text(r: &CallToolResult) -> &str {
    assert_eq!(r.content.len(), 1, "one content block");
    match &r.content[0] {
        Content::Text { text } => text,
        other => panic!("not text: {other:?}"),
    }
}

async fn list(t: &Turn) -> Vec<ToolEntry> {
    let req = RpcRequest {
        jsonrpc: "2.0".into(),
        id: "1".into(),
        method: "tools/list".into(),
        params: String::new(),
    };
    match dispatch(&CancellationToken::new(), &req, t)
        .await
        .unwrap()
        .body
    {
        Ok(RpcResult::ListTools(tools)) => tools,
        other => panic!("tools/list: {other:?}"),
    }
}

async fn list_names(t: &Turn) -> HashSet<String> {
    list(t).await.into_iter().map(|t| t.name).collect()
}

#[tokio::test]
async fn unknown_tool_is_rpc_error() {
    let (_, t) = turn(None, None);
    for name in ["no_such_tool", PROMPT_TOOL_NAME] {
        let resp = dispatch(&CancellationToken::new(), &tools_call("7", name, "{}"), &t)
            .await
            .unwrap();
        let Err(e) = resp.body else {
            panic!("{name}: {resp:?}")
        };
        assert_eq!(e.code, CODE_METHOD_NOT_FOUND);
        assert_eq!(e.message, format!("unknown tool: {name}"));
    }
}

#[tokio::test]
async fn call_reaches_the_host() {
    let (tools, t) = turn(None, None);
    let req = RpcRequest {
        params: r#"{"name":"list_findings","arguments":{"status":"open"},"_meta":{"claudecode/toolUseId":"toolu_9"}}"#.into(),
        ..tools_call("1", "", "{}")
    };
    let Ok(RpcResult::CallTool(res)) = dispatch(&CancellationToken::new(), &req, &t)
        .await
        .unwrap()
        .body
    else {
        panic!()
    };
    assert_eq!((text(&res), res.is_error), ("ran list_findings", false));
    let res = call(&t, "list_skills", json!({})).await;
    assert_eq!(
        serde_json::to_value(&res).unwrap(),
        json!({"content": [
            {"type": "text", "text": "ran mcp__app__list_skills"},
            {"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"},
        ]}),
        "host name kept, images after the text"
    );
    let res = call(&t, "done", json!({})).await;
    assert!(res.is_error, "host error outcome is a tool error");
    let calls = tools.calls.lock().unwrap();
    assert_eq!(
        calls[0],
        (
            "list_findings".into(),
            r#"{"status":"open"}"#.into(),
            "toolu_9".into()
        )
    );
}

#[tokio::test]
async fn bad_params_are_rpc_errors() {
    let (_, t) = turn(None, None);
    let req = RpcRequest {
        params: r#"{"name":5}"#.into(),
        ..tools_call("1", "", "{}")
    };
    let resp = dispatch(&CancellationToken::new(), &req, &t).await.unwrap();
    assert!(
        matches!(
            resp.body,
            Err(RpcError {
                code: CODE_INVALID_PARAMS,
                ..
            })
        ),
        "{resp:?}"
    );
}

// The wire shapes below are what Claude Code 2.1 sends to, and expects back
// from, a --permission-prompt-tool. Getting them wrong fails open or hangs the
// agent.
#[tokio::test]
async fn permission_request_allow_echoes_input() {
    let asker = Arc::new(Asker::default());
    let (tools, t) = turn(Some(&[]), Some(asker.clone()));
    let input = r#"{"file_path":"/tmp/x.go","content":"package x"}"#;
    let args = format!(r#"{{"tool_name":"Write","input":{input},"tool_use_id":"toolu_1"}}"#);
    let resp = dispatch(
        &CancellationToken::new(),
        &tools_call("1", PROMPT_TOOL_NAME, &args),
        &t,
    )
    .await
    .unwrap();
    let Ok(RpcResult::CallTool(res)) = resp.body else {
        panic!()
    };
    assert!(!res.is_error, "{res:?}");
    // updatedInput is required on allow; arguments are never rewritten.
    assert_eq!(
        text(&res),
        format!(r#"{{"behavior":"allow","updatedInput":{input}}}"#)
    );
    let asks = asker.asks.lock().unwrap();
    assert_eq!(
        asks[..],
        [PermissionRequest {
            id: "toolu_1".into(),
            tool: "Write".into(),
            input: input.into(),
            summary: "Write: /tmp/x.go".into(),
        }]
    );
    assert!(
        tools.calls.lock().unwrap().is_empty(),
        "the host's own permission_request is shadowed"
    );
}

#[tokio::test]
async fn permission_request_deny_carries_reason() {
    let asker = Arc::new(Asker {
        on_ask: Some(Box::new(|_| {
            Box::pin(async {
                Ok(PermissionDecision {
                    allow: false,
                    reason: "not on this branch".into(),
                    remember: false,
                })
            })
        })),
        ..Default::default()
    });
    let (_, t) = turn(None, Some(asker));
    let res = call(
        &t,
        PROMPT_TOOL_NAME,
        json!({"tool_name": "Bash", "input": {"command": "rm -rf /"}}),
    )
    .await;
    // A refusal is a successful verdict, not a tool error.
    assert!(!res.is_error, "{res:?}");
    let got: Value = serde_json::from_str(text(&res)).unwrap();
    assert_eq!(
        got,
        json!({"behavior": "deny", "message": "not on this branch"})
    );
}

#[test]
fn decision_wire_shapes() {
    let deny = PermissionDecision::default();
    assert_eq!(
        marshal_decision(&deny, "{}"),
        r#"{"behavior":"deny","message":"the human denied this tool call"}"#
    );
    let allow = PermissionDecision {
        allow: true,
        ..deny
    };
    assert_eq!(
        marshal_decision(&allow, "{"),
        r#"{"behavior":"deny","message":"could not encode the approved input"}"#,
        "fails closed"
    );
}

#[tokio::test]
async fn permission_request_blocks_and_honors_cancellation() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let entered2 = entered.clone();
    let asker = Arc::new(Asker {
        on_ask: Some(Box::new(move |_| {
            let entered = entered2.clone();
            Box::pin(async move {
                entered.notify_one();
                std::future::pending().await
            })
        })),
        ..Default::default()
    });
    let (_, t) = turn(None, Some(asker));
    let cancel = CancellationToken::new();
    let task = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            call_ctx(
                &cancel,
                &t,
                PROMPT_TOOL_NAME,
                json!({"tool_name": "Bash", "input": {"command": "sleep 1"}}),
            )
            .await
        })
    };
    entered.notified().await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !task.is_finished(),
        "the handler returned without waiting for a verdict"
    );
    cancel.cancel();
    let res = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("cancelling the request did not release the handler")
        .unwrap();
    assert!(
        res.is_error,
        "an unreachable verdict surfaces as a tool error"
    );
    assert_eq!(
        text(&res),
        "permission_request: permission request abandoned"
    );
}

#[tokio::test]
async fn permission_request_rejects_missing_tool_name() {
    let asker = Arc::new(Asker::default());
    let (_, t) = turn(None, Some(asker.clone()));
    let res = call(&t, PROMPT_TOOL_NAME, json!({"input": {}})).await;
    assert!(res.is_error);
    assert!(asker.asks.lock().unwrap().is_empty());
}

#[tokio::test]
async fn permission_request_tolerates_unknown_fields() {
    // The payload comes from the CLI, not the model: a field added by a future
    // Claude Code must not break every permission request.
    let (_, t) = turn(None, Some(Arc::new(Asker::default())));
    let res = call(
        &t,
        PROMPT_TOOL_NAME,
        json!({"tool_name": "Read", "input": {"file_path": "/tmp/x"}, "permission_id": "something-new"}),
    )
    .await;
    assert!(!res.is_error, "{}", text(&res));
}

#[tokio::test]
async fn initialize_and_tools_list() {
    let (_, t) = turn(None, None);
    let req = RpcRequest {
        jsonrpc: "2.0".into(),
        id: "1".into(),
        method: "initialize".into(),
        params: r#"{"protocolVersion":"2025-03-26"}"#.into(),
    };
    let resp = dispatch(&CancellationToken::new(), &req, &t).await.unwrap();
    let Ok(RpcResult::Initialize(ir)) = resp.body else {
        panic!("{resp:?}")
    };
    assert_eq!(ir.protocol_version, "2025-03-26");
    assert_eq!(ir.server_info.name, NAME);
    assert_eq!(ir.instructions.as_deref(), Some("Call done last."));
    assert!(ir.capabilities.tools.is_some());
    let req = RpcRequest {
        params: String::new(),
        ..req
    };
    let Ok(RpcResult::Initialize(ir)) = dispatch(&CancellationToken::new(), &req, &t)
        .await
        .unwrap()
        .body
    else {
        panic!()
    };
    assert_eq!(ir.protocol_version, PROTOCOL_VERSION);

    let tools = list(&t).await;
    for e in &tools {
        let probe: Value = serde_json::from_str(&e.input_schema).unwrap();
        assert!(probe.is_object(), "{}", e.name);
    }
    let names: Vec<&str> = tools.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "list_findings",
            "update_finding",
            "done",
            "list_skills",
            "no_schema"
        ],
        "bare names, no prompt tool without an asker"
    );
    let resp: Value =
        serde_json::from_str(&new_result("1", RpcResult::ListTools(tools)).encode()).unwrap();
    for tool in resp["result"]["tools"].as_array().unwrap() {
        let want = match tool["name"] == "list_skills" {
            true => json!({"readOnlyHint": true}),
            false => Value::Null,
        };
        assert_eq!(tool["annotations"], want, "{tool}");
    }
}

const TURN_TOOLS: [&str; 5] = [
    "Read",
    "Edit",
    "mcp__app__list_findings",
    "mcp__app__list_skills",
    "mcp__other__done",
];

#[tokio::test]
async fn allowlist_with_asker_serves_the_prompt_tool() {
    let (tools, t) = turn(Some(&TURN_TOOLS), Some(Arc::new(Asker::default())));
    assert_eq!(
        list_names(&t).await,
        HashSet::from([
            "list_findings".into(),
            "list_skills".into(),
            PROMPT_TOOL_NAME.into()
        ])
    );
    let res = call(&t, "done", json!({"summary": "should not work"})).await;
    assert!(res.is_error);
    assert_eq!(text(&res), "tool not allowed on this turn: done");
    let res = call(&t, PROMPT_TOOL_NAME, json!({"tool_name": "Write"})).await;
    assert!(!res.is_error, "never needs to be in the allowlist");
    assert!(tools.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn no_asker_omits_the_prompt_tool() {
    let allowed = [TURN_TOOLS.as_slice(), &["mcp__app__permission_request"]].concat();
    let (tools, t) = turn(Some(&allowed), None);
    let listed = list_names(&t).await;
    assert!(!listed.contains(PROMPT_TOOL_NAME), "{listed:?}");
    let resp = dispatch(
        &CancellationToken::new(),
        &tools_call("1", PROMPT_TOOL_NAME, r#"{"tool_name":"Write"}"#),
        &t,
    )
    .await
    .unwrap();
    assert!(resp.body.is_err(), "unknown without an asker: {resp:?}");
    assert!(tools.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn empty_scope_advertises_nothing_and_refuses_calls() {
    let (tools, t) = turn(Some(&["Read", "Glob", "Grep"]), None);
    assert!(
        t.allowed.is_some(),
        "empty scope is restricted, not unrestricted"
    );
    assert!(list_names(&t).await.is_empty());
    let res = call(&t, "done", json!({"summary": "leak"})).await;
    assert!(res.is_error);
    assert!(tools.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn notification_gets_no_response() {
    let (_, t) = turn(None, None);
    for method in ["notifications/initialized", "notifications/cancelled"] {
        let req = RpcRequest {
            jsonrpc: "2.0".into(),
            method: method.into(),
            ..Default::default()
        };
        assert!(
            dispatch(&CancellationToken::new(), &req, &t)
                .await
                .is_none(),
            "{method}"
        );
    }
    let req = RpcRequest {
        jsonrpc: "2.0".into(),
        id: "3".into(),
        method: "nope".into(),
        ..Default::default()
    };
    let resp = dispatch(&CancellationToken::new(), &req, &t).await.unwrap();
    assert_eq!(
        resp.encode(),
        r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32601,"message":"method not found: nope"}}"#
    );
}

fn call_envelope(name: &str, args: Value) -> String {
    json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}}).to_string()
}

async fn http(method: &str, url: &str, body: &str) -> (u16, String) {
    let rest = url.strip_prefix("http://127.0.0.1:").unwrap();
    let (port, path) = rest.split_once('/').unwrap();
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port.parse::<u16>().unwrap()))
        .await
        .unwrap();
    let req = format!(
        "{method} /{path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).await.unwrap();
    let status = raw.split(' ').nth(1).unwrap().parse().unwrap();
    let body = raw.split_once("\r\n\r\n").unwrap().1.to_owned();
    (status, body)
}

// The full HTTP path: routing by token, unknown token 404, dropping the
// registration revokes.
#[tokio::test]
async fn http_round_trip_with_token_routing() {
    let s = Server::new();
    s.start().await.unwrap();
    let tools = Arc::new(Tools::default());
    let (mcp, reg) = s.register(NAME, tools.clone(), None, None);
    assert_eq!(mcp.name, NAME);
    let token = mcp.url.split('/').nth(3).unwrap();
    assert_eq!(token.len(), 32);
    assert_eq!(
        mcp.url,
        format!("http://127.0.0.1:{}/{token}/mcp", s.port())
    );
    assert!(s.lookup(&mcp.url).is_some());

    let body = call_envelope("list_findings", json!({}));
    let (status, resp) = http("POST", &mcp.url, &body).await;
    assert_eq!(status, 200);
    assert_eq!(
        resp.trim(),
        r#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"ran list_findings"}]}}"#
    );
    assert_eq!(tools.calls.lock().unwrap().len(), 1);

    let (status, resp) = http("POST", &mcp.url, "{").await;
    assert_eq!(status, 200);
    assert!(resp.contains(r#""code":-32700"#), "{resp}");
    let (status, resp) = http(
        "POST",
        &mcp.url,
        r#"{"jsonrpc":"1.0","id":2,"method":"ping"}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert!(resp.contains(r#""code":-32600"#), "{resp}");
    let (status, _) = http(
        "POST",
        &mcp.url,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    )
    .await;
    assert_eq!(status, 202);
    assert_eq!(http("GET", &mcp.url, "").await.0, 405);

    let unknown = format!("http://127.0.0.1:{}/deadbeef/mcp", s.port());
    assert_eq!(http("POST", &unknown, &body).await.0, 404);
    let wrong_path = mcp.url.replace("/mcp", "/other");
    assert_eq!(http("POST", &wrong_path, &body).await.0, 404);

    drop(reg);
    assert_eq!(http("POST", &mcp.url, &body).await.0, 404, "dropped");
    assert!(s.lookup(&mcp.url).is_none());
    s.close().await.unwrap();
}

#[tokio::test]
async fn registrations_are_independent() {
    let s = Server::new();
    let tools = Arc::new(Tools::default());
    let (a, reg_a) = s.register(
        NAME,
        tools.clone(),
        Some(vec!["mcp__app__done".into()]),
        None,
    );
    let (b, _reg_b) = s.register(NAME, tools, None, None);
    assert_ne!(a.url, b.url, "every registration mints a token");
    let ta = s.lookup(&a.url).unwrap();
    let tb = s.lookup(&b.url).unwrap();
    assert!(ta.allows("done") && !ta.allows("list_findings"));
    assert!(tb.allows("list_findings"));
    drop(reg_a);
    assert!(s.lookup(&a.url).is_none());
    assert!(s.lookup(&b.url).is_some(), "the other turn is untouched");
    drop(s);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_tool_calls_keep_routing() {
    let s = Server::new();
    s.start().await.unwrap();
    let (ta, tb) = (Arc::new(Tools::default()), Arc::new(Tools::default()));
    let (a, _ra) = s.register(NAME, ta.clone(), None, None);
    let (b, _rb) = s.register(NAME, tb.clone(), None, None);
    let body = call_envelope("list_findings", json!({}));
    let mut tasks = Vec::new();
    for i in 0..20 {
        let url = if i % 2 == 0 {
            a.url.clone()
        } else {
            b.url.clone()
        };
        let body = body.clone();
        tasks.push(tokio::spawn(
            async move { http("POST", &url, &body).await.0 },
        ));
    }
    for t in tasks {
        assert_eq!(t.await.unwrap(), 200);
    }
    assert_eq!(ta.calls.lock().unwrap().len(), 10);
    assert_eq!(tb.calls.lock().unwrap().len(), 10);
    s.close().await.unwrap();
}

/// Notifies when dropped.
struct OnDrop(Arc<tokio::sync::Notify>);

impl Drop for OnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

// An HTTP client that disconnects mid-wait abandons the permission wait.
#[tokio::test]
async fn client_disconnect_cancels_permission_wait() {
    let released = Arc::new(tokio::sync::Notify::new());
    let entered = Arc::new(tokio::sync::Notify::new());
    let (released2, entered2) = (released.clone(), entered.clone());
    let asker = Arc::new(Asker {
        on_ask: Some(Box::new(move |_| {
            let (released, entered) = (released2.clone(), entered2.clone());
            Box::pin(async move {
                let _guard = OnDrop(released);
                entered.notify_one();
                std::future::pending().await
            })
        })),
        ..Default::default()
    });
    let s = Server::new();
    s.start().await.unwrap();
    let (mcp, _reg) = s.register(NAME, Arc::new(Tools::default()), None, Some(asker));
    let body = call_envelope(PROMPT_TOOL_NAME, json!({"tool_name": "Bash", "input": {}}));
    let path = mcp.url.split_once(&s.port().to_string()).unwrap().1;
    let mut conn = tokio::net::TcpStream::connect(("127.0.0.1", s.port()))
        .await
        .unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    conn.write_all(req.as_bytes()).await.unwrap();
    entered.notified().await;
    drop(conn);
    tokio::time::timeout(Duration::from_secs(2), released.notified())
        .await
        .expect("a dead client releases the permission waiter");
    s.close().await.unwrap();
}

async fn read_until(conn: &mut tokio::net::TcpStream, got: &mut String, want: &str) {
    let mut buf = [0u8; 4096];
    while !got.contains(want) {
        let n = conn.read(&mut buf).await.unwrap();
        assert!(n > 0, "closed before {want:?}: {got}");
        got.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
}

fn post(path: &str, accept: &str, body: &str) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nAccept: {accept}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// A call that outlives [`KEEPALIVE`] streams progress to a client that reads
/// event streams, then its result; the client leaving still cancels the wait.
#[tokio::test]
async fn a_long_call_streams_keepalives_then_its_result() {
    let answer = Arc::new(tokio::sync::Notify::new());
    let released = Arc::new(tokio::sync::Notify::new());
    let (answer2, released2) = (answer.clone(), released.clone());
    let asker = Arc::new(Asker {
        on_ask: Some(Box::new(move |_| {
            let (answer, released) = (answer2.clone(), released2.clone());
            Box::pin(async move {
                let _guard = OnDrop(released);
                answer.notified().await;
                Ok(PermissionDecision {
                    allow: true,
                    ..Default::default()
                })
            })
        })),
        ..Default::default()
    });
    let s = Server::new();
    s.start().await.unwrap();
    let (mcp, _reg) = s.register(NAME, Arc::new(Tools::default()), None, Some(asker));
    let path = mcp.url.split_once(&s.port().to_string()).unwrap().1;
    let body = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {
        "name": PROMPT_TOOL_NAME,
        "arguments": {"tool_name": "Bash", "input": {}},
        "_meta": {"progressToken": "p1"},
    }})
    .to_string();
    let req = post(path, "application/json, text/event-stream", &body);
    let connect = || tokio::net::TcpStream::connect(("127.0.0.1", s.port()));
    let mut conn = connect().await.unwrap();
    conn.write_all(req.as_bytes()).await.unwrap();
    let mut got = String::new();
    read_until(&mut conn, &mut got, r#""progress":3"#).await;
    assert!(got.contains("content-type: text/event-stream"), "{got}");
    assert!(got.contains(r#""progressToken":"p1""#), "{got}");
    answer.notify_one();
    read_until(&mut conn, &mut got, r#"\"behavior\":\"allow\""#).await;
    assert!(got.contains(r#"event: message"#), "{got}");
    assert!(got.contains(r#""id":7"#), "{got}");
    drop(conn);

    let mut conn = connect().await.unwrap();
    conn.write_all(req.as_bytes()).await.unwrap();
    read_until(&mut conn, &mut String::new(), r#""progress":1"#).await;
    drop(conn);
    released.notified().await;
    s.close().await.unwrap();
}

/// Without a progress token the keepalive is an SSE comment; a halting
/// call's stream still fires `halted`; without `text/event-stream` the
/// client waits for plain JSON.
#[tokio::test]
async fn keepalive_comments_and_plain_json_without_event_stream() {
    let s = Server::new();
    s.start().await.unwrap();
    let tools = Arc::new(Tools::default());
    let (mcp, reg) = s.register(NAME, tools.clone(), None, None);
    let path = mcp.url.split_once(&s.port().to_string()).unwrap().1;
    let connect = || tokio::net::TcpStream::connect(("127.0.0.1", s.port()));

    let body = call_envelope("done", json!({"summary": "ok", "wait": true}));
    let mut conn = connect().await.unwrap();
    conn.write_all(post(path, "text/event-stream", &body).as_bytes())
        .await
        .unwrap();
    let mut got = String::new();
    read_until(&mut conn, &mut got, ": keepalive\n\n").await;
    assert!(!reg.halted().is_cancelled());
    tools.release.notify_one();
    read_until(&mut conn, &mut got, "ran done").await;
    tokio::time::timeout(Duration::from_secs(2), reg.halted().cancelled())
        .await
        .expect("a halting call's stream fires halted");

    let body = call_envelope("list_findings", json!({"wait": true}));
    let mut conn = connect().await.unwrap();
    conn.write_all(post(path, "application/json", &body).as_bytes())
        .await
        .unwrap();
    tokio::time::sleep(KEEPALIVE * 5).await;
    tools.release.notify_one();
    let mut got = String::new();
    read_until(&mut conn, &mut got, "ran list_findings").await;
    assert!(got.contains("content-type: application/json"), "{got}");
    assert!(!got.contains("keepalive"), "{got}");
    s.close().await.unwrap();
}

#[tokio::test]
async fn start_reports_bind_failure_and_close_is_idempotent() {
    let a = Server::new();
    a.start().await.unwrap();
    let taken = format!("127.0.0.1:{}", a.port());
    let b = Server::new().with_addr(taken.clone());
    let err = b.start().await.unwrap_err();
    assert!(
        matches!(&err, ServerError::Bind { addr, .. } if *addr == taken),
        "{err}"
    );
    assert_eq!(b.port(), 0);
    let (mcp, _reg) = b.register(NAME, Arc::new(Tools::default()), None, None);
    assert!(mcp.url.starts_with("http://127.0.0.1:0/"));
    a.close().await.unwrap();
    a.close().await.unwrap();
    assert!(Server::new().close().await.is_ok(), "close before start");
}

#[tokio::test]
async fn only_a_successful_halting_call_marks_its_response() {
    let (_, t) = turn(Some(&["mcp__app__done"]), None);
    let halt = |name: &'static str, args: &'static str| {
        let t = &t;
        async move {
            dispatch(&CancellationToken::new(), &tools_call("1", name, args), t)
                .await
                .unwrap()
                .halt
        }
    };
    assert!(halt("done", r#"{"summary":"ok"}"#).await);
    assert!(!halt("done", "{}").await, "an error outcome does not halt");
    assert!(!halt("list_findings", "{}").await, "not allowed");
    assert!(!halt("nope", "{}").await, "unknown tool");
}

#[tokio::test]
async fn halted_fires_once_the_response_body_is_done() {
    let halted = CancellationToken::new();
    let mut r = json_response(&new_result("1", RpcResult::Empty));
    r.body_mut().halt = Some(halted.clone().drop_guard());
    assert!(!halted.is_cancelled());
    let body = r.into_body().collect().await.unwrap().to_bytes();
    assert!(halted.is_cancelled());
    assert_eq!(body, "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n");
}

#[tokio::test]
async fn halted_is_per_registration_and_follows_the_response() {
    let s = Server::new();
    s.start().await.unwrap();
    let tools = Arc::new(Tools::default());
    let (a, reg_a) = s.register(NAME, tools.clone(), None, None);
    let (b, reg_b) = s.register(NAME, tools, None, None);
    let (ha, hb) = (reg_a.halted(), reg_b.halted());

    let (status, _) = http("POST", &a.url, &call_envelope("list_findings", json!({}))).await;
    assert_eq!(status, 200);
    let (_, resp) = http("POST", &a.url, &call_envelope("done", json!({}))).await;
    assert!(resp.contains(r#""isError":true"#), "{resp}");
    assert!(
        !ha.is_cancelled(),
        "neither a plain nor an error outcome halts"
    );

    let (_, resp) = http(
        "POST",
        &a.url,
        &call_envelope("done", json!({"summary": "ok"})),
    )
    .await;
    assert!(resp.contains("ran done"), "{resp}");
    assert!(ha.is_cancelled(), "fired by the time the response arrived");
    assert!(!hb.is_cancelled(), "the other turn keeps running");
    assert_eq!(
        http("POST", &b.url, &call_envelope("list_findings", json!({})))
            .await
            .0,
        200
    );
    s.close().await.unwrap();
}
