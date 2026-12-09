//! Live Codex smoke, opt-in:
//!
//! ```text
//! SADDLER_LIVE=1 cargo test -p saddler-providers --test codex -- live
//! ```
//!
//! Skips unless `SADDLER_LIVE=1` and `codex` is installed; needs `codex
//! login` (the ChatGPT login is seeded into a throwaway `CODEX_HOME`).

use std::sync::Arc;
use std::time::Duration;

use saddler_core::testing::EventRecorder;
use saddler_core::{PermissionMode, Provider, TurnContext, TurnRequest};
use saddler_providers::codex::{CodexConfig, CodexProvider};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn live_status_and_file_edit() {
    if !crate::support::live("codex") {
        eprintln!("skipped: set SADDLER_LIVE=1 with codex installed");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let p = CodexProvider::new(CodexConfig {
        home: home.path().into(),
        ..Default::default()
    });
    let st = p.status().await;
    assert!(
        st.installed && st.authenticated,
        "{st:?} (run `codex login` if the login expired)"
    );

    let wt = tempfile::tempdir().unwrap();
    assert!(
        std::process::Command::new("git")
            .arg("init")
            .arg(wt.path())
            .status()
            .unwrap()
            .success()
    );
    let rec = EventRecorder::default();
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(rec.clone()));
    let req = TurnRequest {
        cwd: wt.path().into(),
        system_prompt: "You are a concise coding agent.".into(),
        prompt: "Create a file named hello.txt containing exactly: ok\nThen stop. Do not do anything else.".into(),
        permission_mode: PermissionMode::Bypass,
        ..Default::default()
    };
    let res = tokio::time::timeout(Duration::from_secs(180), p.run_turn(req, cx))
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("{e}\nstderr: {}", e.partial.stderr));
    assert!(!res.session_id.is_empty(), "empty thread id");
    assert!(res.duration_ms > 0);
    let steps = rec.take().iter().filter(|e| e.kind() == "step").count();
    let body = std::fs::read_to_string(wt.path().join("hello.txt"))
        .unwrap_or_else(|e| panic!("expected cwd edit: {e} (text={:?} steps={steps})", res.text));
    assert_eq!(body.trim_end(), "ok");
    assert!(
        !wt.path().join(".codex").exists(),
        "cwd must not contain .codex/"
    );
}

#[tokio::test]
async fn live_structured_output() {
    if !crate::support::live("codex") {
        eprintln!("skipped: set SADDLER_LIVE=1 with codex installed");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let p = CodexProvider::new(CodexConfig {
        home: home.path().into(),
        ..Default::default()
    });
    let wt = tempfile::tempdir().unwrap();
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(EventRecorder::default()));
    let req = TurnRequest {
        cwd: wt.path().into(),
        prompt: "What is 2+3? Do not run any tools.".into(),
        output_schema: Some(crate::support::sum_schema()),
        ..Default::default()
    };
    let res = tokio::time::timeout(Duration::from_secs(180), p.run_turn(req, cx))
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("{e}\nstderr: {}", e.partial.stderr));
    assert!(!res.is_error, "{res:?}");
    assert_eq!(
        res.structured_output,
        Some(serde_json::json!({"answer": 5}))
    );
}

/// A solid red 8×8 PNG.
const RED_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAAEUlEQVR42mP4z8CAFTEMLQkAKP8/wc53yE8AAAAASUVORK5CYII=";

#[tokio::test]
async fn live_image_input() {
    if !crate::support::live("codex") {
        eprintln!("skipped: set SADDLER_LIVE=1 with codex installed");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let p = CodexProvider::new(CodexConfig {
        home: home.path().into(),
        ..Default::default()
    });
    let wt = tempfile::tempdir().unwrap();
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(EventRecorder::default()));
    let req = TurnRequest {
        cwd: wt.path().into(),
        prompt: format!(
            "What color is this image? Answer with one word and do not run any tools.\n{}",
            saddler_core::attach::marker("swatch")
        ),
        images: vec![saddler_core::UserImage {
            id: "swatch".into(),
            name: "swatch.png".into(),
            mime: "image/png".into(),
            data: RED_PNG.into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let res = tokio::time::timeout(Duration::from_secs(180), p.run_turn(req, cx))
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("{e}\nstderr: {}", e.partial.stderr));
    assert!(!res.is_error, "{res:?}");
    assert!(res.text.to_lowercase().contains("red"), "{:?}", res.text);
}

#[tokio::test]
async fn live_host_tool() {
    let home = tempfile::tempdir().unwrap();
    let p = CodexProvider::new(CodexConfig {
        home: home.path().into(),
        ..Default::default()
    });
    if !crate::host_tool::ready(&p).await {
        return;
    }
    let wt = tempfile::tempdir().unwrap();
    let req = TurnRequest {
        cwd: wt.path().into(),
        ..Default::default()
    };
    crate::host_tool::check(&p, req).await;
}
