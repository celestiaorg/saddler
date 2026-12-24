//! Harness, Responses client and provider tests.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use saddler_core::{
    AgentEvent, Availability, ErrorKind, EventSink, Provider, Steer, SteerInbox, ToolCallMeta,
    ToolHost, ToolImage, ToolOutcome, ToolSpec, TurnContext, TurnRequest,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::config::CompatibleProvider as Config;
use super::*;
use crate::compatible::types::user_text;

#[path = "../../tests/support/http.rs"]
pub(crate) mod http;
pub(crate) use http::serve;

pub(crate) fn test_config(base: &str) -> Config {
    Config {
        id: "openai".into(),
        name: "OpenAI".into(),
        base_url: base.into(),
        api_key: "sk-test".into(),
        models: vec![CompatibleModel {
            id: "gpt-5".into(),
            label: "GPT-5".into(),
            flags: compatible_flag_preset("openai"),
            ..Default::default()
        }],
        ..Default::default()
    }
}

pub(crate) fn harness(cfg: Config) -> CompatibleHarness {
    CompatibleHarness::new(CompatibleConfig {
        provider: cfg,
        ..Default::default()
    })
}

type CallFuture = Pin<Box<dyn Future<Output = ToolOutcome> + Send>>;
type CallFn = Box<dyn Fn(String, String, ToolCallMeta) -> CallFuture + Send + Sync>;

/// A [`ToolHost`] over fixed specs; every call is recorded and answered by
/// `call(name, args, meta)`.
pub(crate) struct FakeTools {
    specs: Vec<ToolSpec>,
    call: CallFn,
    pub calls: Mutex<Vec<(String, String)>>,
}

impl FakeTools {
    pub fn new(
        specs: Vec<ToolSpec>,
        call: impl Fn(String, String, ToolCallMeta) -> CallFuture + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            specs,
            call: Box::new(call),
            calls: Mutex::default(),
        })
    }

    /// Tools named `names` that all answer `text`.
    pub fn answering(names: &[&str], text: &'static str) -> Arc<Self> {
        Self::new(specs(names), move |_, _, _| {
            Box::pin(async move { ok(text) })
        })
    }

    pub fn called(&self) -> Vec<String> {
        self.calls.lock().iter().map(|(n, _)| n.clone()).collect()
    }
}

pub(crate) fn specs(names: &[&str]) -> Vec<ToolSpec> {
    names
        .iter()
        .map(|n| ToolSpec {
            name: (*n).into(),
            description: format!("{n} tool"),
            schema: json!({"type": "object"}),
            ..Default::default()
        })
        .collect()
}

pub(crate) fn ok(text: &str) -> ToolOutcome {
    ToolOutcome {
        text: text.into(),
        ..Default::default()
    }
}

#[async_trait::async_trait]
impl ToolHost for FakeTools {
    fn tools(&self, allowed: Option<&[String]>) -> Vec<ToolSpec> {
        self.specs
            .iter()
            .filter(|t| {
                allowed.is_none_or(|a| {
                    a.iter()
                        .any(|n| *n == t.name || harness::bare_name(n) == t.name)
                })
            })
            .cloned()
            .collect()
    }

    async fn call(&self, name: &str, args: &str, meta: ToolCallMeta) -> ToolOutcome {
        self.calls.lock().push((name.into(), args.into()));
        if !self.specs.iter().any(|t| t.name == name) {
            return ToolOutcome {
                text: format!("unknown tool: {name}"),
                is_error: true,
                ..Default::default()
            };
        }
        (self.call)(name.into(), args.into(), meta).await
    }
}

pub(crate) type Events = Arc<Mutex<Vec<AgentEvent>>>;

pub(crate) fn context(
    tools: Option<Arc<dyn ToolHost>>,
) -> (TurnContext, Events, CancellationToken) {
    let events: Events = Arc::default();
    let log = Arc::clone(&events);
    let sink: Arc<dyn EventSink> = Arc::new(move |ev: AgentEvent| log.lock().push(ev));
    let cancel = CancellationToken::new();
    let mut cx = TurnContext::new(cancel.clone(), sink);
    cx.tools = tools;
    (cx, events, cancel)
}

fn call_body(calls: serde_json::Value) -> String {
    json!({"id": "resp-1", "status": "completed", "output": calls}).to_string()
}

fn text_body(id: &str, text: &str) -> String {
    json!({"id": id, "status": "completed", "output": [
        {"type": "message", "content": [{"type": "output_text", "text": text}]}
    ]})
    .to_string()
}

fn sse(frames: &[&str]) -> String {
    frames.iter().map(|f| format!("data: {f}\n\n")).collect()
}

const JSON: &str = "application/json";
const SSE: &str = "text/event-stream";

#[test]
fn tool_allowed_cases() {
    let req = |tools: Option<&str>, allowed: Option<&[&str]>| TurnRequest {
        tools: tools.map(String::from),
        allowed_tools: allowed.map(|a| a.iter().map(|s| s.to_string()).collect()),
        ..Default::default()
    };
    assert!(!tool_allowed_on_turn(
        "Write",
        &req(Some(""), Some(&["Write"]))
    ));
    assert!(!tool_allowed_on_turn("Write", &req(None, Some(&["Read"]))));
    assert!(tool_allowed_on_turn(
        "Read",
        &req(None, Some(&["Read", "Glob"]))
    ));
    assert!(!tool_allowed_on_turn(
        "permission_request",
        &req(None, None)
    ));
    assert!(tool_allowed_on_turn(
        "mcp__app__ask",
        &req(None, Some(&["ask"]))
    ));
    for (name, want) in [
        ("mcp__app__ask", true),
        ("mcp__other__ask", false),
        ("ask", false),
    ] {
        let got = tool_allowed_on_turn(name, &req(None, Some(&["mcp__app__*"])));
        assert_eq!(got, want, "{name}");
    }
    assert_eq!(harness::bare_name("mcp__app__ask_user"), "ask_user");
    assert_eq!(harness::bare_name("mcp__odd"), "mcp__odd");
}

#[test]
fn fresh_input_subtracts_cache() {
    let u = types::Usage {
        input_tokens: 100,
        cache_read_tokens: 90,
        ..Default::default()
    };
    assert_eq!(responses_fresh_input(u), 10);
}

#[tokio::test]
async fn tool_then_text() {
    let (base, _) = serve(|n, req| {
        assert_eq!(req.path, "/v1/responses");
        if n == 0 {
            return (
                200,
                JSON,
                call_body(
                    json!([{"type": "function_call", "id": "fc_1", "call_id": "call_1",
                    "name": "Write", "arguments": r#"{"file_path":"hello.txt","content":"hi"}"#}]),
                ),
            );
        }
        let mut v: serde_json::Value =
            serde_json::from_str(&text_body("resp-2", "Wrote hello.txt")).unwrap();
        v["usage"] = json!({"input_tokens": 10, "output_tokens": 4});
        (200, JSON, v.to_string())
    })
    .await;
    let p = harness(test_config(&base));
    let tools = FakeTools::answering(&["Read", "Write"], "wrote");
    let req = TurnRequest {
        model: "gpt-5".into(),
        prompt: "write hello".into(),
        allowed_tools: Some(["Read", "Write"].map(String::from).into()),
        ..Default::default()
    };
    let (cx, events, _) = context(Some(tools.clone()));
    let res = p.run_turn(req, cx).await.unwrap();
    assert_eq!(res.text, "Wrote hello.txt");
    let steps: Vec<String> = events
        .lock()
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Step(s) => Some(s.name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(steps, ["Write"]);
    assert_eq!(
        tools.calls.lock().clone(),
        [(
            "Write".to_owned(),
            r#"{"file_path":"hello.txt","content":"hi"}"#.to_owned()
        )]
    );
}

/// Sets fixed OAuth headers and counts calls.
struct Fixed(AtomicUsize);

#[async_trait::async_trait]
impl Authorize for Fixed {
    async fn authorize(&self, h: &mut reqwest::header::HeaderMap) -> Result<(), ProviderError> {
        let n = self.0.fetch_add(1, Ordering::SeqCst);
        h.insert(
            "Authorization",
            format!("Bearer oauth-{n}").parse().unwrap(),
        );
        h.insert("ChatGPT-Account-Id", "acct".parse().unwrap());
        Ok(())
    }
}

#[tokio::test]
async fn chatgpt_route_authorizes_each_request_and_replays_output() {
    let (base, seen) = serve(|n, req| {
        if n == 0 {
            return (200, SSE, sse(&[
                r#"{"type":"response.output_item.done","item":{"id":"fc_read","type":"function_call","call_id":"call_read","name":"Read","arguments":"{}"}}"#,
                r#"{"type":"response.completed","response":{"id":"resp_one","status":"completed","output":[{"id":"rs_one","type":"reasoning","summary":[],"encrypted_content":"sealed"},{"id":"fc_read","type":"function_call","call_id":"call_read","name":"Read","arguments":"{}"}]}}"#,
            ]));
        }
        let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(
            json!(body["input"].as_array().unwrap()[1..]),
            json!([
                {"id": "rs_one", "type": "reasoning", "summary": [], "encrypted_content": "sealed"},
                {"id": "fc_read", "type": "function_call", "call_id": "call_read", "name": "Read", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_read", "output": "file text"},
            ])
        );
        (200, SSE, sse(&[
            r#"{"type":"response.output_text.delta","delta":"done"}"#,
            r#"{"type":"response.completed","response":{"id":"resp_two","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}]}}"#,
        ]))
    })
    .await;
    let mut cfg = test_config(&format!("{base}/backend-api/codex"));
    cfg.api = CompatibleApi::ChatCompletions;
    let auth = Arc::new(Fixed(AtomicUsize::new(0)));
    let p = harness(cfg).with_chatgpt(auth.clone());
    let req = TurnRequest {
        model: "gpt-5".into(),
        prompt: "read it".into(),
        ..Default::default()
    };
    let (cx, _, _) = context(Some(FakeTools::answering(&["Read"], "file text")));
    let res = p.run_turn(req, cx).await.unwrap();
    assert_eq!(res.text, "done");
    assert_eq!(auth.0.load(Ordering::SeqCst), 2);
    let seen = seen.lock().clone();
    assert_eq!(seen.len(), 2);
    for (n, s) in seen.iter().enumerate() {
        assert_eq!(s.path, "/backend-api/codex/responses");
        assert_eq!(s.header("Authorization"), format!("Bearer oauth-{n}"));
        assert_eq!(s.header("ChatGPT-Account-Id"), "acct");
        let body: serde_json::Value = serde_json::from_str(&s.body).unwrap();
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(body["tools"][0]["strict"], false);
        assert_eq!(body["input"][0]["role"], "user");
    }
}

#[tokio::test]
async fn plain_steer_decodes_display() {
    let display = "user text";
    let prompt =
        format!("Context.\n\n<system_instruction>\nattached\n</system_instruction>\n\n{display}");
    let (base, seen) = serve(|n, _| {
        if n == 0 {
            return (
                200,
                JSON,
                call_body(
                    json!([{"type": "function_call", "id": "fc_1", "call_id": "call_1",
                    "name": "Read", "arguments": r#"{"file_path":"x"}"#}]),
                ),
            );
        }
        (200, JSON, text_body("resp-2", "ok"))
    })
    .await;
    let p = harness(test_config(&base));
    let req = TurnRequest {
        model: "gpt-5".into(),
        prompt: "go".into(),
        allowed_tools: Some(vec!["Read".into()]),
        ..Default::default()
    };
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let (steer, ack) = Steer::new(prompt.clone(), Some(display.into()));
    let image = saddler_core::UserImage {
        mime: "image/png".into(),
        data: "AQID".into(),
        ..Default::default()
    };
    tx.send(steer.with_images(vec![image])).await.unwrap();
    let (mut cx, events, _) = context(Some(FakeTools::answering(&["Read"], "x")));
    cx.steer = Some(SteerInbox(rx));
    p.run_turn(req, cx).await.unwrap();
    assert!(ack.await.unwrap(), "delivered steer is acked");
    let users: Vec<(String, String)> = events
        .lock()
        .iter()
        .filter_map(|e| match e {
            AgentEvent::User { text, display, .. } => Some((text.clone(), display.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(users, [(prompt.clone(), display.to_owned())]);
    let second: serde_json::Value = serde_json::from_str(&seen.lock()[1].body).unwrap();
    let last = second["input"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["role"], "user");
    assert_eq!(last["content"][0]["text"], prompt);
    assert_eq!(
        last["content"][1]["image_url"],
        "data:image/png;base64,AQID"
    );
}

#[tokio::test]
async fn orchestrator_steer_records_its_images() {
    let (base, _) = serve(|n, _| {
        let call =
            json!([{"type": "function_call", "call_id": "c", "name": "Read", "arguments": "{}"}]);
        let body = if n == 0 {
            call_body(call)
        } else {
            text_body("r", "ok")
        };
        (200, JSON, body)
    })
    .await;
    let req = TurnRequest {
        model: "gpt-5".into(),
        prompt: "go".into(),
        ..Default::default()
    };
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let image = saddler_core::UserImage {
        id: "a".into(),
        path: "w/a.png".into(),
        data: "AQID".into(),
        ..Default::default()
    };
    let (steer, _ack) = Steer::new("see ⟦attachment:a⟧", None);
    tx.send(steer.with_images(vec![image.clone()]))
        .await
        .unwrap();
    let (mut cx, events, _) = context(Some(FakeTools::answering(&["Read"], "x")));
    cx.steer = Some(SteerInbox(rx));
    harness(test_config(&base)).run_turn(req, cx).await.unwrap();
    let images = events.lock().iter().find_map(|e| match e {
        AgentEvent::User { images, .. } => Some(images.clone()),
        _ => None,
    });
    let stored = saddler_core::UserImage {
        data: String::new(),
        ..image
    };
    assert_eq!(images, Some(vec![stored]));
}

/// The read-only call runs first, so its halt covers every other call.
#[tokio::test]
async fn read_only_halt_skips_the_other_calls() {
    let body = call_body(json!([
        {"type": "function_call", "call_id": "w", "name": "Write", "arguments": "{}"},
        {"type": "function_call", "call_id": "q", "name": "ask_user", "arguments": "{}"},
    ]));
    let (base, seen) = serve(move |_, _| (200, JSON, body.clone())).await;
    let mut tools = specs(&["Write", "ask_user"]);
    tools[1].read_only = true;
    let tools = FakeTools::new(tools, |name, _, _| {
        Box::pin(async move {
            ToolOutcome {
                halt: name == "ask_user",
                ..ok("done")
            }
        })
    });
    let req = TurnRequest {
        model: "gpt-5".into(),
        prompt: "go".into(),
        ..Default::default()
    };
    let (cx, _, _) = context(Some(tools.clone()));
    harness(test_config(&base)).run_turn(req, cx).await.unwrap();
    assert_eq!(tools.called(), ["ask_user"]);
    assert_eq!(seen.lock().len(), 1);
}

#[tokio::test]
async fn halting_tool_ends_the_turn() {
    let (base, seen) = serve(|_, _| {
        (
            200,
            JSON,
            call_body(
                json!([{"type": "function_call", "id": "fc_ask", "call_id": "call_ask",
                "name": "mcp__app__ask_user", "arguments": r#"{"question":"Which file?"}"#},
                {"type": "function_call", "id": "fc_ask2", "call_id": "call_ask2",
                "name": "mcp__app__ask_user", "arguments": r#"{"question":"And then?"}"#}]),
            ),
        )
    })
    .await;
    let p = harness(test_config(&base));
    let tools = FakeTools::new(specs(&["mcp__app__ask_user"]), |_, _, _| {
        Box::pin(async {
            ToolOutcome {
                text: "The question is shown to the user.".into(),
                is_error: false,
                halt: true,
                ..Default::default()
            }
        })
    });
    let req = TurnRequest {
        model: "gpt-5".into(),
        prompt: "ask me".into(),
        allowed_tools: Some(vec!["mcp__app__ask_user".into(), "Read".into()]),
        ..Default::default()
    };
    let (cx, events, _) = context(Some(tools.clone()));
    let res = p.run_turn(req, cx).await.unwrap();
    assert!(!res.is_error, "{res:?}");
    assert_eq!(tools.called(), ["mcp__app__ask_user"]);
    assert_eq!(seen.lock().len(), 1, "the loop halted after the tool");
    let tools: Vec<_> = events
        .lock()
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Step(s) => Some(format!("step {}", s.id)),
            AgentEvent::ToolResult(r) => Some(format!("result {} err={}", r.id, r.is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        tools,
        [
            "step call_ask",
            "step call_ask2",
            "result call_ask err=false",
            "result call_ask2 err=true"
        ],
        "the skipped call still gets a result"
    );
}

async fn run_one(
    answer: (u16, &'static str, String),
    allowed: &[&str],
) -> (Result<TurnResult, ProviderError>, Arc<FakeTools>) {
    let body = answer.2.clone();
    let (status, ct) = (answer.0, answer.1);
    let (base, _) = serve(move |_, _| (status, ct, body.clone())).await;
    let p = harness(test_config(&base));
    let tools = FakeTools::answering(&["Write"], "wrote");
    let req = TurnRequest {
        model: "gpt-5".into(),
        prompt: "go".into(),
        allowed_tools: Some(allowed.iter().map(|s| s.to_string()).collect()),
        ..Default::default()
    };
    let (cx, _, _) = context(Some(tools.clone()));
    (p.run_turn(req, cx).await, tools)
}

/// A refused key and a failed sign-in both tell the app to sign in again; an
/// authorizer that is merely offline tells it to retry.
#[tokio::test]
async fn refused_credentials_are_auth_errors() {
    let (res, _) = run_one((401, "text/plain", "bad key".into()), &[]).await;
    assert_eq!(res.unwrap_err().kind, ErrorKind::Auth);

    struct Fails(ErrorKind);
    #[async_trait::async_trait]
    impl Authorize for Fails {
        async fn authorize(&self, _: &mut reqwest::header::HeaderMap) -> Result<(), ProviderError> {
            Err(ProviderError::new(self.0, "no token"))
        }
    }
    for (kind, want) in [
        (ErrorKind::Auth, ErrorKind::Auth),
        (ErrorKind::Transient, ErrorKind::Transient),
        (ErrorKind::Failed, ErrorKind::Failed),
    ] {
        let p = harness(test_config("http://127.0.0.1:1")).with_chatgpt(Arc::new(Fails(kind)));
        let (cx, _, _) = context(None);
        let e = p.run_turn(TurnRequest::default(), cx).await.unwrap_err();
        assert_eq!((e.kind, e.message.as_str()), (want, "no token"));
        let mut cfg = test_config("http://127.0.0.1:1");
        cfg.models.clear();
        let p = harness(cfg).with_chatgpt(Arc::new(Fails(kind)));
        assert_eq!(p.models().await.unwrap_err().kind, want);
    }
}

#[tokio::test]
async fn rejects_failed_response() {
    let body = json!({"id": "resp-fail", "status": "failed", "error": {"message": "overloaded"},
        "output": [{"type": "function_call", "call_id": "call_1", "name": "Write",
            "arguments": r#"{"file_path":"x","content":"y"}"#}]});
    let (res, tools) = run_one((200, JSON, body.to_string()), &["Write"]).await;
    let err = res.unwrap_err();
    assert!(err.message.contains("overloaded"), "{err}");
    assert!(
        tools.called().is_empty(),
        "failed response must not execute Write"
    );
}

#[tokio::test]
async fn rejects_incomplete_response() {
    let body = json!({"id": "resp-incomplete", "status": "incomplete",
        "output": [{"type": "function_call", "call_id": "call_1", "name": "Write",
            "arguments": r#"{"file_path":"x","content":"y"}"#}]});
    let (res, tools) = run_one((200, JSON, body.to_string()), &["Write"]).await;
    let err = res.unwrap_err();
    assert_eq!(err.message, "the reply stopped before it finished");
    assert!(tools.called().is_empty());
}

/// `incomplete_details.reason` picks the message, streamed or not.
#[tokio::test]
async fn incomplete_reason_names_the_cause() {
    let cases = [
        (
            "max_output_tokens",
            "the model hit its output limit before finishing the reply",
        ),
        (
            "content_filter",
            "the reply was blocked by the content filter",
        ),
        (
            "other_thing",
            "the reply stopped before it finished (other_thing)",
        ),
    ];
    for (reason, want) in cases {
        let body = json!({"id": "r", "status": "incomplete", "output": [],
            "incomplete_details": {"reason": reason}});
        let (res, _) = run_one((200, JSON, body.to_string()), &[]).await;
        assert_eq!(res.unwrap_err().message, want, "json {reason}");

        let resp = json!({"id": "r", "status": "incomplete", "output": [],
            "incomplete_details": {"reason": reason}});
        let sse = format!(
            "data: {}\n\n",
            json!({"type": "response.incomplete", "response": resp})
        );
        let (res, _) = run_one((200, "text/event-stream", sse), &[]).await;
        assert_eq!(res.unwrap_err().message, want, "sse {reason}");
    }
}

#[tokio::test]
async fn rejects_empty_json() {
    let (res, _) = run_one((200, JSON, "{}".into()), &[]).await;
    assert!(res.is_err());
}

#[tokio::test]
async fn rejects_premature_stream() {
    let body = "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\"name\":\"Write\",\"arguments\":\"\"}}\n\ndata: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{\\\"file_path\\\":\\\"x\\\",\\\"content\\\":\\\"y\\\"}\"}\n\n";
    let (res, tools) = run_one((200, SSE, body.into()), &["Write"]).await;
    let err = res.unwrap_err();
    assert!(err.message.contains("before completion"), "{err}");
    assert!(tools.called().is_empty());
}

async fn run_text(body: String) -> (TurnResult, Vec<AgentEvent>) {
    let (base, _) = serve(move |_, _| (200, SSE, body.clone())).await;
    let p = harness(test_config(&base));
    let (cx, events, _) = context(None);
    let res = p
        .run_turn(
            TurnRequest {
                model: "gpt-5".into(),
                prompt: "go".into(),
                ..Default::default()
            },
            cx,
        )
        .await
        .unwrap();
    let evs = events.lock().clone();
    (res, evs)
}

#[tokio::test]
async fn reasoning_done_not_duplicated() {
    let (res, evs) = run_text(sse(&[
        r#"{"type":"response.reasoning_summary_text.delta","item_id":"rs_1","delta":"think"}"#,
        r#"{"type":"response.reasoning_summary_text.done","item_id":"rs_1","text":"think"}"#,
        r#"{"type":"response.output_text.delta","item_id":"msg_1","delta":"hi"}"#,
        r#"{"type":"response.completed","response":{"id":"r1","status":"completed"}}"#,
    ]))
    .await;
    let thinking: Vec<&str> = evs
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Thinking { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(thinking, ["think"]);
    assert_eq!(res.text, "hi");
}

#[tokio::test]
async fn keeps_every_final_message() {
    let (res, _) = run_text(sse(&[
        r#"{"type":"response.output_item.done","item":{"id":"msg_1","type":"message","content":[{"type":"output_text","text":"hello"}]}}"#,
        r#"{"type":"response.output_item.done","item":{"id":"msg_2","type":"message","content":[{"type":"output_text","text":"world"}]}}"#,
        r#"{"type":"response.completed","response":{"id":"r1","status":"completed"}}"#,
    ]))
    .await;
    assert_eq!(res.text, "helloworld");
}

#[tokio::test]
async fn mixed_stream_and_final_messages() {
    let (res, _) = run_text(sse(&[
        r#"{"type":"response.output_text.delta","item_id":"msg_1","delta":"hello"}"#,
        r#"{"type":"response.output_item.done","item":{"id":"msg_1","type":"message","content":[{"type":"output_text","text":"hello"}]}}"#,
        r#"{"type":"response.output_item.done","item":{"id":"msg_2","type":"message","content":[{"type":"output_text","text":"world"}]}}"#,
        r#"{"type":"response.completed","response":{"id":"r1","status":"completed"}}"#,
    ]))
    .await;
    assert_eq!(res.text, "helloworld");
}

#[tokio::test]
async fn dispatch_enforces_allowlist() {
    let body = call_body(
        json!([{"type": "function_call", "call_id": "call_1", "name": "Write",
        "arguments": r#"{"file_path":"x.txt","content":"nope"}"#}]),
    );
    let (base, _) = serve(move |_, _| (200, JSON, body.clone())).await;
    let p = harness(test_config(&base));
    let tools = FakeTools::answering(&["Read", "Write"], "wrote");
    let req = TurnRequest {
        model: "gpt-5".into(),
        prompt: "write".into(),
        allowed_tools: Some(vec!["Read".into()]),
        max_turns: 1,
        ..Default::default()
    };
    let (cx, events, _) = context(Some(tools.clone()));
    let res = p.run_turn(req, cx).await.unwrap();
    assert_eq!(res.subtype, "error_max_turns");
    assert!(res.is_error);
    assert!(
        tools.called().is_empty(),
        "Write must not run when not allowed"
    );
    assert!(events.lock().iter().any(|e| matches!(e,
        AgentEvent::ToolResult(r) if r.is_error && r.text == "tool not allowed: Write")));
}

#[tokio::test]
async fn cancel_during_a_tool_skips_queued_calls() {
    let body = call_body(json!([
        {"type": "function_call", "call_id": "call_bash", "name": "Bash",
            "arguments": r#"{"command":"sleep 30"}"#},
        {"type": "function_call", "call_id": "call_write", "name": "Write",
            "arguments": r#"{"file_path":"after.txt","content":"nope"}"#},
    ]));
    let (base, _) = serve(move |_, _| (200, JSON, body.clone())).await;
    let p = harness(test_config(&base));
    let (started_tx, mut started) = tokio::sync::mpsc::unbounded_channel();
    let tools = FakeTools::new(specs(&["Bash", "Write"]), move |name, _, meta| {
        let started_tx = started_tx.clone();
        Box::pin(async move {
            if name == "Bash" {
                let _ = started_tx.send(());
                meta.cancel.cancelled().await;
            }
            ok("done")
        })
    });
    let req = TurnRequest {
        model: "gpt-5".into(),
        prompt: "go".into(),
        allowed_tools: Some(vec!["Bash".into(), "Write".into()]),
        ..Default::default()
    };
    let (cx, _, cancel) = context(Some(tools.clone()));
    tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_secs(5), started.recv()).await;
        cancel.cancel();
    });
    let err = p.run_turn(req, cx).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Canceled, "{err}");
    assert_eq!(tools.called(), ["Bash"], "the queued Write must not run");
}

#[tokio::test]
async fn parallel_tools_cap() {
    const N: usize = 16;
    let active = Arc::new(AtomicUsize::new(0));
    let max_seen = Arc::new(AtomicUsize::new(0));
    let (started_tx, mut started) = tokio::sync::mpsc::unbounded_channel();
    let release = CancellationToken::new();
    let mut lookup = specs(&["lookup"]);
    lookup[0].read_only = true;
    let host: Arc<dyn ToolHost> = FakeTools::new(lookup, {
        let (active, max_seen, release) = (active.clone(), max_seen.clone(), release.clone());
        move |_, _, meta| {
            let (active, max_seen, release, started_tx) = (
                active.clone(),
                max_seen.clone(),
                release.clone(),
                started_tx.clone(),
            );
            Box::pin(async move {
                let n = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen.fetch_max(n, Ordering::SeqCst);
                let _ = started_tx.send(());
                tokio::select! {
                    _ = meta.cancel.cancelled() => {}
                    _ = release.cancelled() => {}
                }
                active.fetch_sub(1, Ordering::SeqCst);
                ok("ok")
            })
        }
    });
    let req = TurnRequest::default();
    let calls: Vec<types::FunctionCall> = (0..N)
        .map(|i| types::FunctionCall {
            call_id: format!("c{i}"),
            name: "lookup".into(),
            arguments: "{}".into(),
            ..Default::default()
        })
        .collect();
    let sink: Arc<dyn EventSink> = Arc::new(|_: AgentEvent| {});
    let emitter = Arc::new(harness::TurnEmitter::new(sink));
    let cancel = CancellationToken::new();
    let run = tokio::spawn({
        let (req, cancel, host, emitter) =
            (req.clone(), cancel.clone(), host.clone(), emitter.clone());
        async move { harness::exec_calls(&req, &cancel, Some(&host), &calls, &emitter).await }
    });
    for i in 0..HARNESS_PARALLEL_LIMIT {
        tokio::time::timeout(Duration::from_secs(2), started.recv())
            .await
            .unwrap_or_else(|_| {
                panic!("started {i} parallel lookups, want {HARNESS_PARALLEL_LIMIT}")
            });
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(50), started.recv())
            .await
            .is_err(),
        "a lookup beyond the limit started before a slot freed"
    );
    assert_eq!(max_seen.load(Ordering::SeqCst), HARNESS_PARALLEL_LIMIT);
    assert_eq!(active.load(Ordering::SeqCst), HARNESS_PARALLEL_LIMIT);
    release.cancel();
    let results = tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(results.len(), N);
    assert!(results.iter().all(|r| r.text == "ok"));
    assert!(max_seen.load(Ordering::SeqCst) <= HARNESS_PARALLEL_LIMIT);
}

#[tokio::test]
async fn empty_tool_result_posts_output_field() {
    let (base, seen) = serve(|n, _| {
        if n == 0 {
            return (
                200,
                JSON,
                call_body(json!([{
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "Empty",
                    "arguments": "{}"
                }])),
            );
        }
        (200, JSON, text_body("resp-2", "continued"))
    })
    .await;
    let p = harness(test_config(&base));
    let req = TurnRequest {
        model: "gpt-5".into(),
        prompt: "go".into(),
        allowed_tools: Some(vec!["Empty".into()]),
        ..Default::default()
    };
    let (cx, _, _) = context(Some(FakeTools::answering(&["Empty"], "")));
    let res = p.run_turn(req, cx).await.unwrap();
    assert_eq!(res.text, "continued");
    let body: serde_json::Value = serde_json::from_str(&seen.lock()[1].body).unwrap();
    let item = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .expect("function_call_output");
    assert_eq!(item["output"], "");
}

/// Tool images follow the outputs; a model that refuses them gets a note, in
/// later rounds too.
#[tokio::test]
async fn tool_images_reach_the_model_or_become_a_note() {
    for api in [CompatibleApi::Responses, CompatibleApi::ChatCompletions] {
        for sees in [true, false] {
            let (base, seen) = serve(move |n, req| {
                if !sees && req.body.contains("data:image/png") {
                    return (400, JSON, r#"{"error":"no image input"}"#.into());
                }
                let calls = n == 0 || (!sees && n == 2);
                let body = match (api, calls) {
                    (CompatibleApi::Responses, true) => call_body(json!([
                        {"type": "function_call", "call_id": "c1", "name": "Shot", "arguments": "{}"},
                        {"type": "function_call", "call_id": "c2", "name": "Shot", "arguments": "{}"},
                    ])),
                    (CompatibleApi::Responses, false) => text_body("r", "a red square"),
                    (_, true) => json!({"choices": [{"finish_reason": "tool_calls", "message": {"tool_calls": [
                        {"id": "c1", "type": "function", "function": {"name": "Shot", "arguments": "{}"}},
                        {"id": "c2", "type": "function", "function": {"name": "Shot", "arguments": "{}"}},
                    ]}}]})
                    .to_string(),
                    (_, false) => {
                        json!({"choices": [{"finish_reason": "stop", "message": {"content": "a red square"}}]})
                            .to_string()
                    }
                };
                (200, JSON, body)
            })
            .await;
            let host = FakeTools::new(specs(&["Shot"]), |_, _, _| {
                Box::pin(async {
                    ToolOutcome {
                        images: vec![ToolImage {
                            mime: "image/png".into(),
                            data: "AQID".into(),
                        }],
                        ..ok("shot")
                    }
                })
            });
            let (cx, events, _) = context(Some(host));
            let req = TurnRequest {
                model: "gpt-5".into(),
                prompt: "look".into(),
                ..Default::default()
            };
            let p = harness(Config {
                api,
                ..test_config(&base)
            });
            assert_eq!(p.run_turn(req, cx).await.unwrap().text, "a red square");
            let ctx = format!("{api:?} sees={sees}");
            let bodies: Vec<String> = seen.lock().iter().map(|r| r.body.clone()).collect();
            // Refused twice: once per round that returned images.
            assert_eq!(bodies.len(), if sees { 2 } else { 5 }, "{ctx}");
            let last: serde_json::Value = serde_json::from_str(bodies.last().unwrap()).unwrap();
            let items = last["input"].as_array().or(last["messages"].as_array());
            let after = items.unwrap().last().unwrap();
            assert_eq!(after["role"], "user", "{ctx}");
            let shown = after
                .to_string()
                .matches("data:image/png;base64,AQID")
                .count();
            assert_eq!(shown, if sees { 2 } else { 0 }, "{ctx}: {after}");
            assert_eq!(
                after.to_string().contains("cannot be shown"),
                !sees,
                "{ctx}"
            );
            let images = events.lock().iter().find_map(|e| match e {
                AgentEvent::ToolResult(r) => Some(r.images.len()),
                _ => None,
            });
            assert_eq!(images, Some(1), "{ctx}: recorded either way");
        }
    }
}

#[tokio::test]
async fn without_a_tool_host_calls_fail_cleanly() {
    let body = call_body(
        json!([{"type": "function_call", "call_id": "c", "name": "Read", "arguments": "{}"}]),
    );
    let (base, _) = serve(move |n, _| {
        if n == 0 {
            (200, JSON, body.clone())
        } else {
            (200, JSON, text_body("r2", "done"))
        }
    })
    .await;
    let p = harness(test_config(&base));
    let (cx, events, _) = context(None);
    let res = p
        .run_turn(
            TurnRequest {
                model: "gpt-5".into(),
                prompt: "go".into(),
                ..Default::default()
            },
            cx,
        )
        .await
        .unwrap();
    assert_eq!(res.text, "done");
    assert!(events.lock().iter().any(|e| matches!(e,
        AgentEvent::ToolResult(r) if r.is_error && r.text == "unknown tool: Read")));
}

#[test]
fn availability_wording() {
    assert_eq!(
        harness(test_config("https://api.openai.com")).availability(),
        Availability::Ready
    );
    let mut cfg = test_config(" ");
    cfg.models.clear();
    assert_eq!(
        harness(cfg).availability(),
        Availability::Unavailable("OpenAI is not configured: it needs a base URL".into())
    );
}

#[test]
fn provider_metadata() {
    let mut cfg = test_config("https://x");
    cfg.models[0].context_window = 400_000;
    let p = harness(cfg);
    assert_eq!((p.id(), p.label()), ("openai", "OpenAI"));
    assert_eq!(p.context_window("gpt-5", &Default::default()), 400_000);
    assert_eq!(p.context_window("nope", &Default::default()), 0);
    assert_eq!(p.model_label("gpt-5"), "GPT-5");
    assert_eq!(p.model_label("other"), "other");
    assert!(p.resume_handle_fits(" "));
    assert!(!p.resume_handle_fits("resp_1"));
    assert_eq!(p.display_tool("Agent", "{}").name, "Task");
    assert_eq!(p.caps().history, saddler_core::HistoryMode::App);
    assert_eq!(p.cached_models()[0].model_ref, "openai/gpt-5");
}

// ---- Responses client

#[tokio::test]
async fn client_stream_sse() {
    let (base, seen) = serve(|_, req| {
        if req.header("authorization") != "Bearer sk-test" {
            return (401, "text/plain", "unauthorized".into());
        }
        (200, SSE, sse(&[
            r#"{"type":"response.output_text.delta","delta":"ok"}"#,
            r#"{"type":"response.completed","response":{"id":"r1","usage":{"input_tokens":1,"output_tokens":1}}}"#,
        ]))
    })
    .await;
    let c = Client::new(&test_config(&base));
    let mut deltas = String::new();
    c.stream(
        &CancellationToken::new(),
        types::Request {
            model: "gpt-5".into(),
            input: vec![user_text("hi")],
            ..Default::default()
        },
        &mut |e| deltas.push_str(&e.delta),
    )
    .await
    .unwrap();
    assert_eq!(deltas, "ok");
    let s = seen.lock()[0].clone();
    assert_eq!(s.path, "/v1/responses");
    assert_eq!(s.header("accept"), "text/event-stream");
    assert!(
        s.header("accept-encoding").is_empty(),
        "never ask for a compressed stream"
    );
    let body: serde_json::Value = serde_json::from_str(&s.body).unwrap();
    assert_eq!(
        (body["stream"].clone(), body["store"].clone()),
        (json!(true), json!(false))
    );
}

#[tokio::test]
async fn client_stream_json_fallback() {
    let (base, _) = serve(|_, _| (200, JSON, text_body("r2", "json"))).await;
    let c = Client::new(&Config {
        base_url: base,
        ..Default::default()
    });
    let mut text = String::new();
    c.stream(
        &CancellationToken::new(),
        types::Request {
            model: "m".into(),
            ..Default::default()
        },
        &mut |e| text.push_str(&e.delta),
    )
    .await
    .unwrap();
    assert_eq!(text, "json");
}

#[tokio::test]
async fn client_stream_rejects_empty_json() {
    let (base, _) = serve(|_, _| (200, JSON, "{}".into())).await;
    let c = Client::new(&Config {
        base_url: base,
        ..Default::default()
    });
    let err = c
        .stream(
            &CancellationToken::new(),
            types::Request::default(),
            &mut |_| {},
        )
        .await
        .unwrap_err();
    assert!(err.to_string().starts_with("responses decode: "), "{err}");
}

#[tokio::test]
async fn client_stream_http_error_text() {
    let (base, _) = serve(|_, _| (401, "text/plain", "nope\n".into())).await;
    let c = Client::new(&Config {
        base_url: base,
        ..Default::default()
    });
    let err = c
        .stream(
            &CancellationToken::new(),
            types::Request::default(),
            &mut |_| {},
        )
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "responses 401 Unauthorized: nope");
}

async fn ping(answer: (u16, &'static str, String)) -> Result<(), String> {
    let (base, _) = serve(move |_, _| answer.clone()).await;
    Client::new(&Config {
        base_url: base,
        ..Default::default()
    })
    .ping("gpt-5")
    .await
    .map_err(|e| e.to_string())
}

#[tokio::test]
async fn client_ping_cases() {
    assert!(ping((401, "text/plain", "nope".into())).await.is_err());
    let err = ping((
        200,
        JSON,
        json!({"id": "r-fail", "status": "failed", "error": {"message": "model not found"}})
            .to_string(),
    ))
    .await
    .unwrap_err();
    assert!(err.contains("model not found"), "{err}");
    assert!(
        ping((200, "text/html", "<html>not json</html>".into()))
            .await
            .is_err()
    );
    assert!(ping((200, JSON, "{}".into())).await.is_err());
    assert!(
        ping((
            200,
            JSON,
            json!({"id": "r", "status": "queued", "output": []}).to_string()
        ))
        .await
        .is_err()
    );
    ping((
        200,
        JSON,
        json!({"id": "r-inc", "status": "incomplete", "output": []}).to_string(),
    ))
    .await
    .unwrap();
    let c = Client::new(&Config::default());
    assert_eq!(
        c.ping(" ").await.unwrap_err().to_string(),
        "model is required"
    );
}

#[test]
fn endpoint_shapes() {
    let cases = [
        ("https://api.openai.com", "https://api.openai.com/v1"),
        ("https://api.openai.com/", "https://api.openai.com/v1"),
        ("http://localhost:1234", "http://localhost:1234/v1"),
        (" http://localhost:1234// ", "http://localhost:1234/v1"),
        ("https://api.openai.com/v1", "https://api.openai.com/v1"),
        ("https://api.openai.com/v1/", "https://api.openai.com/v1"),
        (
            "https://generativelanguage.googleapis.com/v1beta/openai/",
            "https://generativelanguage.googleapis.com/v1beta/openai",
        ),
        (
            "https://res.openai.azure.com/openai/v1",
            "https://res.openai.azure.com/openai/v1",
        ),
    ];
    for (base, root) in cases {
        for api in [CompatibleApi::Responses, CompatibleApi::ChatCompletions] {
            let c = Client::new(&Config {
                base_url: base.into(),
                api,
                ..Default::default()
            });
            assert_eq!(c.api_root(), root, "{base}");
            assert_eq!(c.endpoint(), format!("{root}{}", api.path()), "{base}");
        }
    }
}

#[tokio::test]
async fn base_url_with_path_is_the_api_root() {
    let (base, seen) = serve(|_, req| {
        if req.path.ends_with("/models") {
            return (200, JSON, json!({"data": [{"id": "m"}]}).to_string());
        }
        if req.path.ends_with("/chat/completions") {
            let b = json!({"choices": [{"message": {"role": "assistant", "content": "hi"},
                "finish_reason": "stop"}]});
            return (200, JSON, b.to_string());
        }
        (200, JSON, text_body("r1", "hi"))
    })
    .await;
    for (suffix, prefix) in [("", "/v1"), ("/v1beta/openai/", "/v1beta/openai")] {
        for api in [CompatibleApi::Responses, CompatibleApi::ChatCompletions] {
            seen.lock().clear();
            let cfg = Config {
                api,
                ..test_config(&format!("{base}{suffix}"))
            };
            let client = Client::new(&cfg);
            assert_eq!(client.list_models().await.unwrap()[0].id, "m");
            let (cx, _, _) = context(None);
            let res = harness(cfg)
                .run_turn(
                    TurnRequest {
                        model: "gpt-5".into(),
                        prompt: "x".into(),
                        ..Default::default()
                    },
                    cx,
                )
                .await
                .unwrap();
            assert_eq!(res.text, "hi");
            let paths: Vec<String> = seen.lock().iter().map(|s| s.path.clone()).collect();
            assert_eq!(
                paths,
                [
                    format!("{prefix}/models"),
                    format!("{prefix}{}", api.path())
                ],
                "{suffix} {api:?}"
            );
        }
    }
}

// ---- status

#[tokio::test]
async fn status_pings_responses() {
    let (base, seen) = serve(|_, _| {
        (
            200,
            JSON,
            json!({"id": "r", "status": "completed", "output": []}).to_string(),
        )
    })
    .await;
    let st = harness(test_config(&base)).status().await;
    assert!(st.installed && st.authenticated, "{st:?}");
    assert_eq!((st.provider.as_str(), st.model_count), ("OpenAI", 1));
    assert_eq!(seen.lock()[0].path, "/v1/responses");

    let (base, _) = serve(|_, _| (401, "text/plain", "bad key".into())).await;
    let st = harness(test_config(&base)).status().await;
    assert!(!st.authenticated);
    assert_eq!(st.error, "401 Unauthorized: bad key");
}

#[tokio::test]
async fn status_without_models_pings_the_first_listed() {
    let (base, seen) = serve(|_, req| {
        if req.path == "/v1/models" {
            return (
                200,
                JSON,
                json!({"data": [{"id": "b"}, {"id": "a"}]}).to_string(),
            );
        }
        (
            200,
            JSON,
            json!({"id": "r", "status": "completed", "output": []}).to_string(),
        )
    })
    .await;
    let mut cfg = test_config(&base);
    cfg.models.clear();
    let st = harness(cfg).status().await;
    assert!(st.installed && st.authenticated, "{st:?}");
    assert_eq!(st.model_count, 2);
    let ping: serde_json::Value = serde_json::from_str(&seen.lock()[1].body).unwrap();
    assert_eq!(ping["model"], "a");

    let (base, _) = serve(|_, _| (404, "text/plain", "no models here".into())).await;
    let mut cfg = test_config(&base);
    cfg.models.clear();
    let st = harness(cfg).status().await;
    assert!(!st.authenticated);
    assert_eq!(st.error, "404 Not Found: no models here");
}

/// A draft is tested without touching the provider; a new config applies to
/// the next call and keeps the id.
#[tokio::test]
async fn drafts_and_reconfigure() {
    let (base, _) = serve(|_, req| match req.path.as_str() {
        "/v1/models" => (200, JSON, json!({"data": [{"id": "a"}]}).to_string()),
        _ => (401, "text/plain", "bad key".into()),
    })
    .await;
    let h = harness(CompatibleProvider {
        base_url: "http://127.0.0.1:1".into(),
        ..test_config("")
    });
    let mut draft = test_config(&base);
    draft.models.clear();
    let st = h.test_credentials(&draft).await;
    assert_eq!(st.problem, Some(Problem::NotSignedIn), "{st:?}");
    assert_eq!(h.config().base_url, "http://127.0.0.1:1");
    assert!(h.listed.lock().is_empty());

    let id = h.id().to_owned();
    draft.id = "other".into();
    h.reconfigure(CompatibleConfig {
        provider: draft,
        ..Default::default()
    });
    assert_eq!(h.models().await.unwrap().len(), 1);
    assert_eq!((h.id(), h.config().base_url), (id.as_str(), base));
}
