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

use saddler_core::event::{COMPACT_DONE, COMPACT_STARTED};
use saddler_core::testing::EventRecorder;
use saddler_core::{AgentEvent, PermissionMode, Provider, TurnContext, TurnRequest};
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

async fn live_request() -> Option<(CodexProvider, [tempfile::TempDir; 2], TurnRequest)> {
    live_request_with(CodexConfig::default()).await
}

async fn live_request_with(
    cfg: CodexConfig,
) -> Option<(CodexProvider, [tempfile::TempDir; 2], TurnRequest)> {
    let home = tempfile::tempdir().unwrap();
    let p = CodexProvider::new(CodexConfig {
        home: home.path().into(),
        ..cfg
    });
    if !crate::host_tool::ready(&p).await {
        return None;
    }
    let wt = tempfile::tempdir().unwrap();
    let req = TurnRequest {
        cwd: wt.path().into(),
        ..Default::default()
    };
    Some((p, [home, wt], req))
}

#[tokio::test]
async fn live_host_tool() {
    if let Some((p, _dirs, req)) = live_request().await {
        crate::host_tool::check(&p, req).await;
    }
}

#[tokio::test]
async fn live_refuses_writes() {
    if let Some((p, _dirs, req)) = live_request().await {
        crate::host_tool::check_refuses_writes(&p, req).await;
    }
}

#[tokio::test]
async fn live_read_only_tools_overlap() {
    if let Some((p, _dirs, req)) = live_request().await {
        crate::host_tool::check_read_only_overlap(&p, req).await;
    }
}

#[tokio::test]
async fn live_attached_server_follows_the_mode() {
    if let Some((p, _dirs, req)) = live_request().await {
        crate::host_tool::check_attached_server(&p, req).await;
    }
}

/// Read-only turns that Codex cannot sandbox itself.
#[tokio::test]
async fn live_external_sandbox() {
    let cfg = CodexConfig {
        external_sandbox: true,
        ..Default::default()
    };
    if let Some((p, _dirs, req)) = live_request_with(cfg).await {
        tokio::join!(
            crate::host_tool::check_refuses_writes(&p, req.clone()),
            crate::host_tool::check_attached_server(&p, req),
        );
    }
}

#[tokio::test]
async fn live_compaction() {
    let cfg = CodexConfig {
        config_overrides: vec!["model_auto_compact_token_limit=9000".into()],
        ..Default::default()
    };
    let Some((p, _dirs, req)) = live_request_with(cfg).await else {
        return;
    };
    let rec = EventRecorder::default();
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(rec.clone()));
    let req = TurnRequest {
        prompt: "Run `echo hi` in the shell, then reply done.".into(),
        ..req
    };
    p.run_turn(req, cx).await.unwrap();
    let compacts: Vec<_> = rec
        .take()
        .into_iter()
        .filter_map(|e| match e {
            AgentEvent::Compact {
                status, pre_tokens, ..
            } => Some((status, pre_tokens > 0)),
            _ => None,
        })
        .collect();
    let started = (COMPACT_STARTED.to_owned(), true);
    assert_eq!(compacts.first(), Some(&started), "{compacts:?}");
    assert_eq!(
        compacts.get(1),
        Some(&(COMPACT_DONE.to_owned(), true)),
        "{compacts:?}"
    );
}

#[tokio::test]
async fn live_steer_image() {
    if let Some((p, _dirs, req)) = live_request().await {
        crate::host_tool::check_steer_image(&p, req).await;
    }
}
