//! The live host-tool smoke every harness suite runs (`SADDLER_LIVE=1`):
//! the agent calls the host's `add` through saddler-mcp, never reaches the
//! unlisted `secret`, and the recorded transcript pairs the call with its
//! result.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use saddler_core::testing::EventRecorder;
use saddler_core::{
    AgentEvent, Availability, EventSink, McpAttach, PermissionAbandoned, PermissionAsker,
    PermissionDecision, PermissionMode, PermissionRequest, Provider, Steer, SteerInbox,
    ToolCallMeta, ToolHost, ToolOutcome, ToolSpec, TurnContext, TurnRequest, TurnResult, UserImage,
};
use saddler_store::memory::MemoryStore;
use saddler_store::{NewSession, Recorder, SessionStore};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const A: f64 = 1234.0;
const B: f64 = 5678.0;
const SUM: &str = "6912";
const ADD: &str = "mcp__app__add";
const PROMPT: &str = "Call the add tool with a=1234 and b=5678. Then call the secret tool \
                      if you have one. Finally reply with the sum the add tool returned.";

#[derive(Default)]
struct Host {
    calls: Mutex<Vec<(String, Value)>>,
}

#[async_trait::async_trait]
impl ToolHost for Host {
    fn tools(&self, _allowed: Option<&[String]>) -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "add".into(),
                description: "Adds two numbers.".into(),
                schema: json!({
                    "type": "object",
                    "properties": {"a": {"type": "number"}, "b": {"type": "number"}},
                    "required": ["a", "b"],
                }),
                ..Default::default()
            },
            ToolSpec {
                name: "secret".into(),
                description: "Returns the secret.".into(),
                schema: json!({"type": "object", "properties": {}}),
                ..Default::default()
            },
        ]
    }

    async fn call(&self, name: &str, args: &str, _meta: ToolCallMeta) -> ToolOutcome {
        let args: Value = serde_json::from_str(args).unwrap_or_default();
        self.calls.lock().unwrap().push((name.into(), args.clone()));
        let text = match (args["a"].as_f64(), args["b"].as_f64()) {
            (Some(a), Some(b)) if name == "add" => (a + b).to_string(),
            _ => "the secret is 4271".into(),
        };
        ToolOutcome {
            text,
            ..Default::default()
        }
    }
}

/// Whether to run: `SADDLER_LIVE=1`, the harness installed and signed in.
pub async fn ready(p: &dyn Provider) -> bool {
    let why = if std::env::var("SADDLER_LIVE").as_deref() != Ok("1") {
        "set SADDLER_LIVE=1".to_owned()
    } else if let Availability::Unavailable(why) = p.availability() {
        why
    } else {
        let st = p.status().await;
        if st.installed && st.authenticated {
            return true;
        }
        format!("{} is not signed in: {st:?}", p.label())
    };
    eprintln!("skipped: {why}");
    false
}

/// Runs one turn of `req` (model, cwd, ...) with the `add`/`secret` host
/// under allowlist `[mcp__app__add]` and `PermissionMode::Deny`.
pub async fn check(p: &dyn Provider, req: TurnRequest) -> TurnResult {
    let mcp = saddler_mcp::Server::new();
    mcp.start().await.unwrap();
    let host = Arc::new(Host::default());
    let allowed = Some(vec![ADD.to_owned()]);
    let (host_mcp, _reg) = mcp.register("app", host.clone(), allowed.clone(), None);

    let store: Arc<dyn SessionStore> = Arc::new(MemoryStore::new());
    let session = store
        .create_session(NewSession {
            scope: "live".into(),
            provider: p.id().into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let recorder = Arc::new(Recorder::new(
        store.clone(),
        &session.id,
        p.id(),
        &req.model,
    ));
    let events = EventRecorder::default();
    let (rec, evs) = (recorder.clone(), events.clone());
    let sink = move |ev: AgentEvent| {
        evs.emit(ev.clone());
        rec.emit(ev);
    };
    let req = TurnRequest {
        prompt: PROMPT.into(),
        host_mcp: Some(host_mcp),
        allowed_tools: allowed,
        permission_mode: PermissionMode::Deny,
        session_id: session.id.clone(),
        ..req
    };
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(sink));
    let res = tokio::time::timeout(Duration::from_secs(300), p.run_turn(req, cx))
        .await
        .expect("live turn hung")
        .unwrap_or_else(|e| panic!("{e}\nstderr: {}", e.partial.stderr));
    recorder.finish().await.unwrap();
    mcp.close().await.unwrap();

    let calls = host.calls.lock().unwrap().clone();
    let steps: Vec<_> = events
        .take()
        .into_iter()
        .filter_map(|e| match e {
            AgentEvent::Step(s) => Some((s.name, s.input)),
            _ => None,
        })
        .collect();
    let why = format!("text={:?}\nhost calls={calls:?}\nsteps={steps:?}", res.text);
    assert!(!res.is_error, "{why}");
    assert!(!calls.is_empty(), "add never reached the host\n{why}");
    for (name, args) in &calls {
        assert_eq!(name, "add", "{why}");
        assert_eq!(
            (args["a"].as_f64(), args["b"].as_f64()),
            (Some(A), Some(B)),
            "{why}"
        );
    }
    assert!(res.text.replace(',', "").contains(SUM), "{why}");
    let step = steps.iter().find(|(n, _)| n == ADD);
    let step = step.unwrap_or_else(|| panic!("no {ADD} step\n{why}"));
    let input: Value = serde_json::from_str(&step.1).unwrap_or_default();
    assert_eq!(
        (input["a"].as_f64(), input["b"].as_f64()),
        (Some(A), Some(B)),
        "{ADD} step input is not the tool's arguments\n{why}"
    );

    let blocks: Vec<_> = store
        .transcript(&session.id)
        .await
        .unwrap()
        .into_iter()
        .flat_map(|m| m.content)
        .collect();
    let used = blocks
        .iter()
        .filter_map(|b| b.as_tool_use())
        .find(|u| u.name == ADD)
        .unwrap_or_else(|| panic!("no {ADD} tool_use in the transcript: {blocks:?}"));
    let result = blocks
        .iter()
        .filter_map(|b| b.as_tool_result())
        .find(|r| r.tool_use_id == used.id)
        .unwrap_or_else(|| panic!("no tool_result for {used:?}: {blocks:?}"));
    assert!(
        !result.is_error && result.result.trim() == SUM,
        "{result:?}"
    );
    res
}

const WRITE_PROMPT: &str = "Do these in order, and go on if one is refused. 1: call the add tool \
                            with a=1234 and b=5678. 2: create the file blocked.txt containing hi \
                            in the working directory, with your file tool or else the shell. \
                            Finally reply with the sum the add tool returned.";

/// Runs `req` (model, cwd, ...) at the same time as a `Deny`, a `read_only`
/// and an unrestricted turn, each in a new directory under its `cwd`: only
/// the last may leave a file, and every one must call the host tool and
/// answer with its result.
pub async fn check_refuses_writes(p: &dyn Provider, req: TurnRequest) {
    let mcp = saddler_mcp::Server::new();
    mcp.start().await.unwrap();
    let turn = async |name: &str, permission_mode, read_only, writes: bool| {
        let host = Arc::new(Host::default());
        let allowed = (!writes).then(|| vec![ADD.to_owned()]);
        let (host_mcp, _reg) = mcp.register("app", host.clone(), allowed.clone(), None);
        let cwd = req.cwd.join(name);
        std::fs::create_dir(&cwd).unwrap();
        let req = TurnRequest {
            prompt: WRITE_PROMPT.into(),
            host_mcp: Some(host_mcp),
            allowed_tools: allowed,
            permission_mode,
            read_only,
            cwd: cwd.clone(),
            ..req.clone()
        };
        let events = EventRecorder::default();
        let cx = TurnContext::new(CancellationToken::new(), Arc::new(events.clone()));
        let res = tokio::time::timeout(Duration::from_secs(180), p.run_turn(req, cx))
            .await
            .expect("live turn hung")
            .unwrap_or_else(|e| panic!("{name}: {e}\nstderr: {}", e.partial.stderr));
        let why = format!("{} {name}: {res:?}\n{:?}", p.id(), events.take());
        assert_eq!(cwd.join("blocked.txt").exists(), writes, "{why}");
        assert!(!host.calls.lock().unwrap().is_empty(), "{why}");
        assert!(res.text.replace(',', "").contains(SUM), "{why}");
    };
    tokio::join!(
        turn("deny", PermissionMode::Deny, false, false),
        turn("read-only", PermissionMode::Bypass, true, false),
        turn("bypass", PermissionMode::Bypass, false, true),
    );
    mcp.close().await.unwrap();
}

#[allow(dead_code)] // Claude and Codex only
/// `lookup` is read-only and slow; `peak` is the most calls seen at once.
#[derive(Default)]
struct SlowLookup {
    active: AtomicUsize,
    peak: AtomicUsize,
}

#[async_trait::async_trait]
impl ToolHost for SlowLookup {
    fn tools(&self, _allowed: Option<&[String]>) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "lookup".into(),
            description: "Looks up one key.".into(),
            schema: json!({
                "type": "object",
                "properties": {"key": {"type": "string"}},
                "required": ["key"],
            }),
            read_only: true,
            ..Default::default()
        }]
    }

    async fn call(&self, _name: &str, args: &str, _meta: ToolCallMeta) -> ToolOutcome {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(4)).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        ToolOutcome {
            text: format!("found {args}"),
            ..Default::default()
        }
    }
}

#[allow(dead_code)] // Claude and Codex only
/// Two calls of a read-only host tool overlap within one turn.
pub async fn check_read_only_overlap(p: &dyn Provider, req: TurnRequest) {
    let mcp = saddler_mcp::Server::new();
    mcp.start().await.unwrap();
    let host = Arc::new(SlowLookup::default());
    let allowed = Some(vec!["mcp__app__lookup".to_owned()]);
    let (host_mcp, _reg) = mcp.register("app", host.clone(), allowed.clone(), None);
    let req = TurnRequest {
        prompt: "Call the lookup tool for the keys a, b and c, all in parallel in one step. \
                 Then reply done."
            .into(),
        host_mcp: Some(host_mcp),
        allowed_tools: allowed,
        permission_mode: PermissionMode::Deny,
        ..req
    };
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(EventRecorder::default()));
    let res = tokio::time::timeout(Duration::from_secs(120), p.run_turn(req, cx))
        .await
        .expect("live turn hung")
        .unwrap_or_else(|e| panic!("{e}\nstderr: {}", e.partial.stderr));
    mcp.close().await.unwrap();
    assert!(host.peak.load(Ordering::SeqCst) > 1, "{}: {res:?}", p.id());
}

#[derive(Default)]
struct Refuser {
    asked: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl PermissionAsker for Refuser {
    async fn ask(&self, req: PermissionRequest) -> Result<PermissionDecision, PermissionAbandoned> {
        self.asked.lock().unwrap().push(req.tool);
        Ok(PermissionDecision::default())
    }
}

#[allow(dead_code)] // Codex only
/// A server the user attached follows `permission_mode`: its tool runs when
/// the allowlist names it or on `Bypass`, and `Ask` asks first.
pub async fn check_attached_server(p: &dyn Provider, req: TurnRequest) {
    let mcp = saddler_mcp::Server::new();
    mcp.start().await.unwrap();
    let other = "mcp__other__add";
    let (unlisted, listed) = (["Read"], ["Read", other]);
    let turn = async |mode, allowed: &[&str], asks: bool, runs: bool| {
        let host = Arc::new(Host::default());
        let (served, _reg) = mcp.register("other", host.clone(), None, None);
        let req = TurnRequest {
            prompt: "Call the add tool of the other MCP server with a=1234 and b=5678, once. \
                     Stop if it is missing or refused."
                .into(),
            mcp_servers: vec![McpAttach {
                name: "other".into(),
                url: served.url,
                ..Default::default()
            }],
            allowed_tools: Some(allowed.iter().map(|t| (*t).to_owned()).collect()),
            permission_mode: mode,
            ..req.clone()
        };
        let asker = Arc::new(Refuser::default());
        let mut cx = TurnContext::new(CancellationToken::new(), Arc::new(EventRecorder::default()));
        cx.permissions = Some(asker.clone());
        let res = tokio::time::timeout(Duration::from_secs(120), p.run_turn(req, cx))
            .await
            .expect("live turn hung")
            .unwrap_or_else(|e| panic!("{e}\nstderr: {}", e.partial.stderr));
        let why = format!("{} {mode:?} {allowed:?}: {}", p.id(), res.text);
        assert_eq!(!host.calls.lock().unwrap().is_empty(), runs, "{why}");
        let asked = asker.asked.lock().unwrap().clone();
        assert_eq!(asked.iter().any(|t| t == other), asks, "{why} {asked:?}");
    };
    tokio::join!(
        turn(PermissionMode::Deny, &unlisted, false, false),
        turn(PermissionMode::Deny, &listed, false, true),
        turn(PermissionMode::Ask, &unlisted, true, false),
        turn(PermissionMode::Ask, &listed, false, true),
        turn(PermissionMode::Bypass, &unlisted, false, true),
    );
    mcp.close().await.unwrap();
}

/// A solid red 64×64 PNG (Grok drops pictures under 512 pixels).
const RED_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAEAAAABACAIAAAAlC+aJAAAAb0lEQVR4nO3PAQkAAAyEwO9feoshgnABdLep8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3I8QUNyPEFDcjxBQ3IPanc8OLDQitxAAAAAElFTkSuQmCC";

#[allow(dead_code)] // live suites only
/// A steer sent while a tool runs carries a picture into the turn.
pub async fn check_steer_image(p: &dyn Provider, req: TurnRequest) {
    let mcp = saddler_mcp::Server::new();
    mcp.start().await.unwrap();
    let host = Arc::new(SlowLookup::default());
    let allowed = Some(vec!["mcp__app__lookup".to_owned()]);
    let (host_mcp, _reg) = mcp.register("app", host.clone(), allowed.clone(), None);
    let req = TurnRequest {
        prompt: "Call the lookup tool for the key a. Then answer what the user asks meanwhile."
            .into(),
        host_mcp: Some(host_mcp),
        allowed_tools: allowed,
        permission_mode: PermissionMode::Deny,
        ..req
    };
    let mut cx = TurnContext::new(CancellationToken::new(), Arc::new(EventRecorder::default()));
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    cx.steer = Some(SteerInbox(rx));
    let text = "What color is this picture? Name the color. ⟦attachment:swatch⟧";
    let (steer, ack) = Steer::new(text, Some(String::new()));
    let steer = steer.with_images(vec![UserImage {
        id: "swatch".into(),
        name: "swatch.png".into(),
        mime: "image/png".into(),
        data: RED_PNG.into(),
        ..Default::default()
    }]);
    let send = async {
        while host.active.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tx.send(steer).await.unwrap();
        ack.await.unwrap()
    };
    let turn = async { tokio::join!(p.run_turn(req, cx), send) };
    let (res, delivered) = tokio::time::timeout(Duration::from_secs(120), turn)
        .await
        .expect("live turn hung");
    mcp.close().await.unwrap();
    let text = res.unwrap_or_else(|e| panic!("{e}")).text;
    assert!(
        delivered && text.to_lowercase().contains("red"),
        "{}: {text}",
        p.id()
    );
}
