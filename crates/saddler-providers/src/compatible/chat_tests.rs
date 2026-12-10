//! Chat Completions wire, structured output and `/v1/models` tests.

use std::sync::Arc;
use std::time::Duration;

use saddler_core::{AgentEvent, ErrorKind, OutputSchema, Provider, Steer, SteerInbox, TurnRequest};
use serde_json::{Value, json};

use super::chat::{ChatStream, chat_messages, decode_chat_completion};
use super::config::CompatibleProvider as Config;
use super::sse::SseParser;
use super::tests::{FakeTools, context, harness, ok, serve, specs, test_config};
use super::types::{Event, assistant_text, function_call_item, function_output_item, user_text};
use super::*;

const JSON: &str = "application/json";
const SSE: &str = "text/event-stream";

fn chat_config(base: &str) -> Config {
    Config {
        api: CompatibleApi::ChatCompletions,
        ..test_config(base)
    }
}

fn frames(chunks: &[Value]) -> String {
    chunks
        .iter()
        .map(|c| format!("data: {c}\n\n"))
        .chain(["data: [DONE]\n\n".to_owned()])
        .collect()
}

fn delta(d: Value) -> Value {
    json!({"id": "chatcmpl-1", "choices": [{"index": 0, "delta": d, "finish_reason": null}]})
}

fn finish(reason: &str) -> Value {
    json!({"id": "chatcmpl-1", "choices": [{"index": 0, "delta": {}, "finish_reason": reason}]})
}

fn usage(prompt: i64, completion: i64, cached: i64) -> Value {
    json!({"id": "chatcmpl-1", "choices": [], "usage": {"prompt_tokens": prompt,
        "completion_tokens": completion, "total_tokens": prompt + completion,
        "prompt_tokens_details": {"cached_tokens": cached}}})
}

fn text_stream(text: &str) -> String {
    frames(&[
        delta(json!({"role": "assistant", "content": text})),
        finish("stop"),
    ])
}

fn calls_stream(calls: &[(&str, &str, &str)]) -> String {
    let mut chunks: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(i, (id, name, args))| {
            delta(
                json!({"tool_calls": [{"index": i, "id": id, "type": "function",
                "function": {"name": name, "arguments": args}}]}),
            )
        })
        .collect();
    chunks.push(finish("tool_calls"));
    frames(&chunks)
}

fn body(seen: &super::tests::http::Seen) -> Value {
    serde_json::from_str(&seen.body).unwrap()
}

// ---- fixtures

/// What a parsed stream amounts to, in the fixture's terms.
fn summarize(evs: &[Event]) -> Value {
    let cat = |t: &str| -> String {
        evs.iter()
            .filter(|e| e.r#type == t)
            .map(|e| e.delta.as_str())
            .collect()
    };
    let calls: Vec<Value> = evs
        .iter()
        .filter_map(|e| e.call.as_ref())
        .map(|c| json!({"call_id": c.call_id, "name": c.name, "arguments": c.arguments}))
        .collect();
    let term = evs
        .iter()
        .find(|e| e.r#type == "response.completed" || e.r#type == "response.incomplete");
    json!({
        "text": cat("response.output_text.delta"),
        "thinking": cat("response.reasoning_text.delta"),
        "calls": calls,
        "usage": term.and_then(|t| t.usage).map(|u| json!({"input": u.input_tokens,
            "output": u.output_tokens, "cached": u.cache_read_tokens, "total": u.total_tokens})),
        "terminal": term.map(|t| t.r#type.clone()),
        "error": evs.iter().map(|e| e.error_message.as_str()).collect::<String>(),
    })
}

fn want(c: &Value) -> Value {
    let mut w = c.clone();
    let o = w.as_object_mut().unwrap();
    for k in ["name", "source", "raw", "body"] {
        o.remove(k);
    }
    w
}

fn parse_stream(raw: &[u8], step: usize) -> Vec<Event> {
    let mut evs = Vec::new();
    let mut emit = |e| evs.push(e);
    let (mut sse, mut chat) = (SseParser::default(), ChatStream::default());
    for chunk in raw.chunks(step) {
        sse.push_data(chunk, &mut |p| chat.push(p, &mut emit));
    }
    sse.finish_data(&mut |p| chat.push(p, &mut emit));
    chat.finish(&mut emit);
    evs
}

#[test]
fn fixtures_parse() {
    let g: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/compatible/chat.json")).unwrap();
    for c in g["streams"].as_array().unwrap() {
        let raw = c["raw"].as_str().unwrap().as_bytes();
        for step in [raw.len().max(1), 7, 1] {
            assert_eq!(
                summarize(&parse_stream(raw, step)),
                want(c),
                "{} / {step}",
                c["name"]
            );
        }
    }
    for c in g["json"].as_array().unwrap() {
        let evs = decode_chat_completion(c["body"].as_str().unwrap().as_bytes()).unwrap();
        assert_eq!(summarize(&evs), want(c), "{}", c["name"]);
    }
    for bad in ["{}", "null", "[]", "<html>", r#"{"choices":{}}"#] {
        assert!(decode_chat_completion(bad.as_bytes()).is_err(), "{bad}");
    }
}

#[test]
fn messages_from_input() {
    let mut image = user_text("look");
    image.content.push(types::InputContent {
        r#type: "input_image".into(),
        image_url: "data:image/png;base64,AAAA".into(),
        ..Default::default()
    });
    let input = [
        user_text("hi"),
        image,
        assistant_text("checking"),
        function_call_item("c1", "Read", r#"{"file_path":"a"}"#),
        function_output_item("c1", "A"),
        function_call_item("c2", "Glob", ""),
        function_output_item("c2", "B"),
        function_output_item("orphan", "dropped"),
        function_call_item("c3", "Write", "{}"),
        user_text("next"),
    ];
    let msgs = chat_messages("sys", &input);
    assert_eq!(
        Value::Array(msgs),
        json!([
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "hi"},
            {"role": "user", "content": [
                {"type": "text", "text": "look"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
            ]},
            {"role": "assistant", "content": "checking", "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "Read", "arguments": r#"{"file_path":"a"}"#}},
                {"id": "c2", "type": "function", "function": {"name": "Glob", "arguments": "{}"}},
                {"id": "c3", "type": "function", "function": {"name": "Write", "arguments": "{}"}},
            ]},
            {"role": "tool", "tool_call_id": "c1", "content": "A"},
            {"role": "tool", "tool_call_id": "c2", "content": "B"},
            {"role": "tool", "tool_call_id": "c3", "content": ""},
            {"role": "user", "content": "next"},
        ])
    );
    assert_eq!(
        Value::Array(chat_messages("", &[function_output_item("x", "y")])),
        json!([])
    );
}

// ---- harness over Chat Completions

#[tokio::test]
async fn text_reasoning_and_usage() {
    let (base, seen) = serve(|_, _| {
        let s = frames(&[
            delta(json!({"role": "assistant", "reasoning_content": "hm"})),
            delta(json!({"reasoning": "m"})),
            delta(json!({"content": "Hel"})),
            delta(json!({"content": "lo"})),
            finish("stop"),
            usage(100, 7, 60),
        ]);
        (200, SSE, s)
    })
    .await;
    let p = harness(chat_config(&base));
    let (cx, events, _) = context(None);
    let res = p
        .run_turn(
            TurnRequest {
                model: "gpt-5".into(),
                prompt: "go".into(),
                system_prompt: "be brief".into(),
                include_partials: true,
                ..Default::default()
            },
            cx,
        )
        .await
        .unwrap();
    assert_eq!(res.text, "Hello");
    assert_eq!(res.session_id, "chatcmpl-1");
    assert_eq!(
        (
            res.usage.input_tokens,
            res.usage.output_tokens,
            res.usage.cache_read_tokens
        ),
        (40, 7, 60)
    );
    let evs = events.lock().clone();
    let deltas: Vec<String> = evs
        .iter()
        .filter_map(|e| match e {
            AgentEvent::TextDelta { text, .. } => Some(format!("t:{text}")),
            AgentEvent::ThinkingDelta { text, .. } => Some(format!("r:{text}")),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, ["r:hm", "r:m", "t:Hel", "t:lo"]);
    assert!(
        evs.iter()
            .any(|e| matches!(e, AgentEvent::Thinking { text, .. } if text == "hmm"))
    );
    let s = seen.lock()[0].clone();
    assert_eq!(s.path, "/v1/chat/completions");
    assert_eq!(s.header("authorization"), "Bearer sk-test");
    assert_eq!(s.header("accept"), "text/event-stream");
    let b = body(&s);
    assert_eq!(b["stream"], true);
    assert_eq!(b["stream_options"], json!({"include_usage": true}));
    assert_eq!(b["messages"][0]["role"], "system");
    assert!(
        b["messages"][0]["content"]
            .as_str()
            .unwrap()
            .ends_with("be brief")
    );
    assert_eq!(b["messages"][1], json!({"role": "user", "content": "go"}));
    assert!(b.get("tools").is_none() && b.get("input").is_none());
}

#[tokio::test]
async fn parallel_tool_calls_by_index() {
    let (base, seen) = serve(|n, _| {
        if n == 0 {
            let s = frames(&[
                delta(json!({"tool_calls": [{"index": 0, "id": "call_a", "type": "function",
                    "function": {"name": "Read", "arguments": ""}}]})),
                delta(json!({"tool_calls": [{"index": 1, "id": "call_b", "type": "function",
                    "function": {"name": "Glob", "arguments": "{\"pattern\""}}]})),
                delta(json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"file_path\":\"a\"}"}}]})),
                delta(json!({"tool_calls": [{"index": 1, "function": {"arguments": ":\"*\"}"}}]})),
                finish("tool_calls"),
            ]);
            return (200, SSE, s);
        }
        (200, SSE, text_stream("done"))
    })
    .await;
    let p = harness(chat_config(&base));
    let tools = FakeTools::answering(&["Read", "Glob"], "ok");
    let (cx, _, _) = context(Some(tools.clone()));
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
    let mut calls = tools.calls.lock().clone();
    calls.sort();
    assert_eq!(
        calls,
        [
            ("Glob".to_owned(), r#"{"pattern":"*"}"#.to_owned()),
            ("Read".to_owned(), r#"{"file_path":"a"}"#.to_owned()),
        ]
    );
    let first = body(&seen.lock()[0]);
    assert_eq!(
        first["tools"][0],
        json!({"type": "function", "function": {"name": "Read", "description": "Read tool",
            "parameters": {"type": "object"}}})
    );
    let second = body(&seen.lock()[1]);
    let msgs = second["messages"].as_array().unwrap();
    let n = msgs.len();
    assert_eq!(
        msgs[n - 3]["tool_calls"],
        json!([
            {"id": "call_a", "type": "function", "function": {"name": "Read", "arguments": r#"{"file_path":"a"}"#}},
            {"id": "call_b", "type": "function", "function": {"name": "Glob", "arguments": r#"{"pattern":"*"}"#}},
        ])
    );
    assert_eq!(
        msgs[n - 2],
        json!({"role": "tool", "tool_call_id": "call_a", "content": "ok"})
    );
    assert_eq!(msgs[n - 1]["tool_call_id"], "call_b");
}

#[tokio::test]
async fn json_reply_fallback() {
    let (base, _) = serve(|n, _| {
        if n == 0 {
            let b = json!({"id": "c1", "object": "chat.completion", "choices": [{"index": 0,
                "message": {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1",
                "type": "function", "function": {"name": "Read", "arguments": "{}"}}]},
                "finish_reason": "tool_calls"}]});
            return (200, JSON, b.to_string());
        }
        let b = json!({"id": "c2", "choices": [{"index": 0, "message": {"role": "assistant",
            "content": "json done"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}});
        (200, JSON, b.to_string())
    })
    .await;
    let p = harness(chat_config(&base));
    let tools = FakeTools::answering(&["Read"], "x");
    let (cx, _, _) = context(Some(tools.clone()));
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
    assert_eq!(res.text, "json done");
    assert_eq!(res.usage.output_tokens, 2);
    assert_eq!(tools.called(), ["Read"]);
}

async fn chat_err(status: u16, ct: &'static str, body: String) -> (String, Arc<FakeTools>) {
    let (base, _) = serve(move |_, _| (status, ct, body.clone())).await;
    let p = harness(chat_config(&base));
    let tools = FakeTools::answering(&["Write"], "wrote");
    let (cx, _, _) = context(Some(tools.clone()));
    let err = p
        .run_turn(
            TurnRequest {
                model: "gpt-5".into(),
                prompt: "go".into(),
                ..Default::default()
            },
            cx,
        )
        .await
        .unwrap_err();
    (err.message, tools)
}

#[tokio::test]
async fn chat_errors() {
    let (msg, _) = chat_err(401, "text/plain", "nope\n".into()).await;
    assert_eq!(msg, "chat completions 401 Unauthorized: nope");

    let s = frames(&[
        delta(json!({"content": "a"})),
        json!({"error": {"message": "rate limited"}}),
    ]);
    let (msg, _) = chat_err(200, SSE, s).await;
    assert_eq!(msg, "chat completions: rate limited");

    let (msg, _) = chat_err(
        200,
        SSE,
        "data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n".into(),
    )
    .await;
    assert_eq!(msg, "chat completions: stream ended before completion");

    let s = frames(&[
        delta(
            json!({"tool_calls": [{"index": 0, "id": "c", "function": {"name": "Write", "arguments": "{}"}}]}),
        ),
        finish("length"),
    ]);
    let (msg, tools) = chat_err(200, SSE, s).await;
    assert_eq!(
        msg,
        "the model hit its output limit before finishing the reply"
    );
    assert!(tools.called().is_empty(), "a cut-off round runs no tools");

    let (msg, _) = chat_err(200, SSE, frames(&[finish("content_filter")])).await;
    assert!(msg.contains("content filter"), "{msg}");

    let (msg, _) = chat_err(200, JSON, "{}".into()).await;
    assert_eq!(
        msg,
        "chat completions decode: not a Chat Completions object"
    );

    let (msg, _) = chat_err(
        200,
        JSON,
        json!({"error": {"message": "bad model"}}).to_string(),
    )
    .await;
    assert_eq!(msg, "chat completions: bad model");
}

#[tokio::test]
async fn cancel_during_a_tool() {
    let body = calls_stream(&[("c1", "Bash", "{}"), ("c2", "Write", "{}")]);
    let (base, seen) = serve(move |_, _| (200, SSE, body.clone())).await;
    let p = harness(chat_config(&base));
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
    let (cx, _, cancel) = context(Some(tools.clone()));
    tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_secs(5), started.recv()).await;
        cancel.cancel();
    });
    let err = p
        .run_turn(
            TurnRequest {
                model: "gpt-5".into(),
                prompt: "go".into(),
                ..Default::default()
            },
            cx,
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Canceled, "{err}");
    assert_eq!(tools.called(), ["Bash"]);
    assert_eq!(seen.lock().len(), 1);
}

#[tokio::test]
async fn steer_becomes_a_user_message() {
    let (base, seen) = serve(|n, _| {
        if n == 0 {
            return (200, SSE, calls_stream(&[("c1", "Read", "{}")]));
        }
        (200, SSE, text_stream("ok"))
    })
    .await;
    let p = harness(chat_config(&base));
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let (steer, ack) = Steer::new("also this", None);
    tx.send(steer).await.unwrap();
    let (mut cx, _, _) = context(Some(FakeTools::answering(&["Read"], "x")));
    cx.steer = Some(SteerInbox(rx));
    p.run_turn(
        TurnRequest {
            model: "gpt-5".into(),
            prompt: "go".into(),
            ..Default::default()
        },
        cx,
    )
    .await
    .unwrap();
    assert!(ack.await.unwrap());
    let second = body(&seen.lock()[1]);
    let last = second["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(last, json!({"role": "user", "content": "also this"}));
}

#[tokio::test]
async fn chat_flag_wires() {
    let (base, seen) = serve(|_, _| (200, SSE, text_stream("ok"))).await;
    let mut cfg = chat_config(&base);
    cfg.models[0].flags = [
        compatible_flag_preset("openai-chat"),
        compatible_flag_preset("openai"),
    ]
    .concat();
    cfg.models[0].flags[2].id = "effort-r".into();
    cfg.models[0].flags[3].id = "verbosity-r".into();
    let p = harness(cfg);
    let (cx, _, _) = context(None);
    p.run_turn(
        TurnRequest {
            model: "gpt-5".into(),
            prompt: "go".into(),
            flags: [
                ("effort", "high"),
                ("verbosity", "low"),
                ("effort-r", "low"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect(),
            ..Default::default()
        },
        cx,
    )
    .await
    .unwrap();
    let b = body(&seen.lock()[0]);
    assert_eq!(
        (&b["reasoning_effort"], &b["verbosity"]),
        (&json!("high"), &json!("low"))
    );
    assert!(
        b.get("reasoning").is_none() && b.get("text").is_none(),
        "{b}"
    );
}

// ---- structured output

fn schema() -> OutputSchema {
    OutputSchema {
        name: "answer".into(),
        schema: json!({"type": "object", "properties": {"answer": {"type": "integer"}},
            "required": ["answer"], "additionalProperties": false}),
    }
}

async fn structured(cfg: Config, req: TurnRequest) -> Result<TurnResult, ProviderError> {
    let (cx, _, _) = context(Some(FakeTools::answering(&["Read"], "x")));
    harness(cfg).run_turn(req, cx).await
}

async fn structured_no_tools(cfg: Config, req: TurnRequest) -> Result<TurnResult, ProviderError> {
    let (cx, _, _) = context(None);
    harness(cfg).run_turn(req, cx).await
}

fn schema_req() -> TurnRequest {
    TurnRequest {
        model: "gpt-5".into(),
        prompt: "19 + 23?".into(),
        output_schema: Some(schema()),
        ..Default::default()
    }
}

fn has_schema(b: &Value) -> bool {
    b.get("response_format").is_some() || b.pointer("/text/format").is_some()
}

/// Answers like LM Studio: 400 when a body pairs tools with a schema.
fn strict(
    answer: impl Fn(usize, &Value) -> (u16, &'static str, String) + Send + Sync + 'static,
) -> impl Fn(usize, &super::tests::http::Seen) -> (u16, &'static str, String) + Send + Sync + 'static
{
    move |n, seen| {
        let b = body(seen);
        if b.get("tools").is_some() && has_schema(&b) {
            let msg = "Cannot use response_format or json_schema with tools.";
            return (400, JSON, json!({"error": msg}).to_string());
        }
        answer(n, &b)
    }
}

fn responses_text(text: &str) -> String {
    json!({"id": "r1", "status": "completed", "output": [{"type": "message",
        "content": [{"type": "output_text", "text": text}]}]})
    .to_string()
}

fn responses_call() -> String {
    json!({"id": "r0", "status": "completed", "output": [{"type": "function_call",
        "call_id": "c1", "name": "Read", "arguments": "{}"}]})
    .to_string()
}

#[tokio::test]
async fn structured_output_chat_with_tools() {
    let (base, seen) = serve(strict(|n, _| {
        if n == 0 {
            return (200, SSE, calls_stream(&[("c1", "Read", "{}")]));
        }
        (
            200,
            SSE,
            text_stream("```json\n{\n  \"answer\": 42\n}\n```"),
        )
    }))
    .await;
    let res = structured(chat_config(&base), schema_req()).await.unwrap();
    assert_eq!(res.structured_output, Some(json!({"answer": 42})));
    assert!(res.text.contains("42"));
    let seen = seen.lock();
    assert_eq!(seen.len(), 2, "a JSON answer needs no extra round");
    assert!(seen.iter().all(|s| !has_schema(&body(s))));
}

#[tokio::test]
async fn structured_output_chat_extra_round() {
    let (base, seen) = serve(strict(|n, _| match n {
        0 => (200, SSE, calls_stream(&[("c1", "Read", "{}")])),
        1 => (200, SSE, text_stream("The answer is 42.")),
        _ => (200, SSE, text_stream("{\"answer\": 42}")),
    }))
    .await;
    let res = structured(chat_config(&base), schema_req()).await.unwrap();
    assert_eq!(res.structured_output, Some(json!({"answer": 42})));
    let seen = seen.lock();
    assert_eq!(seen.len(), 3);
    for s in &seen[..2] {
        let b = body(s);
        assert!(b.get("tools").is_some() && !has_schema(&b), "{b}");
    }
    let last = body(&seen[2]);
    assert!(last.get("tools").is_none(), "{last}");
    assert_eq!(
        last["response_format"],
        json!({"type": "json_schema", "json_schema": {"name": "answer",
            "schema": schema().schema, "strict": true}})
    );
    let msgs = last["messages"].as_array().unwrap();
    assert_eq!(msgs.last().unwrap()["role"], "user");
    assert!(msgs.iter().any(|m| m["role"] == "tool"), "{last}");
}

#[tokio::test]
async fn structured_output_responses_extra_round() {
    let (base, seen) = serve(strict(|n, _| match n {
        0 => (200, JSON, responses_call()),
        1 => (200, JSON, responses_text("Forty-two.")),
        _ => (200, JSON, responses_text("{\"answer\":42}")),
    }))
    .await;
    let res = structured(test_config(&base), schema_req()).await.unwrap();
    assert_eq!(res.structured_output, Some(json!({"answer": 42})));
    let seen = seen.lock();
    assert_eq!(seen.len(), 3);
    for s in &seen[..2] {
        let b = body(s);
        assert!(b.get("tools").is_some() && !has_schema(&b), "{b}");
    }
    let last = body(&seen[2]);
    assert!(last.get("tools").is_none(), "{last}");
    assert_eq!(
        last["text"]["format"],
        json!({"type": "json_schema", "name": "answer", "schema": schema().schema,
            "strict": true})
    );
}

#[tokio::test]
async fn structured_output_responses_with_tools() {
    let (base, seen) = serve(strict(|n, _| match n {
        0 => (200, JSON, responses_call()),
        _ => (200, JSON, responses_text("{\"answer\":42}")),
    }))
    .await;
    let res = structured(test_config(&base), schema_req()).await.unwrap();
    assert_eq!(res.structured_output, Some(json!({"answer": 42})));
    assert_eq!(seen.lock().len(), 2);
}

#[tokio::test]
async fn structured_output_responses() {
    let (base, seen) = serve(|_, _| (200, JSON, responses_text("{\"answer\":42}"))).await;
    let mut req = schema_req();
    req.flags = [("verbosity".to_owned(), "low".to_owned())]
        .into_iter()
        .collect();
    let res = structured_no_tools(test_config(&base), req).await;
    assert_eq!(res.unwrap().structured_output, Some(json!({"answer": 42})));
    assert_eq!(
        body(&seen.lock()[0])["text"],
        json!({"format": {"type": "json_schema", "name": "answer", "schema": schema().schema,
            "strict": true}, "verbosity": "low"})
    );
}

#[tokio::test]
async fn structured_output_rejects_non_json() {
    let (base, seen) = serve(|_, _| (200, SSE, text_stream("The answer is 42."))).await;
    let res = structured_no_tools(chat_config(&base), schema_req()).await;
    let err = res.unwrap_err();
    assert!(
        err.message
            .starts_with("structured output: the reply is not valid JSON"),
        "{err}"
    );
    assert_eq!(err.partial.text, "The answer is 42.");
    assert_eq!(seen.lock().len(), 1, "no extra round without tools");
    assert!(has_schema(&body(&seen.lock()[0])));

    let (base, seen) = serve(|_, _| (200, SSE, text_stream("still prose"))).await;
    let err = structured(chat_config(&base), schema_req())
        .await
        .unwrap_err();
    assert!(err.message.starts_with("structured output"), "{err}");
    assert_eq!(err.partial.text, "still prosestill prose");
    assert_eq!(seen.lock().len(), 2, "one extra round, then the turn fails");

    let (base, seen) = serve(|_, _| (200, SSE, text_stream("plain"))).await;
    let res = structured(
        chat_config(&base),
        TurnRequest {
            output_schema: None,
            ..schema_req()
        },
    )
    .await;
    assert_eq!(res.unwrap().structured_output, None);
    assert!(body(&seen.lock()[0]).get("response_format").is_none());
}

#[test]
fn caps_structured_output() {
    assert!(harness(test_config("http://x")).caps().structured_output);
}

// ---- models and ping

#[tokio::test]
async fn list_models_sends_auth_and_parses() {
    let (base, seen) = serve(|_, _| {
        (
            200,
            JSON,
            json!({"object": "list", "data": [{"id": "z"}, {"id": "a",
            "context_length": 8192}]})
            .to_string(),
        )
    })
    .await;
    let mut cfg = test_config(&base);
    cfg.extra_headers.insert("X-Extra".into(), "1".into());
    let models = Client::new(&cfg).list_models().await.unwrap();
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["a", "z"]);
    assert_eq!(models[0].context_window, 8192);
    let s = seen.lock()[0].clone();
    assert_eq!(s.path, "/v1/models");
    assert_eq!(
        (s.header("authorization"), s.header("x-extra")),
        ("Bearer sk-test".to_owned(), "1".to_owned())
    );

    let (base, _) = serve(|_, _| (401, "text/plain", "bad key".into())).await;
    let err = Client::new(&test_config(&base))
        .list_models()
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "401 Unauthorized: bad key");
}

#[tokio::test]
async fn provider_models_prefer_config_then_server() {
    let (base, seen) = serve(|_, _| {
        (
            200,
            JSON,
            json!([{"id": "srv", "name": "Server"}]).to_string(),
        )
    })
    .await;
    let p = harness(test_config(&base));
    let got = p.models().await.unwrap();
    assert_eq!(got[0].model_ref, "openai/gpt-5");
    assert!(seen.lock().is_empty(), "configured models need no request");

    let mut cfg = test_config(&base);
    cfg.models.clear();
    let p = harness(cfg);
    assert!(p.cached_models().is_empty());
    let got = p.models().await.unwrap();
    assert_eq!(
        (got[0].model_ref.as_str(), got[0].label.as_str()),
        ("openai/srv", "Server")
    );
    assert_eq!(p.cached_models(), got);
    assert_eq!(p.model_label("srv"), "Server");

    let (bad, _) = serve(|_, _| (500, "text/plain", "down".into())).await;
    let mut cfg = test_config(&bad);
    cfg.models.clear();
    let p = harness(cfg);
    assert!(p.models().await.unwrap_err().message.contains("down"));
}

async fn chat_ping(answer: (u16, &'static str, String)) -> Result<(), String> {
    let (base, seen) = serve(move |_, _| answer.clone()).await;
    let r = Client::new(&chat_config(&base)).ping("gpt-5").await;
    let s = seen.lock()[0].clone();
    assert_eq!(s.path, "/v1/chat/completions");
    assert_eq!(body(&s)["max_completion_tokens"], 16);
    r.map_err(|e| e.to_string())
}

#[tokio::test]
async fn chat_ping_cases() {
    let reply = |reason: &str| {
        json!({"id": "c", "choices": [{"index": 0, "message": {"role": "assistant",
            "content": ""}, "finish_reason": reason}]})
        .to_string()
    };
    chat_ping((200, JSON, reply("stop"))).await.unwrap();
    chat_ping((200, JSON, reply("length"))).await.unwrap();
    assert_eq!(
        chat_ping((404, "text/plain", "no".into()))
            .await
            .unwrap_err(),
        "404 Not Found: no"
    );
    assert_eq!(
        chat_ping((
            200,
            JSON,
            json!({"error": {"message": "model not found"}}).to_string()
        ))
        .await
        .unwrap_err(),
        "model not found"
    );
    let err = chat_ping((
        200,
        JSON,
        json!({"id": "r", "status": "completed", "output": []}).to_string(),
    ))
    .await
    .unwrap_err();
    assert!(err.starts_with("not a Chat Completions body"), "{err}");
}

#[tokio::test]
async fn status_pings_chat() {
    let (base, seen) = serve(|_, _| {
        (
            200,
            JSON,
            json!({"choices": [{"message": {"content": "pong"}, "finish_reason": "stop"}]})
                .to_string(),
        )
    })
    .await;
    let st = harness(chat_config(&base)).status().await;
    assert!(st.authenticated, "{st:?}");
    assert_eq!(seen.lock()[0].path, "/v1/chat/completions");
}

#[test]
fn client_endpoint_per_api() {
    let mut c = Client::new(&chat_config("https://x/"));
    assert_eq!(c.endpoint(), "https://x/v1/chat/completions");
    c.api = CompatibleApi::Responses;
    assert_eq!(c.endpoint(), "https://x/v1/responses");
}
