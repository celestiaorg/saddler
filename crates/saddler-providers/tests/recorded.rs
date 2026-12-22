//! Recorded provider streams through `saddler_store::Recorder` into a
//! `MemoryStore`: each turn is parsed by the provider's own code, then the
//! stored transcript's shape is checked (roles, block types, tool pairing,
//! nesting, completion, usage, provider ref).
//!
//! Claude turns are stitched from `fixtures/claude/stream.json` corpus lines
//! (by index) plus `structured_output.jsonl`; a few frames the corpus lacks
//! are written inline in the same shape.

#[path = "support/http.rs"]
#[allow(dead_code)]
mod http;
#[path = "support/mod.rs"]
#[allow(dead_code)]
mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use saddler_core::{
    AgentEvent, ContentBlock, ContextUsageTracker, EventSink, Message, OutputSchema, Provider,
    Role, SessionId, StreamStatus, TokenUsage, ToolCallMeta, ToolHost, ToolOutcome, ToolSpec,
    TurnContext, TurnRequest,
};
use saddler_store::memory::MemoryStore;
use saddler_store::{NewMessage, NewSession, Recorder, Session, SessionStatus, SessionStore};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

type Shape<'a> = &'a [(Role, &'a [&'a str])];

const GO: (Role, &[&str]) = (Role::User, &["text"]);
const A: Role = Role::Assistant;
const U: Role = Role::User;

struct Stored {
    t: Vec<Message>,
    session: Session,
}

async fn open() -> (Arc<MemoryStore>, SessionId) {
    let store = Arc::new(MemoryStore::new());
    let s = store
        .create_session(NewSession {
            scope: "t".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    store
        .append_message(
            &s.id,
            NewMessage {
                role: Role::User,
                stream_status: StreamStatus::Complete,
                content: vec![ContentBlock::text("go")],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    (store, s.id)
}

async fn close(store: Arc<MemoryStore>, id: &SessionId, rec: &Recorder) -> Stored {
    rec.finish().await.unwrap();
    let session = store.get_session(id).await.unwrap().unwrap();
    assert_eq!(session.status, SessionStatus::Idle);
    Stored {
        t: store.transcript(id).await.unwrap(),
        session,
    }
}

/// Parser-level events through the context tracker, as the provider's
/// emitter does, into a recorder.
async fn record(provider: &str, evs: Vec<AgentEvent>, tracked: bool) -> Stored {
    let (store, id) = open().await;
    let rec = Recorder::new(store.clone(), &id, provider, "m");
    let mut tracker = ContextUsageTracker::default();
    for mut ev in evs {
        if tracked {
            tracker.observe(&mut ev);
        }
        rec.emit(ev);
    }
    close(store, &id, &rec).await
}

impl Stored {
    fn assert_shape(&self, want: Shape) {
        let got: Vec<(Role, Vec<&str>)> = self
            .t
            .iter()
            .map(|m| {
                (
                    m.role,
                    m.content.iter().map(|b| b.r#type.as_str()).collect(),
                )
            })
            .collect();
        let want: Vec<(Role, Vec<&str>)> = want.iter().map(|(r, b)| (*r, b.to_vec())).collect();
        assert_eq!(got, want);
    }

    fn blocks(&self) -> impl Iterator<Item = &ContentBlock> {
        self.t.iter().flat_map(|m| &m.content)
    }

    /// Every tool_result answers an earlier tool_use's minted id. Returns
    /// (provider id, parent, is_error) per result, in order.
    fn pairs(&self) -> Vec<(String, String, bool)> {
        let mut uses = Vec::new();
        let mut out = Vec::new();
        for b in self.blocks() {
            if let Some(u) = b.as_tool_use() {
                assert_ne!(u.id, u.provider_tool_use_id, "internal id is minted");
                assert!(!uses.iter().any(|(id, _)| *id == u.id), "duplicate id");
                uses.push((u.id, u.provider_tool_use_id));
            }
            if let Some(r) = b.as_tool_result() {
                let Some((_, provider)) = uses.iter().find(|(id, _)| *id == r.tool_use_id) else {
                    panic!("orphan result {:?}", r.tool_use_id)
                };
                out.push((provider.clone(), b.parent_tool_use_id(), r.is_error));
            }
        }
        out
    }

    fn tool_use_parents(&self) -> Vec<(String, String)> {
        self.blocks()
            .filter_map(|b| b.as_tool_use())
            .map(|u| (u.provider_tool_use_id, u.parent_tool_use_id))
            .collect()
    }

    fn texts(&self) -> Vec<String> {
        self.blocks()
            .filter_map(|b| b.as_text())
            .map(|t| t.text)
            .collect()
    }

    fn last(&self) -> &Message {
        self.t.last().unwrap()
    }

    /// The last message carries the turn end; the rest completed plainly.
    fn assert_end(&self, status: StreamStatus, duration_ms: i64) {
        let (last, rest) = self.t.split_last().unwrap();
        assert_eq!(
            (last.stream_status, last.duration_ms),
            (status, duration_ms)
        );
        for m in rest {
            assert_eq!(m.stream_status, StreamStatus::Complete);
            assert_eq!(
                (m.duration_ms, &m.usage),
                (0, &TokenUsage::default()),
                "only the last message carries the turn end"
            );
        }
    }

    fn provider_ref(&self) -> &str {
        self.session.provider_ref.as_deref().unwrap_or_default()
    }
}

fn usage(input: i64, output: i64, cache_read: i64, cache_creation: i64) -> (i64, i64, i64, i64) {
    (input, output, cache_read, cache_creation)
}

fn usage_of(m: &Message) -> (i64, i64, i64, i64) {
    let u = &m.usage;
    usage(
        u.input_tokens,
        u.output_tokens,
        u.cache_read_tokens,
        u.cache_creation_tokens,
    )
}

// ---- Claude

fn corpus(i: usize) -> String {
    static ROWS: std::sync::OnceLock<Vec<Value>> = std::sync::OnceLock::new();
    let rows = ROWS
        .get_or_init(|| serde_json::from_str(include_str!("fixtures/claude/stream.json")).unwrap());
    rows[i]["line"].as_str().unwrap().to_owned()
}

async fn claude(lines: &[String]) -> Stored {
    use saddler_providers::claude::stream::{ApiErrorLatch, parse_line};
    let mut latch = ApiErrorLatch::default();
    let mut evs = Vec::new();
    for l in lines {
        let mut frame = parse_line(l.as_bytes()).unwrap_or_default();
        latch.observe(l.as_bytes(), &mut frame);
        evs.extend(frame);
    }
    record("claude", evs, true).await
}

fn lines(idx: &[usize]) -> Vec<String> {
    idx.iter().map(|&i| corpus(i)).collect()
}

#[tokio::test]
async fn claude_tools_and_thinking() {
    // init, text + Edit, its result, thinking tick, redacted thinking,
    // thinking + text, success.
    let s = claude(&lines(&[0, 3, 21, 6, 5, 4, 28])).await;
    s.assert_shape(&[
        GO,
        (A, &["text", "tool_use"]),
        (U, &["tool_result"]),
        (A, &["thinking", "thinking", "text"]),
    ]);
    assert_eq!(s.pairs(), [("toolu_1".into(), String::new(), false)]);
    let thinking: Vec<_> = s.blocks().filter_map(|b| b.as_thinking()).collect();
    assert_eq!(
        (thinking[0].signature.as_str(), thinking[0].estimated_tokens),
        ("EtoCC", 88)
    );
    assert_eq!(thinking[1].thinking, "weigh options");
    s.assert_end(StreamStatus::Complete, 4200);
    assert_eq!(s.t[1].model, "m");
    assert_eq!(s.t[1].provider, "claude");
    assert_eq!(s.provider_ref(), "sess-abc");
}

#[tokio::test]
async fn claude_cancelled_mid_stream_keeps_partial_text() {
    let delta = |t: &str| {
        json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": t},
            },
        })
        .to_string()
    };
    // init, text + Edit, its result, then two deltas and no assistant or
    // result frame.
    let mut l = lines(&[0, 3, 21]);
    l.extend([delta("Hel"), delta("lo")]);
    let s = claude(&l).await;
    s.assert_shape(&[
        GO,
        (A, &["text", "tool_use"]),
        (U, &["tool_result"]),
        (A, &["text"]),
    ]);
    assert_eq!(s.texts().last().unwrap(), "Hello");
}

#[tokio::test]
async fn claude_parallel_tools() {
    let mut l = lines(&[0, 114]);
    l.push(r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"y","content":"reported"},{"type":"tool_result","tool_use_id":"x","content":"ok","is_error":true}]}}"#.into());
    l.extend(lines(&[56, 28]));
    let s = claude(&l).await;
    s.assert_shape(&[
        GO,
        (A, &["tool_use", "tool_use"]),
        (U, &["tool_result", "tool_result"]),
        (A, &["text"]),
    ]);
    assert_eq!(
        s.pairs(),
        [
            ("y".into(), String::new(), false),
            ("x".into(), String::new(), true)
        ]
    );
    s.assert_end(StreamStatus::Complete, 4200);
}

#[tokio::test]
async fn claude_subagent_nesting_and_error_result() {
    // Task, nested thinking tick, nested text + Grep, nested result, nested
    // thinking, the Task's result, top-level text, error_max_turns.
    let mut l = lines(&[106, 100, 96, 97, 104]);
    l.push(r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_task_1","content":[{"type":"text","text":"Found src/PR.svelte"}]}]}}"#.into());
    l.extend(lines(&[56, 38]));
    let s = claude(&l).await;
    s.assert_shape(&[
        GO,
        (A, &["tool_use", "text", "tool_use"]),
        (U, &["tool_result"]),
        (A, &["thinking"]),
        (U, &["tool_result"]),
        (A, &["text"]),
    ]);
    let task = "toolu_task_1".to_owned();
    assert_eq!(
        s.tool_use_parents(),
        [
            (task.clone(), String::new()),
            ("t_nested".into(), task.clone())
        ]
    );
    assert_eq!(
        s.pairs(),
        [
            ("t_nested".into(), task.clone(), false),
            (task.clone(), String::new(), false)
        ]
    );
    assert_eq!(s.t[1].content[1].parent_tool_use_id(), task);
    let nested_think = &s.t[3].content[0];
    assert_eq!(nested_think.parent_tool_use_id(), task);
    assert_eq!(nested_think.as_thinking().unwrap().estimated_tokens, 12);
    assert_eq!(s.t[5].content[0].parent_tool_use_id(), "");
    s.assert_end(StreamStatus::Error, 9000);
    assert_eq!(s.provider_ref(), "sess-xyz");
}

#[tokio::test]
async fn claude_compaction() {
    // compact_started (live only), compact_boundary, text, success.
    let s = claude(&lines(&[0, 49, 43, 56, 28])).await;
    s.assert_shape(&[GO, (A, &["compact", "text"])]);
    let c = s.t[1].content[0].as_compact().unwrap();
    assert_eq!((c.status.as_str(), c.trigger.as_str()), ("done", "auto"));
    s.assert_end(StreamStatus::Complete, 4200);
}

#[tokio::test]
async fn claude_fallback_retracts_the_refused_frame() {
    let mut l = lines(&[0]);
    l.push(r#"{"type":"assistant","uuid":"fable-frame","message":{"model":"claude-fable-5","content":[{"type":"text","text":"refused draft"}]}}"#.into());
    // model_refusal_fallback, then the superseding frame.
    l.extend(lines(&[63, 57, 28]));
    let s = claude(&l).await;
    s.assert_shape(&[GO, (A, &["fallback", "text"])]);
    let f = s.t[1].content[0].as_fallback().unwrap();
    assert_eq!(
        (f.from.as_str(), f.to.as_str()),
        ("claude-fable-5", "claude-opus-4-8")
    );
    assert_eq!(s.texts(), ["go", "replacement"]);
    assert_eq!(s.t[1].model, "claude-opus-4-8");
    s.assert_end(StreamStatus::Complete, 4200);
}

#[tokio::test]
async fn claude_fallback_without_retraction_opens_a_message() {
    let s = claude(&lines(&[0, 56, 60, 28])).await;
    s.assert_shape(&[GO, (A, &["text"]), (A, &["fallback", "text"])]);
    assert_eq!(s.t[1].model, "m");
    assert_eq!(s.t[2].model, "claude-opus-4-7");
}

#[tokio::test]
async fn claude_structured_output() {
    let l: Vec<String> = include_str!("fixtures/claude/structured_output.jsonl")
        .lines()
        .map(String::from)
        .collect();
    let s = claude(&l).await;
    s.assert_shape(&[
        GO,
        (A, &["tool_use"]),
        (U, &["tool_result"]),
        (A, &["text"]),
    ]);
    assert_eq!(s.pairs(), [("toolu_1".into(), String::new(), false)]);
    assert_eq!(s.texts(), ["go", r#"{"answer":5}"#]);
    s.assert_end(StreamStatus::Complete, 875);
    assert_eq!(usage_of(s.last()), usage(2, 24, 0, 4147));
    assert_eq!(s.provider_ref(), "s1");
}

// ---- Codex: the real runner against a fake app-server replaying
// fixture notifications.

const CODEX_PRELUDE: &str = r#"id_of() { printf '%s' "$1" | sed -n 's/^{"method":"[^"]*","id":\([0-9][0-9]*\).*/\1/p'; }
reply() { printf '{"id":%s,"result":%s}\n' "$1" "$2"; }
next() { read -r line || exit 0; }
next; reply "$(id_of "$line")" '{}'
next
next; reply "$(id_of "$line")" '{"thread":{"id":"thr-1"}}'
next; reply "$(id_of "$line")" '{"turn":{"id":"turn-1"}}'
"#;

fn codex_fixture() -> &'static Value {
    static G: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    G.get_or_init(|| serde_json::from_str(include_str!("fixtures/codex/protocol.json")).unwrap())
}

fn codex_note(method: &str, params: Value) -> String {
    json!({"method": method, "params": params}).to_string()
}

/// A recorded `items` row as the notification it came from.
fn codex_item(i: usize) -> String {
    let row = &codex_fixture()["items"][i];
    let params = serde_json::from_str(row["params"].as_str().unwrap()).unwrap();
    codex_note(row["method"].as_str().unwrap(), params)
}

fn codex_usage(i: usize) -> String {
    let row = &codex_fixture()["usage"][i];
    let params = serde_json::from_str(row["params"].as_str().unwrap()).unwrap();
    codex_note("thread/tokenUsage/updated", params)
}

fn codex_done(status: &str) -> String {
    let mut turn = json!({"id": "turn-1", "status": status});
    if status == "failed" {
        turn["error"] = json!({"message": "quota exceeded"});
    }
    codex_note("turn/completed", json!({"turn": turn}))
}

async fn codex(notes: &[String], req: TurnRequest) -> Stored {
    use saddler_providers::codex::runner::{RunConfig, run};
    let dir = tempfile::tempdir().unwrap();
    let turn = dir.path().join("turn.jsonl");
    std::fs::write(&turn, notes.join("\n") + "\n").unwrap();
    let bin = dir.path().join("codex");
    support::write_executable(
        &bin,
        format!(
            "#!/bin/sh\n{CODEX_PRELUDE}cat '{}'\nwhile next; do :; done\n",
            turn.display()
        ),
    );
    let (store, id) = open().await;
    let rec = Arc::new(Recorder::new(store.clone(), &id, "codex", "gpt"));
    let cx = TurnContext::new(CancellationToken::new(), rec.clone());
    let rc = RunConfig {
        bin: bin.to_string_lossy().into_owned(),
        api_key: "sk-test".into(),
        home: dir.path().join("codex-home"),
        ..Default::default()
    };
    let req = TurnRequest {
        prompt: "go".into(),
        cwd: dir.path().into(),
        ..req
    };
    tokio::time::timeout(Duration::from_secs(10), run(rc, req, cx))
        .await
        .expect("turn hung")
        .unwrap();
    close(store, &id, &rec).await
}

#[tokio::test]
async fn codex_reasoning_parallel_tools_and_usage() {
    // reasoning; MCP call and shell overlapping; a file add; the reply.
    let notes = [
        codex_item(21),
        codex_item(0),
        codex_item(6),
        codex_item(7),
        codex_item(1),
        codex_item(10),
        codex_item(11),
        codex_usage(0),
        codex_item(18),
        codex_done("completed"),
    ];
    let s = codex(&notes, TurnRequest::default()).await;
    s.assert_shape(&[
        GO,
        (A, &["thinking", "tool_use", "tool_use"]),
        (U, &["tool_result", "tool_result"]),
        (A, &["tool_use"]),
        (U, &["tool_result"]),
        (A, &["text"]),
    ]);
    assert_eq!(
        s.pairs(),
        [
            ("c1".into(), String::new(), false),
            ("i1".into(), String::new(), false),
            ("f1".into(), String::new(), false)
        ]
    );
    assert_eq!(s.texts(), ["go", "Hello <world>"]);
    let last = s.last();
    assert_eq!(last.stream_status, StreamStatus::Complete);
    assert!(last.duration_ms >= 1);
    assert_eq!(usage_of(last), usage(1603, 870, 154_240, 0));
    assert_eq!(last.usage.context_window, 258_400);
    assert_eq!(s.provider_ref(), "thr-1");
}

#[tokio::test]
async fn codex_failed_turn() {
    let notes = [codex_item(2), codex_item(3), codex_done("failed")];
    let s = codex(&notes, TurnRequest::default()).await;
    s.assert_shape(&[GO, (A, &["tool_use"]), (U, &["tool_result"])]);
    assert_eq!(s.pairs(), [("i2".into(), String::new(), true)]);
    s.assert_end(StreamStatus::Error, 0);
}

#[tokio::test]
async fn codex_structured_output_is_not_duplicated() {
    let msg = |id: &str, text: &str| {
        codex_note(
            "item/completed",
            json!({"item": {"type": "agentMessage", "id": id, "text": text}}),
        )
    };
    let notes = [
        msg("m1", "Adding them up."),
        msg("m2", r#"{"answer":5}"#),
        codex_done("completed"),
    ];
    let req = TurnRequest {
        output_schema: Some(support::sum_schema()),
        ..Default::default()
    };
    let s = codex(&notes, req).await;
    s.assert_shape(&[GO, (A, &["text", "text"])]);
    assert_eq!(s.texts(), ["go", "Adding them up.", r#"{"answer":5}"#]);
}

// ---- ACP: recorded agent stdout through the turn state.

async fn acp(fixture: &str, agent: &str, sid: &str, servers: &[&str]) -> Stored {
    let evs = saddler_providers::acp::replay(fixture, agent, sid, servers);
    record(agent, evs, true).await
}

#[tokio::test]
async fn acp_opencode_turn() {
    let s = acp(
        include_str!("fixtures/acp/opencode_turn.jsonl"),
        "opencode",
        "ses_1",
        &["app"],
    )
    .await;
    let step: (Role, &[&str]) = (A, &["tool_use"]);
    let result: (Role, &[&str]) = (U, &["tool_result"]);
    s.assert_shape(&[
        GO,
        (A, &["thinking", "text", "tool_use"]),
        result,
        step,
        result,
        step,
        result,
        step,
        result,
        step,
        result,
        step,
        result,
        (A, &["text"]),
    ]);
    let errs: Vec<bool> = s.pairs().into_iter().map(|p| p.2).collect();
    assert_eq!(errs, [false, false, false, true, false, false]);
    let last = s.last();
    assert_eq!(last.stream_status, StreamStatus::Complete);
    assert_eq!(
        (last.usage.input_tokens, last.usage.context_window),
        (5300, 200_000),
        "the last footprint wins over the prompt reply's billing"
    );
    assert_eq!(s.provider_ref(), "opencode:ses_1");
}

#[tokio::test]
async fn acp_antigravity_turn_with_permission_request() {
    let s = acp(
        include_str!("fixtures/acp/antigravity_turn.jsonl"),
        "antigravity",
        "8c1f",
        &["app"],
    )
    .await;
    s.assert_shape(&[
        GO,
        (A, &["thinking", "tool_use"]),
        (U, &["tool_result"]),
        (A, &["tool_use"]),
        (U, &["tool_result"]),
        (A, &["tool_use"]),
        (U, &["tool_result"]),
        (A, &["tool_use"]),
        (U, &["tool_result"]),
        (A, &["text"]),
    ]);
    let ids: Vec<String> = s.pairs().into_iter().map(|p| p.0).collect();
    assert_eq!(ids.len(), 4);
    assert_eq!(ids[0], "c1");
    assert_eq!(s.texts(), ["go", "pong"]);
    assert_eq!(s.provider_ref(), "antigravity:8c1f");
}

#[tokio::test]
async fn acp_grok_text_only() {
    let s = acp(
        include_str!("fixtures/acp/grok_turn.jsonl"),
        "grok",
        "g1",
        &[],
    )
    .await;
    s.assert_shape(&[GO, (A, &["text"])]);
    assert_eq!(usage_of(s.last()), usage(100, 12, 800, 0));
    assert_eq!(s.provider_ref(), "grok:g1");
}

// ---- Cursor: recorded bridge frames through the turn fold.

async fn cursor(fold: &str) -> Stored {
    let g: Value = serde_json::from_str(include_str!("fixtures/cursor/engine.json")).unwrap();
    let f = &g["folds"][fold];
    let flags = f["flags"]
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                .collect()
        })
        .unwrap_or_default();
    let frames: Vec<&str> = f["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let evs = saddler_providers::cursor::replay_frames(
        "agent-1",
        f["model"].as_str().unwrap(),
        flags,
        f["partials"].as_bool().unwrap(),
        &frames,
    );
    record("cursor", evs, false).await
}

#[tokio::test]
async fn cursor_thinking_tools_and_unreported_call() {
    let s = cursor("tools").await;
    s.assert_shape(&[
        GO,
        (A, &["thinking", "tool_use"]),
        (U, &["tool_result"]),
        (A, &["tool_use"]),
        (U, &["tool_result"]),
        (A, &["text"]),
    ]);
    assert_eq!(
        s.pairs(),
        [
            ("c1".into(), String::new(), false),
            ("c2".into(), String::new(), true)
        ]
    );
    assert!(s.t[2].content[0].as_tool_result().unwrap().truncated);
    assert_eq!(s.texts(), ["go", "Done."]);
    s.assert_end(StreamStatus::Complete, 1500);
    assert_eq!(usage_of(s.last()), usage(667, 500, 1333, 0));
    assert_eq!(s.provider_ref(), "agent-1");
}

#[tokio::test]
async fn cursor_compaction() {
    let s = cursor("compact").await;
    s.assert_shape(&[
        GO,
        (A, &["tool_use"]),
        (U, &["tool_result"]),
        (A, &["text", "compact"]),
    ]);
    let c = s.t[3].content[1].as_compact().unwrap();
    assert_eq!(c.summary, "older turns folded");
    s.assert_end(StreamStatus::Complete, 99);
}

/// A blank call id cannot be deduped, so its running and aborted frames
/// both mint a tool_use; the blank-id result answers the latest.
#[tokio::test]
async fn cursor_blank_call_ids_pair_with_the_latest() {
    let s = cursor("unreported").await;
    s.assert_shape(&[
        GO,
        (A, &["tool_use", "tool_use"]),
        (U, &["tool_result", "tool_result"]),
        (A, &["thinking", "tool_use", "tool_use"]),
        (U, &["tool_result"]),
        (A, &["tool_use"]),
        (U, &["tool_result"]),
        (A, &["tool_use"]),
        (U, &["tool_result"]),
    ]);
    let ids: Vec<String> = s.pairs().into_iter().map(|p| p.0).collect();
    assert_eq!(ids, ["a", "b", "", "c", "d"]);
    let blank = s.t[3].content[2].as_tool_use().unwrap();
    assert_eq!(
        s.t[4].content[0].as_tool_result().unwrap().tool_use_id,
        blank.id
    );
    assert_eq!(s.last().stream_status, StreamStatus::Complete);
}

#[tokio::test]
async fn cursor_status_error() {
    let s = cursor("statusError").await;
    s.assert_shape(&[GO, (A, &["text"])]);
    s.assert_end(StreamStatus::Error, 0);
}

// ---- Compatible: the harness against recorded LM Studio Chat
// Completions streams.

struct ReadTool;

#[async_trait::async_trait]
impl ToolHost for ReadTool {
    fn tools(&self, _allowed: Option<&[String]>) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "Read".into(),
            description: "Reads a file.".into(),
            schema: json!({"type": "object"}),
            ..Default::default()
        }]
    }

    async fn call(&self, _name: &str, args: &str, _meta: ToolCallMeta) -> ToolOutcome {
        ToolOutcome {
            text: format!("contents of {args}"),
            ..Default::default()
        }
    }
}

fn chat_stream(name: &str) -> String {
    let g: Value = serde_json::from_str(include_str!("fixtures/compatible/chat.json")).unwrap();
    g["streams"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == name)
        .unwrap_or_else(|| panic!("no stream {name}"))["raw"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn compatible(rounds: &[&str], req: TurnRequest) -> Stored {
    use saddler_providers::compatible::{
        CompatibleApi, CompatibleConfig, CompatibleHarness, CompatibleModel, CompatibleProvider,
    };
    let raws: Vec<String> = rounds.iter().map(|n| chat_stream(n)).collect();
    let (base, _) = http::serve(move |n, _| {
        (
            200,
            "text/event-stream",
            raws[n.min(raws.len() - 1)].clone(),
        )
    })
    .await;
    let p = CompatibleHarness::new(CompatibleConfig {
        provider: CompatibleProvider {
            id: "lmstudio".into(),
            base_url: base,
            api: CompatibleApi::ChatCompletions,
            models: vec![CompatibleModel {
                id: "qwen".into(),
                context_window: 32_768,
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });
    let (store, id) = open().await;
    let rec = Arc::new(Recorder::new(store.clone(), &id, "lmstudio", "qwen"));
    let mut cx = TurnContext::new(CancellationToken::new(), rec.clone());
    cx.tools = Some(Arc::new(ReadTool));
    let req = TurnRequest {
        model: "qwen".into(),
        prompt: "go".into(),
        cwd: Path::new("/").into(),
        ..req
    };
    tokio::time::timeout(Duration::from_secs(10), p.run_turn(req, cx))
        .await
        .expect("turn hung")
        .unwrap();
    close(store, &id, &rec).await
}

#[tokio::test]
async fn compatible_parallel_tools_then_reasoned_reply() {
    let s = compatible(
        &["lmstudio_parallel_tools", "lmstudio_text_reasoning"],
        TurnRequest::default(),
    )
    .await;
    s.assert_shape(&[
        GO,
        (A, &["tool_use", "tool_use"]),
        (U, &["tool_result", "tool_result"]),
        (A, &["thinking", "text"]),
    ]);
    let ids: Vec<String> = s.pairs().into_iter().map(|p| p.0).collect();
    assert_eq!(
        ids,
        [
            "Z8V1KDsiJVI1VWpoUj6OHl1oLuQQfgag",
            "Yvs2OdVSPvUQ3vBE3G79Jrgicx4dHvGe"
        ]
    );
    assert_eq!(s.texts(), ["go", "Hello there."]);
    let last = s.last();
    assert_eq!(last.stream_status, StreamStatus::Complete);
    assert_eq!(usage_of(last), usage(36, 15, 0, 0));
    assert_eq!(last.usage.context_window, 32_768);
    assert_eq!(s.t[1].provider, "lmstudio");
}

#[tokio::test]
async fn compatible_structured_output_is_not_duplicated() {
    let req = TurnRequest {
        output_schema: Some(OutputSchema {
            name: "sum".into(),
            schema: json!({"type": "object"}),
        }),
        ..Default::default()
    };
    let s = compatible(&["lmstudio_structured_output"], req).await;
    s.assert_shape(&[GO, (A, &["thinking", "text"])]);
    assert_eq!(s.texts(), ["go", "{\n\n  \"answer\": 42\n\n}"]);
}

#[tokio::test]
async fn compatible_max_turns_ends_in_error() {
    let req = TurnRequest {
        max_turns: 1,
        ..Default::default()
    };
    let s = compatible(&["lmstudio_parallel_tools"], req).await;
    s.assert_shape(&[
        GO,
        (A, &["tool_use", "tool_use"]),
        (U, &["tool_result", "tool_result"]),
    ]);
    assert_eq!(s.last().stream_status, StreamStatus::Error);
}
