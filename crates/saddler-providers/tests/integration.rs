//! How the crates fit, end to end and hermetic: an app with one SQLite
//! connection, a `ToolHost` served by `saddler_mcp`, transcripts recorded by
//! `saddler_store`, and three harnesses standing in for real agents.
//!
//! - Claude: `ClaudeProvider` spawning a fake `claude` script that reads the
//!   host server from `--mcp-config` and calls the tool over HTTP.
//! - ACP: `AcpProvider` driving a fake agent script that reads the host
//!   server from `session/new` and calls the tool over HTTP.
//! - Compatible: `CompatibleHarness` against a local fake Chat Completions
//!   SSE endpoint; it runs the tool in-process and rebuilds its input from
//!   the store every turn, including on a fork.
//!
//! - Coding tools: `CodingTools` run by `CompatibleHarness`, which asks before
//!   a change.
//!
//! The fakes use `curl` for the MCP call, as a harness's MCP client would.
//! A halting tool ends a Claude turn through `Registration::halted`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::Connection;
use saddler_coding_tools::CodingTools;
use saddler_core::{
    AgentEvent, ContentBlock, ErrorKind, EventSink, HistoryMode, Message, PermissionAbandoned,
    PermissionAsker, PermissionDecision, PermissionMode, PermissionRequest, Provider, Role,
    SessionId, StreamStatus, ToolCallMeta, ToolHost, ToolOutcome, ToolSpec, ToolTransport,
    TurnContext, TurnRequest, TurnResult,
};
use saddler_mcp::Server;
use saddler_providers::claude::{ClaudeConfig, ClaudeProvider};
use saddler_providers::compatible::{
    CompatibleApi, CompatibleConfig, CompatibleHarness, CompatibleModel, CompatibleProvider,
};
use saddler_store::sqlite::SqliteStore;
use saddler_store::{NewMessage, NewSession, Recorder, SessionStatus, SessionStore, StoreHistory};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

#[path = "support/acp.rs"]
#[allow(dead_code)]
mod fake_acp;
#[path = "support/http.rs"]
#[allow(dead_code)]
mod http;
#[path = "support/mod.rs"]
#[allow(dead_code)]
mod support;

/// The host MCP server name: the model sees `mcp__app__lookup`.
const SERVER: &str = "app";
const TOOL: &str = "mcp__app__lookup";
const PROMPT: &str = "How many users?";
const ANSWER: &str = "There are 42 users.";

/// The app's one tool. It sleeps briefly so every tool turn has a measurable
/// duration. With `halt`, it ends the turn.
#[derive(Default)]
struct Lookup {
    calls: Mutex<Vec<String>>,
    halt: bool,
}

#[async_trait::async_trait]
impl ToolHost for Lookup {
    fn tools(&self, _allowed: Option<&[String]>) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "lookup".into(),
            description: "Counts the rows of a table.".into(),
            schema: json!({"type": "object", "properties": {"table": {"type": "string"}},
                "required": ["table"]}),
            ..Default::default()
        }]
    }

    async fn call(&self, _name: &str, args: &str, _meta: ToolCallMeta) -> ToolOutcome {
        tokio::time::sleep(Duration::from_millis(5)).await;
        self.calls.lock().unwrap().push(args.into());
        ToolOutcome {
            text: "42 rows".into(),
            halt: self.halt,
            ..Default::default()
        }
    }
}

/// What an app holds: a SQLite connection it shares with the store (which
/// keeps to its `agent_` tables), the MCP server and its tools.
struct App {
    db: Arc<Mutex<Connection>>,
    store: Arc<SqliteStore>,
    mcp: Server,
    tools: Arc<Lookup>,
}

impl App {
    async fn new() -> Self {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE note (id INTEGER PRIMARY KEY, body TEXT)")
            .unwrap();
        let db = Arc::new(Mutex::new(conn));
        let store = Arc::new(SqliteStore::open(db.clone(), "agent_").await.unwrap());
        let mcp = Server::new();
        mcp.start().await.unwrap();
        Self {
            db,
            store,
            mcp,
            tools: Arc::default(),
        }
    }

    async fn new_session(&self, provider: &str) -> SessionId {
        self.store
            .create_session(NewSession {
                scope: "project-1".into(),
                provider: provider.into(),
                ..Default::default()
            })
            .await
            .unwrap()
            .id
    }

    /// One turn the way an app runs it: write the user row, wire history and
    /// tools per the provider's caps, record events, end the turn after a
    /// halting MCP tool's result, then `finish`.
    async fn turn(&self, p: &dyn Provider, session: &SessionId, prompt: &str) -> TurnResult {
        let user = self
            .store
            .append_message(
                session,
                NewMessage {
                    role: Role::User,
                    provider: p.id().into(),
                    stream_status: StreamStatus::Complete,
                    content: vec![ContentBlock::text(prompt)],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mut req = TurnRequest {
            prompt: prompt.into(),
            session_id: session.clone(),
            user_message_id: user.id,
            allowed_tools: Some(vec![TOOL.into()]),
            permission_mode: PermissionMode::Deny,
            cwd: std::env::temp_dir(),
            ..Default::default()
        };
        // Dropping the registration after the turn revokes its URL. In-process
        // tools end the turn themselves, so their `halted` never fires.
        let (registration, halted) = match p.caps().tool_transport {
            ToolTransport::Mcp => {
                let (host, reg) =
                    self.mcp
                        .register(SERVER, self.tools.clone(), req.allowed_tools.clone(), None);
                req.host_mcp = Some(host);
                let halted = reg.halted();
                (Some(reg), halted)
            }
            _ => (None, CancellationToken::new()),
        };
        let rec = Arc::new(Recorder::new(self.store.clone(), session, p.id(), ""));
        let cancel = CancellationToken::new();
        // A halting tool's turn ends once the harness reports its result.
        let sink = {
            let (rec, stop, fired) = (rec.clone(), cancel.clone(), halted.clone());
            move |ev: AgentEvent| {
                let result = matches!(ev, AgentEvent::ToolResult(_));
                rec.emit(ev);
                if result && fired.is_cancelled() {
                    stop.cancel();
                }
            }
        };
        let mut cx = TurnContext::new(cancel, Arc::new(sink));
        if registration.is_none() {
            cx.tools = Some(self.tools.clone());
        }
        match p.caps().history {
            HistoryMode::Native => {
                let s = self.store.get_session(session).await.unwrap().unwrap();
                req.resume_session = s.provider_ref.unwrap_or_default();
            }
            _ => cx.history = Some(Arc::new(StoreHistory::new(self.store.clone()))),
        }

        let res = match tokio::time::timeout(Duration::from_secs(10), p.run_turn(req, cx))
            .await
            .expect("turn hung")
        {
            Err(e) if e.kind == ErrorKind::Canceled && halted.is_cancelled() => *e.partial,
            r => r.unwrap(),
        };
        rec.finish().await.unwrap();
        res
    }

    async fn transcript(&self, session: &SessionId) -> Vec<Message> {
        self.store.transcript(session).await.unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        self.db
            .lock()
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }
}

fn shape(t: &[Message]) -> Vec<(Role, Vec<&str>)> {
    t.iter()
        .map(|m| {
            (
                m.role,
                m.content.iter().map(|b| b.r#type.as_str()).collect(),
            )
        })
        .collect()
}

fn text(m: &Message) -> String {
    m.content[0].as_text().unwrap().text
}

/// The stored tool turn: user prompt, assistant tool_use, user tool_result
/// answering it, assistant text closing the turn with usage and duration.
/// Returns the tool_use's name as the harness reported it.
async fn assert_tool_turn(app: &App, session: &SessionId, provider_ref: &str) -> String {
    let t = app.transcript(session).await;
    assert_eq!(
        shape(&t),
        [
            (Role::User, vec!["text"]),
            (Role::Assistant, vec!["tool_use"]),
            (Role::User, vec!["tool_result"]),
            (Role::Assistant, vec!["text"]),
        ]
    );
    assert_eq!(text(&t[0]), PROMPT);
    let tool_use = t[1].content[0].as_tool_use().unwrap();
    let tool_result = t[2].content[0].as_tool_result().unwrap();
    assert_eq!(tool_result.tool_use_id, tool_use.id);
    assert_eq!(tool_result.result, "42 rows");
    assert!(!tool_result.is_error);
    assert_eq!(text(&t[3]), ANSWER);
    assert!(t.iter().all(|m| m.stream_status == StreamStatus::Complete));
    assert!(t[3].usage.output_tokens > 0, "{:?}", t[3].usage);
    assert!(t[3].duration_ms >= 5, "{}", t[3].duration_ms);

    let s = app.store.get_session(session).await.unwrap().unwrap();
    assert_eq!(s.provider_ref.as_deref(), Some(provider_ref));
    assert_eq!(s.status, SessionStatus::Idle);
    assert_eq!(
        *app.tools.calls.lock().unwrap(),
        [r#"{"table":"users"}"#],
        "the tool ran once, on the app's side"
    );
    tool_use.name
}

/// `call_lookup URL`: the harness's MCP client calling the host tool; prints
/// the result text.
const CALL_LOOKUP: &str = r#"call_lookup() {
  curl -sS -H 'Content-Type: application/json' \
    -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"lookup","arguments":{"table":"users"}}}' \
    "$1" | sed 's/.*"text":"\([^"]*\)".*/\1/'
}
"#;

/// A fake `claude`: stream-json out, the host server from `--mcp-config`.
const FAKE_CLAUDE: &str = r#"for a in "$@"; do
  case "$a" in *'"mcpServers"'*) url=$(printf '%s' "$a" | sed 's/.*"url":"\([^"]*\)".*/\1/') ;; esac
done
echo '{"type":"system","subtype":"init","session_id":"claude-1","model":"claude-sonnet-5","mcp_servers":[]}'
echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"mcp__app__lookup","input":{"table":"users"}}]}}'
printf '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"%s"}]}}\n' "$(call_lookup "$url")"
echo '{"type":"assistant","message":{"usage":{"input_tokens":120,"output_tokens":9},"content":[{"type":"text","text":"There are 42 users."}]}}'
echo '{"type":"result","subtype":"success","session_id":"claude-1","duration_ms":1500,"is_error":false,"num_turns":2,"result":"There are 42 users.","total_cost_usd":0.01,"usage":{"input_tokens":200,"output_tokens":15}}'
cat >/dev/null
"#;

#[tokio::test]
async fn claude_calls_the_host_tool_over_mcp() {
    let app = App::new().await;
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("claude");
    support::write_executable(&bin, format!("#!/bin/sh\n{CALL_LOOKUP}{FAKE_CLAUDE}"));
    let claude = ClaudeProvider::new(ClaudeConfig {
        bin: bin.to_string_lossy().into_owned(),
        ..Default::default()
    });

    let session = app.new_session("claude").await;
    let res = app.turn(&claude, &session, PROMPT).await;
    assert_eq!(res.text, ANSWER);
    assert_eq!(assert_tool_turn(&app, &session, "claude-1").await, TOOL);
}

/// A fake `claude` that would carry on after the tool: the turn must end
/// before it does.
const FAKE_CLAUDE_CARRYING_ON: &str = r#"for a in "$@"; do
  case "$a" in *'"mcpServers"'*) url=$(printf '%s' "$a" | sed 's/.*"url":"\([^"]*\)".*/\1/') ;; esac
done
echo '{"type":"system","subtype":"init","session_id":"claude-1","model":"claude-sonnet-5","mcp_servers":[]}'
echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"mcp__app__lookup","input":{"table":"users"}}]}}'
printf '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"%s"}]}}\n' "$(call_lookup "$url")"
sleep 5
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"Carried on."}]}}'
cat >/dev/null
"#;

#[tokio::test]
async fn a_halting_tool_ends_a_claude_turn_after_its_result() {
    let app = App {
        tools: Arc::new(Lookup {
            halt: true,
            ..Default::default()
        }),
        ..App::new().await
    };
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("claude");
    support::write_executable(
        &bin,
        format!("#!/bin/sh\n{CALL_LOOKUP}{FAKE_CLAUDE_CARRYING_ON}"),
    );
    let claude = ClaudeProvider::new(ClaudeConfig {
        bin: bin.to_string_lossy().into_owned(),
        ..Default::default()
    });

    let session = app.new_session("claude").await;
    let started = std::time::Instant::now();
    let res = app.turn(&claude, &session, PROMPT).await;
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "ended by the app"
    );
    assert_eq!(res.text, "");

    let t = app.transcript(&session).await;
    assert_eq!(
        shape(&t),
        [
            (Role::User, vec!["text"]),
            (Role::Assistant, vec!["tool_use"]),
            (Role::User, vec!["tool_result"]),
        ]
    );
    let tool_result = t[2].content[0].as_tool_result().unwrap();
    assert_eq!(tool_result.result, "42 rows");
    assert!(t.iter().all(|m| m.stream_status == StreamStatus::Complete));
    let s = app.store.get_session(&session).await.unwrap().unwrap();
    assert_eq!(s.provider_ref.as_deref(), Some("claude-1"));
    assert_eq!(s.status, SessionStatus::Idle);
}

/// A fake ACP agent (after the shared `initialize` prelude): the host server
/// from `session/new`, then one prompt.
const FAKE_ACP: &str = r#"next; url=$(printf '%s' "$line" | sed 's/.*"url":"\([^"]*\)".*/\1/')
reply "$(id_of "$line")" '{"sessionId":"s1"}'
next; p=$(id_of "$line")
upd '{"sessionUpdate":"tool_call","toolCallId":"t1","title":"mcp__app__lookup","kind":"other","status":"pending","rawInput":{"table":"users"}}'
upd "{\"sessionUpdate\":\"tool_call_update\",\"toolCallId\":\"t1\",\"status\":\"completed\",\"content\":[{\"type\":\"content\",\"content\":{\"type\":\"text\",\"text\":\"$(call_lookup "$url")\"}}]}"
upd '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"There are 42 users."}}'
reply "$p" '{"stopReason":"end_turn","usage":{"inputTokens":120,"outputTokens":9}}'
while next; do :; done
"#;

#[tokio::test]
async fn acp_calls_the_host_tool_over_mcp() {
    let app = App::new().await;
    let dir = tempfile::tempdir().unwrap();
    let agent = fake_acp::fake(
        dir.path(),
        fake_acp::CAPS,
        &format!("{CALL_LOOKUP}{FAKE_ACP}"),
    );

    let session = app.new_session("opencode").await;
    let res = app.turn(&agent, &session, PROMPT).await;
    assert_eq!(res.text, ANSWER);
    assert_eq!(assert_tool_turn(&app, &session, "opencode:s1").await, TOOL);
}

/// Chat Completions SSE: `content` text, or one `lookup` call when `None`.
fn chat_sse(content: Option<&str>) -> String {
    let (delta, finish) = match content {
        Some(c) => (json!({"content": c}), "stop"),
        None => (
            json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                "function": {"name": "lookup", "arguments": r#"{"table":"users"}"#}}]}),
            "tool_calls",
        ),
    };
    [
        json!({"id": "chat-1", "choices": [{"index": 0, "delta": delta, "finish_reason": null}]}),
        json!({"id": "chat-1", "choices": [{"index": 0, "delta": {}, "finish_reason": finish}],
            "usage": {"prompt_tokens": 120, "completion_tokens": 9}}),
    ]
    .iter()
    .map(|c| format!("data: {c}\n\n"))
    .collect()
}

/// A request's `messages` after the system prompt, one line each.
fn chat_messages(body: &str) -> Vec<String> {
    let body: Value = serde_json::from_str(body).unwrap();
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] != "system")
        .map(|m| match (&m["content"], &m["tool_calls"]) {
            (Value::String(c), _) => format!("{}: {c}", m["role"].as_str().unwrap()),
            (_, Value::Array(calls)) => format!(
                "call {}{}",
                calls[0]["function"]["name"].as_str().unwrap(),
                calls[0]["function"]["arguments"].as_str().unwrap()
            ),
            _ => m.to_string(),
        })
        .collect()
}

#[tokio::test]
async fn compatible_rebuilds_history_from_the_store_and_forks() {
    let app = App::new().await;
    let (base, seen) = http::serve(|n, _| {
        let body = match n {
            0 => chat_sse(None),
            1 => chat_sse(Some(ANSWER)),
            2 => chat_sse(Some("Still 42.")),
            _ => chat_sse(Some("Forked: 42.")),
        };
        (200, "text/event-stream", body)
    })
    .await;
    let compatible = CompatibleHarness::new(CompatibleConfig {
        provider: CompatibleProvider {
            id: "local".into(),
            base_url: base,
            api: CompatibleApi::ChatCompletions,
            models: vec![CompatibleModel {
                id: "m".into(),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });
    let requests = || {
        seen.lock()
            .iter()
            .map(|r| chat_messages(&r.body))
            .collect::<Vec<_>>()
    };

    // Turn 1: the tool runs in-process; the transcript looks like the MCP
    // harnesses'.
    let session = app.new_session("local").await;
    app.turn(&compatible, &session, PROMPT).await;
    assert_eq!(assert_tool_turn(&app, &session, "chat-1").await, "lookup");
    let turn_one = [
        format!("user: {PROMPT}"),
        r#"call lookup{"table":"users"}"#.into(),
        "tool: 42 rows".into(),
        format!("assistant: {ANSWER}"),
    ];
    assert_eq!(requests()[1], turn_one[..3], "the tool output fed back");

    // Turn 2: the input is rebuilt from the stored transcript.
    app.turn(&compatible, &session, "And now?").await;
    let mut expected = turn_one.to_vec();
    expected.push("user: And now?".into());
    assert_eq!(requests()[2], expected);
    let original = app.transcript(&session).await;
    assert_eq!(original.len(), 6);
    assert_eq!(text(&original[5]), "Still 42.");

    // Fork after turn 1 and continue there: the fork sees turn 1 only, and
    // neither session sees the other's later messages.
    let fork = app
        .store
        .fork(
            &session,
            &original[3].id,
            NewSession {
                scope: "project-1".into(),
                provider: "local".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(fork.parent_session_id.as_deref(), Some(session.as_str()));
    app.turn(&compatible, &fork.id, "Fork question").await;
    let mut expected = turn_one.to_vec();
    expected.push("user: Fork question".into());
    assert_eq!(requests()[3], expected);

    let forked = app.transcript(&fork.id).await;
    let ids = |t: &[Message]| t.iter().map(|m| m.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&forked[..4]), ids(&original[..4]), "shared prefix");
    assert_eq!(
        forked[4..].iter().map(text).collect::<Vec<_>>(),
        ["Fork question", "Forked: 42."]
    );
    assert_eq!(app.transcript(&session).await, original, "parent untouched");
    let fork_session = app.store.get_session(&fork.id).await.unwrap().unwrap();
    assert_eq!(fork_session.status, SessionStatus::Idle);

    // One connection: the store's prefixed tables beside the app's own, and
    // the fork shares rows instead of copying them (4 + 2 + 2).
    assert_eq!(app.count("SELECT COUNT(*) FROM agent_message"), 8);
    assert_eq!(app.count("SELECT COUNT(*) FROM note"), 0);
}

/// The app's asker: allows everything but Bash.
struct NoBash;

#[async_trait::async_trait]
impl PermissionAsker for NoBash {
    async fn ask(&self, req: PermissionRequest) -> Result<PermissionDecision, PermissionAbandoned> {
        Ok(PermissionDecision {
            allow: req.tool != "Bash",
            reason: "no shell".into(),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn compatible_runs_the_coding_tools() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
    std::fs::write(dir.path().join("dot.png"), b"\x89PNG\r\n\x1a\n\0").unwrap();
    let edit = json!({"file_path": "a.txt", "old_string": "one", "new_string": "two"});
    let rounds = [
        ("Read", json!({"file_path": "a.txt"})),
        ("Edit", edit),
        ("Bash", json!({"command": "touch ran"})),
        ("Read", json!({"file_path": "dot.png"})),
        ("Grep", json!({"pattern": "two"})),
    ];
    let (base, seen) = http::serve(move |n, _| {
        let message = match rounds.get(n) {
            Some((name, args)) => json!({"tool_calls": [{"id": format!("c{n}"), "type": "function",
                "function": {"name": name, "arguments": args.to_string()}}]}),
            None => json!({"content": "Done."}),
        };
        let body = json!({"choices": [{"message": message, "finish_reason": "stop"}]});
        (200, "application/json", body.to_string())
    })
    .await;
    let compatible = CompatibleHarness::new(CompatibleConfig {
        provider: CompatibleProvider {
            id: "local".into(),
            base_url: base,
            api: CompatibleApi::ChatCompletions,
            ..Default::default()
        },
        ..Default::default()
    });
    let tools =
        CodingTools::new(dir.path()).with_permissions(PermissionMode::Ask, Some(Arc::new(NoBash)));
    let mut cx = TurnContext::new(CancellationToken::new(), Arc::new(|_| {}));
    cx.tools = Some(Arc::new(tools));
    let req = TurnRequest {
        model: "m".into(),
        prompt: "Change one to two.".into(),
        ..Default::default()
    };
    let result = compatible.run_turn(req, cx).await.unwrap();
    assert_eq!(result.text, "Done.");
    let last = chat_messages(&seen.lock().last().unwrap().body);
    let outputs: Vec<&str> = last
        .iter()
        .filter_map(|m| m.strip_prefix("tool: "))
        .collect();
    assert_eq!(
        outputs,
        [
            "1\tone\n",
            "edited a.txt",
            "permission denied: no shell",
            "dot.png (image/png)\n<images cannot be shown here>",
            "a.txt:1:two",
        ]
    );
    assert!(!dir.path().join("ran").exists());
}
