//! Live Claude Code smoke, opt-in:
//!
//! ```text
//! SADDLER_LIVE=1 cargo test -p saddler-providers --test claude -- live
//! ```
//!
//! Skips unless `SADDLER_LIVE=1` and `claude` is installed; needs a login.

use std::sync::Arc;
use std::time::Duration;

use saddler_core::testing::EventRecorder;
use saddler_core::{Provider, TurnContext, TurnRequest};
use saddler_providers::claude::{ClaudeConfig, ClaudeProvider};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn live_status_and_one_shot() {
    if !crate::support::live("claude") {
        eprintln!("skipped: set SADDLER_LIVE=1 with claude installed");
        return;
    }
    let p = ClaudeProvider::new(ClaudeConfig::default());
    let st = p.status().await;
    assert!(st.installed && st.authenticated, "{st:?}");
    assert!(st.login_hint.is_empty());

    let dir = tempfile::tempdir().unwrap();
    let rec = EventRecorder::default();
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(rec.clone()));
    let req = TurnRequest {
        prompt: "Reply with exactly the word: pong".into(),
        model: "haiku".into(),
        tools: Some(String::new()),
        max_turns: 1,
        skip_thinking: true,
        cwd: dir.path().into(),
        ..Default::default()
    };
    let res = tokio::time::timeout(Duration::from_secs(120), p.run_turn(req, cx))
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("{e}\nstderr: {}", e.partial.stderr));
    assert!(!res.session_id.is_empty());
    assert!(res.text.to_lowercase().contains("pong"), "{:?}", res.text);
    let kinds: Vec<_> = rec.take().iter().map(|e| e.kind()).collect();
    assert_eq!(kinds.first(), Some(&"init"), "{kinds:?}");
    assert_eq!(kinds.last(), Some(&"result"), "{kinds:?}");
}
