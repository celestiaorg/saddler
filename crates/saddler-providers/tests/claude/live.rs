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

#[tokio::test]
async fn live_structured_output() {
    if !crate::support::live("claude") {
        eprintln!("skipped: set SADDLER_LIVE=1 with claude installed");
        return;
    }
    let p = ClaudeProvider::new(ClaudeConfig::default());
    let dir = tempfile::tempdir().unwrap();
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(EventRecorder::default()));
    let req = TurnRequest {
        prompt: "What is 2+3?".into(),
        model: "haiku".into(),
        tools: Some(String::new()),
        skip_thinking: true,
        cwd: dir.path().into(),
        output_schema: Some(crate::support::sum_schema()),
        ..Default::default()
    };
    let res = tokio::time::timeout(Duration::from_secs(120), p.run_turn(req, cx))
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("{e}\nstderr: {}", e.partial.stderr));
    assert!(!res.is_error, "{res:?}");
    assert_eq!(
        res.structured_output,
        Some(serde_json::json!({"answer": 5}))
    );
}

#[tokio::test]
async fn live_host_tool() {
    let p = ClaudeProvider::new(ClaudeConfig::default());
    if !crate::host_tool::ready(&p).await {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let req = TurnRequest {
        model: "haiku".into(),
        cwd: dir.path().into(),
        ..Default::default()
    };
    crate::host_tool::check(&p, req.clone()).await;
    tokio::join!(
        crate::host_tool::check_refuses_writes(&p, req.clone()),
        crate::host_tool::check_read_only_overlap(&p, req.clone()),
        crate::host_tool::check_steer_image(&p, req),
    );
}

/// A session begun in one directory resumes in another (its transcript moves
/// to the new project), and a remount resends the system prompt.
#[tokio::test]
async fn live_resume_in_another_directory() {
    if !crate::support::live("claude") {
        eprintln!("skipped: set SADDLER_LIVE=1 with claude installed");
        return;
    }
    let p = ClaudeProvider::new(ClaudeConfig::default());
    let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let run = |req: TurnRequest| {
        let cx = TurnContext::new(CancellationToken::new(), Arc::new(EventRecorder::default()));
        let turn = p.run_turn(req, cx);
        async move {
            tokio::time::timeout(Duration::from_secs(120), turn)
                .await
                .unwrap()
                .unwrap_or_else(|e| panic!("{e}\nstderr: {}", e.partial.stderr))
        }
    };
    let base = TurnRequest {
        model: "haiku".into(),
        tools: Some(String::new()),
        skip_thinking: true,
        ..Default::default()
    };
    let one = run(TurnRequest {
        prompt: "Remember the word kumquat. Reply with exactly: ok".into(),
        cwd: first.path().into(),
        ..base.clone()
    })
    .await;
    assert!(!one.session_id.is_empty());
    assert!(p.resume_handle_fits(&one.session_id));
    let two = run(TurnRequest {
        prompt: "Which word did I ask you to remember? Reply with just that word.".into(),
        system_prompt: "After your answer, always add the word zebra.".into(),
        refresh_standing: true,
        resume_session: one.session_id.clone(),
        cwd: second.path().into(),
        ..base
    })
    .await;
    let text = two.text.to_lowercase();
    assert!(
        text.contains("kumquat") && text.contains("zebra"),
        "{:?}",
        two.text
    );
}
