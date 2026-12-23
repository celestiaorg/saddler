//! Cursor provider integration tests.
//!
//! The live smoke is opt-in and costs real Cursor usage:
//!
//! ```text
//! SADDLER_LIVE=1 CURSOR_API_KEY=… SADDLER_CURSOR_INSTALL_DIR=/path/to/install \
//!   cargo test -p saddler-providers --test cursor -- live
//! ```
//!
//! `SADDLER_CURSOR_INSTALL_DIR` holds a bridge from `CursorProvider::install`
//! (patched), installed there first when missing; `SADDLER_CURSOR_TEST_BRIDGE`
//! runs another bridge as is instead.
//! Not `CURSOR_SDK_BRIDGE_BIN`: every provider in the run reads that one.

use std::path::PathBuf;

use saddler_core::{Availability, Provider, TurnRequest};
use saddler_providers::cursor::{CursorConfig, CursorProvider};
use tokio_util::sync::CancellationToken;

#[path = "support/host_tool.rs"]
mod host_tool;

fn live() -> bool {
    std::env::var("SADDLER_LIVE").as_deref() == Ok("1")
}

fn install_dir() -> PathBuf {
    std::env::var_os("SADDLER_CURSOR_INSTALL_DIR")
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// Downloads, verifies and patches the pinned wheel unless a bridge is there.
async fn install_if_missing(cfg: &CursorConfig) {
    if cfg.install_dir.as_os_str().is_empty() || cfg.install_dir.join("cursor-bridge").exists() {
        return;
    }
    CursorProvider::new(cfg.clone())
        .install(&CancellationToken::new(), &|_| {})
        .await
        .expect("install the pinned cursor-sdk bridge");
}

async fn live_config() -> Option<CursorConfig> {
    let key = std::env::var("CURSOR_API_KEY").unwrap_or_default();
    if !live() || key.is_empty() {
        return None;
    }
    let cfg = CursorConfig {
        api_key: key,
        install_dir: install_dir(),
        bridge_path: std::env::var_os("SADDLER_CURSOR_TEST_BRIDGE")
            .map(PathBuf::from)
            .unwrap_or_default(),
        strict_config: true,
        ..Default::default()
    };
    install_if_missing(&cfg).await;
    (CursorProvider::new(cfg.clone()).availability() == Availability::Ready).then_some(cfg)
}

/// The pinned wheel still downloads, matches its sha256 and takes the patch.
/// Needs no API key.
#[tokio::test]
async fn live_install() {
    let dir = install_dir();
    if !live() || dir.as_os_str().is_empty() {
        eprintln!("skipped: set SADDLER_LIVE=1 and SADDLER_CURSOR_INSTALL_DIR");
        return;
    }
    let cfg = CursorConfig {
        api_key: "unused".into(),
        install_dir: dir,
        ..Default::default()
    };
    install_if_missing(&cfg).await;
    assert_eq!(CursorProvider::new(cfg).availability(), Availability::Ready);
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
    let Some(cfg) = live_config().await else {
        eprintln!("skipped: set SADDLER_LIVE=1, CURSOR_API_KEY and a bridge");
        return;
    };
    let p = CursorProvider::new(cfg);
    if !host_tool::ready(&p).await {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let req = TurnRequest {
        model: std::env::var("SADDLER_CURSOR_TEST_MODEL").unwrap_or_else(|_| "composer-2.5".into()),
        cwd: dir.path().into(),
        ..Default::default()
    };
    let res = host_tool::check(&p, req.clone()).await;
    assert!(res.session_id.starts_with("agent-"), "{res:?}");
    // Each check serves its tools on a new URL: a resumed agent must use it.
    let again = TurnRequest {
        resume_session: res.session_id.clone(),
        ..req.clone()
    };
    let again = host_tool::check(&p, again).await;
    assert_eq!(
        again.session_id, res.session_id,
        "the agent was not resumed"
    );
    host_tool::check_refuses_writes(&p, req.clone()).await;
    host_tool::check_steer_image(&p, req).await;
    p.release_cwd(dir.path()).await.unwrap();
    p.shutdown().await;
}
