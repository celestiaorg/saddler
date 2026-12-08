//! Cursor provider integration tests.
//!
//! The live smoke is opt-in and costs real Cursor usage:
//!
//! ```text
//! SADDLER_LIVE=1 CURSOR_API_KEY=… CURSOR_SDK_BRIDGE_BIN=/path/to/bridge \
//!   cargo test -p saddler-providers --test cursor -- live
//! ```
//!
//! `CURSOR_SDK_BRIDGE_BIN` may be omitted when `SADDLER_CURSOR_INSTALL_DIR`
//! holds a bridge from `CursorProvider::install`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use saddler_core::testing::EventRecorder;
use saddler_core::{
    AgentEvent, Availability, Provider, ToolCallMeta, ToolHost, ToolOutcome, ToolSpec, TurnContext,
    TurnRequest,
};
use saddler_providers::cursor::{CursorConfig, CursorProvider};
use serde_json::json;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Magic {
    calls: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl ToolHost for Magic {
    fn tools(&self, _allowed: Option<&[String]>) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "magic_number".into(),
            description: "Returns the project's magic number.".into(),
            schema: json!({"type": "object", "properties": {}}),
        }]
    }

    async fn call(&self, name: &str, _args: &str, _meta: ToolCallMeta) -> ToolOutcome {
        self.calls.lock().unwrap().push(name.into());
        ToolOutcome {
            text: "The magic number is 4271.".into(),
            ..Default::default()
        }
    }
}

fn live_config() -> Option<CursorConfig> {
    let key = std::env::var("CURSOR_API_KEY").unwrap_or_default();
    if std::env::var("SADDLER_LIVE").as_deref() != Ok("1") || key.is_empty() {
        return None;
    }
    let cfg = CursorConfig {
        api_key: key,
        install_dir: std::env::var_os("SADDLER_CURSOR_INSTALL_DIR")
            .map(PathBuf::from)
            .unwrap_or_default(),
        strict_config: true,
        ..Default::default()
    };
    (CursorProvider::new(cfg.clone()).availability() == Availability::Ready).then_some(cfg)
}

#[tokio::test]
async fn unconfigured_is_unavailable() {
    let p = CursorProvider::new(CursorConfig::default());
    assert!(matches!(p.availability(), Availability::Unavailable(_)));
    let dir = tempfile::tempdir().unwrap();
    let p = CursorProvider::new(CursorConfig {
        api_key: "k".into(),
        install_dir: dir.path().into(),
        ..Default::default()
    });
    let Availability::Unavailable(why) = p.availability() else {
        panic!("no bridge installed");
    };
    assert!(why.contains("cursor bridge not found"), "{why}");
    p.release_cwd(dir.path()).await.unwrap();
    p.shutdown().await;
}

#[tokio::test]
async fn live_turn_calls_host_tool() {
    let Some(cfg) = live_config() else {
        eprintln!("skipped: set SADDLER_LIVE=1, CURSOR_API_KEY and a bridge");
        return;
    };
    let p = CursorProvider::new(cfg);
    let st = p.status().await;
    assert!(st.installed && st.authenticated, "{st:?}");

    let server = saddler_mcp::Server::new();
    server.start().await.unwrap();
    let tools = Arc::new(Magic::default());
    let allowed = Some(vec!["mcp__app__magic_number".to_string()]);
    let (host_mcp, _reg) = server.register("app", tools.clone(), allowed.clone(), None);

    let dir = tempfile::tempdir().unwrap();
    let rec = EventRecorder::default();
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(rec.clone()));
    let req = TurnRequest {
        prompt: "Call the magic_number tool and reply with only the number it returns.".into(),
        model: std::env::var("SADDLER_CURSOR_TEST_MODEL").unwrap_or_else(|_| "composer-2.5".into()),
        cwd: dir.path().into(),
        host_mcp: Some(host_mcp),
        allowed_tools: allowed,
        ..Default::default()
    };
    let res = tokio::time::timeout(Duration::from_secs(300), p.run_turn(req, cx))
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(res.session_id.starts_with("agent-"), "{res:?}");
    assert!(res.text.contains("4271"), "{:?}", res.text);
    assert_eq!(tools.calls.lock().unwrap().as_slice(), ["magic_number"]);
    let evs = rec.take();
    assert!(
        matches!(evs.first(), Some(AgentEvent::Init { .. })),
        "{evs:?}"
    );
    p.release_cwd(dir.path()).await.unwrap();
    p.shutdown().await;
}
