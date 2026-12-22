//! The live host-tool smoke every harness suite runs (`SADDLER_LIVE=1`):
//! the agent calls the host's `add` through saddler-mcp, never reaches the
//! unlisted `secret`, and the recorded transcript pairs the call with its
//! result.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use saddler_core::testing::EventRecorder;
use saddler_core::{
    AgentEvent, Availability, EventSink, PermissionMode, Provider, ToolCallMeta, ToolHost,
    ToolOutcome, ToolSpec, TurnContext, TurnRequest, TurnResult,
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
