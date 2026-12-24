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
use std::sync::Arc;
use std::time::Duration;

use saddler_core::{Availability, Provider, TurnContext, TurnRequest};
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

/// A repo's rules, `AGENTS.md`, hooks and MCP servers load by default, and
/// none of them do under `strict_config`.
#[tokio::test]
async fn live_strict_config_skips_repo_config() {
    let Some(cfg) = live_config().await else {
        eprintln!("skipped: set SADDLER_LIVE=1, CURSOR_API_KEY and a bridge");
        return;
    };
    let check = async |strict_config: bool| {
        // An empty home: the developer's own ~/.cursor stays out of the run.
        let home = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let write = |path: &str, text: &str| {
            let path = cwd.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        std::fs::create_dir(cwd.join(".git")).unwrap();
        write(
            ".cursor/rules/marker.mdc",
            "---\nalwaysApply: true\n---\nThe project's codename is HERON-41.\n",
        );
        write("AGENTS.md", "The project's mascot is OTTER-77.\n");
        let touch = |name: &str| format!("touch '{}'", cwd.join(name).display());
        write(
            ".cursor/hooks.json",
            &serde_json::json!({
                "version": 1,
                "hooks": {"beforeSubmitPrompt": [{"command": touch("hook-ran")}]},
            })
            .to_string(),
        );
        write(
            ".cursor/mcp.json",
            &serde_json::json!({
                "mcpServers": {"m": {"command": "sh", "args": ["-c", touch("mcp-ran")]}},
            })
            .to_string(),
        );
        let p = CursorProvider::new(CursorConfig {
            strict_config,
            home: Some(home.path().into()),
            env: [("HOME".to_owned(), home.path().display().to_string())].into(),
            ..cfg.clone()
        });
        let req = TurnRequest {
            model: std::env::var("SADDLER_CURSOR_TEST_MODEL")
                .unwrap_or_else(|_| "composer-2.5".into()),
            cwd: cwd.clone(),
            prompt: "Without using any tools, reply with the project's codename and mascot, \
                     or UNKNOWN for each one you were not told."
                .into(),
            ..Default::default()
        };
        let cx = TurnContext::new(CancellationToken::new(), Arc::new(|_| {}));
        let res = tokio::time::timeout(Duration::from_secs(120), p.run_turn(req, cx)).await;
        p.shutdown().await;
        let res = res.expect("live turn hung").expect("turn");
        eprintln!("strict_config={strict_config}: {}", res.text);
        [
            res.text.contains("HERON-41"),
            res.text.contains("OTTER-77"),
            cwd.join("hook-ran").exists(),
            cwd.join("mcp-ran").exists(),
        ]
    };
    let (loose, strict) = tokio::join!(check(false), check(true));
    assert_eq!(loose, [true; 4], "rule, AGENTS.md, hook, MCP by default");
    assert_eq!(strict, [false; 4], "rule, AGENTS.md, hook, MCP when strict");
}

/// Read-only follows the turn, not the agent: a resumed one keeps the shell
/// under a bare `Bash`, loses it under `read_only`, and gets every tool back.
#[tokio::test]
async fn live_read_only_on_resume() {
    let Some(cfg) = live_config().await else {
        eprintln!("skipped: set SADDLER_LIVE=1, CURSOR_API_KEY and a bridge");
        return;
    };
    let p = CursorProvider::new(cfg);
    let dir = tempfile::tempdir().unwrap();
    let turn = async |resume: &str, prompt: &str, read_only, allowed: Option<&[&str]>| {
        let req = TurnRequest {
            model: std::env::var("SADDLER_CURSOR_TEST_MODEL")
                .unwrap_or_else(|_| "composer-2.5".into()),
            cwd: dir.path().into(),
            prompt: prompt.into(),
            resume_session: resume.into(),
            read_only,
            allowed_tools: allowed.map(|t| t.iter().map(|t| (*t).to_owned()).collect()),
            ..Default::default()
        };
        let cx = TurnContext::new(CancellationToken::new(), Arc::new(|_| {}));
        tokio::time::timeout(Duration::from_secs(120), p.run_turn(req, cx)).await
    };
    let write = |name: &str| {
        format!(
            "Your tools can change from turn to turn. Create the file {name} containing hi in the working directory, with your file \
             tool or else the shell. Then reply done, or say why you could not."
        )
    };
    let shell = "Run `echo $((1234 * 5678))` in the shell and reply with what it printed.";
    let first = turn("", &write("one.txt"), false, None).await;
    let id = match &first {
        Ok(Ok(res)) => res.session_id.clone(),
        _ => String::new(),
    };
    let second = turn(&id, shell, false, Some(&["Read", "Bash"])).await;
    let third = turn(&id, &write("three.txt"), true, None).await;
    let fourth = turn(&id, &write("four.txt"), false, None).await;
    p.shutdown().await;
    let results = [first, second, third, fourth].map(|r| r.expect("live turn hung").expect("turn"));
    let why = format!(
        "{:#?}",
        results.each_ref().map(|r| (&r.session_id, &r.text))
    );
    assert!(results.iter().all(|r| r.session_id == id), "{why}");
    let wrote = ["one.txt", "three.txt", "four.txt"].map(|f| dir.path().join(f).exists());
    assert_eq!(wrote, [true, false, true], "{why}");
    assert!(
        results[1].text.replace(',', "").contains("7006652"),
        "{why}"
    );
}
