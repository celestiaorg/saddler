//! The provider surface: availability and caps, the bridge self-heal, the
//! status probes, the catalog and cwd release, against a fake bridge.

use saddler_core::{AgentEvent, ErrorKind, Provider, TurnContext, TurnRequest};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::cursor::testserver::write_fake_cursor_install;
use crate::cursor::turn::tests::{Rec, kinds};

struct Fixture {
    data: tempfile::TempDir,
    home: tempfile::TempDir,
    p: CursorProvider,
}

fn fixture(install: bool, key: &str) -> Fixture {
    let data = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    if install {
        write_fake_cursor_install(data.path());
    }
    let p = CursorProvider::new(CursorConfig {
        api_key: key.into(),
        install_dir: data.path().to_path_buf(),
        logs_dir: data.path().join("logs"),
        home: Some(home.path().to_path_buf()),
        ..Default::default()
    });
    Fixture { data, home, p }
}

fn marker(f: &Fixture, name: &str, body: &str) {
    std::fs::write(f.data.path().join("cursor-bridge/bin").join(name), body).unwrap();
}

fn turn_req(wt: &Path) -> TurnRequest {
    TurnRequest {
        cwd: wt.to_path_buf(),
        model: "composer-2.5".into(),
        prompt: "go".into(),
        ..Default::default()
    }
}

async fn turn_with(
    p: &CursorProvider,
    req: TurnRequest,
    cancel: CancellationToken,
) -> (Result<TurnResult, ProviderError>, Vec<AgentEvent>) {
    let rec = Rec::default();
    let res = p.run_turn(req, TurnContext::new(cancel, rec.sink())).await;
    (res, rec.all())
}

async fn turn(
    p: &CursorProvider,
    wt: &Path,
    cancel: CancellationToken,
) -> (Result<TurnResult, ProviderError>, Vec<AgentEvent>) {
    turn_with(p, turn_req(wt), cancel).await
}

#[test]
fn identity_and_caps() {
    let f = fixture(false, "");
    assert_eq!((f.p.id(), f.p.label()), ("cursor", "Cursor"));
    let c = f.p.caps();
    assert_eq!(c.permission, saddler_core::PermissionRoute::None);
    assert_eq!(c.steer, saddler_core::SteerSupport::LiveOrRestart);
    assert!(
        !c.can_disable_tools && !c.native_fork && c.images && c.user_mcp.http && c.user_mcp.stdio
    );
}

#[test]
fn availability_wording() {
    let f = fixture(true, "");
    assert_eq!(
        f.p.availability(),
        Availability::Unavailable(NO_API_KEY.into())
    );
    let Availability::Unavailable(why) = fixture(false, "sk-test").p.availability() else {
        panic!("no bridge");
    };
    assert!(why.starts_with("cursor bridge not found at "), "{why}");
    assert_eq!(
        fixture(true, "sk-test").p.availability(),
        Availability::Ready
    );
}

#[test]
fn model_helpers() {
    let f = fixture(false, "");
    let flags: Flags = [("context".to_owned(), "1m".to_owned())].into();
    assert_eq!(f.p.resolve_model("composer-2.5", &flags), "composer-2.5");
    assert_eq!(f.p.context_window("composer-2.5", &Flags::new()), 200_000);
    assert_eq!(f.p.context_window("gpt-5.6-sol", &flags), 1_000_000);
    assert!(
        f.p.oneshot_flags("composer-2.5").is_empty(),
        "no default effort for Cursor"
    );
    assert_eq!(f.p.model_label("composer-2.5"), "composer-2.5");
}

#[test]
fn resume_handles() {
    let f = fixture(false, "");
    assert!(f.p.resume_handle_fits(""));
    assert!(f.p.resume_handle_fits("agent-123"));
    assert!(!f.p.resume_handle_fits("0b9a6c2e-uuid"));
}

#[test]
fn display_delegates_to_cursor_vocabulary() {
    let f = fixture(false, "");
    assert_eq!(
        f.p.display_tool("shell", r#"{"command":"ls"}"#).name,
        "Bash"
    );
    assert_eq!(
        crate::cursor::cursor_tool_result_text(
            "read",
            r#"{"status":"success","value":{"content":"x"}}"#
        ),
        "x"
    );
    assert_eq!(
        crate::display::summarize_display_input(&f.p, "read", r#"{"path":"/wt/a.go"}"#),
        "/wt/a.go"
    );
}

#[test]
fn died_before_turn() {
    assert!(cursor_died_before_turn(&Error::msg(
        "cursor create agent: dial tcp: connection refused"
    )));
    assert!(!cursor_died_before_turn(&Error::msg(
        "cursor run: dial tcp: connection refused"
    )));
    assert!(!cursor_died_before_turn(&Error::msg(
        "cursor auth failed: connection refused"
    )));
    assert!(!cursor_died_before_turn(&Error::msg("some other error")));
}

#[tokio::test]
async fn run_turn_unavailable_without_key() {
    let f = fixture(true, "");
    let wt = tempfile::tempdir().unwrap();
    let (res, _) = turn(&f.p, wt.path(), CancellationToken::new()).await;
    let e = res.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unavailable);
    assert_eq!(e.message, NO_API_KEY);
}

#[tokio::test]
async fn run_turn_through_the_pool() {
    let f = fixture(true, "sk-test");
    let wt = tempfile::tempdir().unwrap();
    let (res, evs) = turn(&f.p, wt.path(), CancellationToken::new()).await;
    let r = res.unwrap();
    assert!(r.text.starts_with("fake ok "), "{r:?}");
    assert!(r.session_id.starts_with("agent-fake-"));
    assert_eq!(r.duration_ms, 7);
    assert_eq!(kinds(&evs), ["init", "result"]);
    // The reservation is released after the turn.
    let p = f.p.pool.state.lock().await;
    let e = p.entries.values().next().unwrap();
    assert_eq!(
        e.runner
            .as_ref()
            .unwrap()
            .in_use
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    drop(p);
    f.p.shutdown().await;
    assert!(f.p.pool.state.lock().await.entries.is_empty());
}

/// The schema rides SendOptions.outputSchema; RunResult.structuredOutput
/// becomes the turn's structured output, and a finished run without one
/// (reply did not match) fails the turn.
#[tokio::test]
async fn structured_output_through_the_bridge() {
    let f = fixture(true, "sk-test");
    let wt = tempfile::tempdir().unwrap();
    let schema = serde_json::json!({
        "type": "object",
        "properties": {"answer": {"type": "string"}},
        "required": ["answer"],
    });
    let req = || TurnRequest {
        output_schema: Some(saddler_core::OutputSchema {
            name: "answer".into(),
            schema: schema.clone(),
        }),
        ..turn_req(wt.path())
    };
    let want = serde_json::json!({ "schema": schema });

    let (res, evs) = turn_with(&f.p, req(), CancellationToken::new()).await;
    let r = res.unwrap();
    assert!(!r.is_error, "{r:?}");
    assert_eq!(r.structured_output.as_ref(), Some(&want));
    let end = evs.iter().find_map(|e| match e {
        AgentEvent::TurnEnd(r) => Some(r),
        _ => None,
    });
    assert_eq!(end.and_then(|r| r.structured_output.as_ref()), Some(&want));

    let (res, _) = turn(&f.p, wt.path(), CancellationToken::new()).await;
    assert_eq!(res.unwrap().structured_output, None);

    marker(&f, "send-mode", "nomatch");
    let (res, _) = turn_with(&f.p, req(), CancellationToken::new()).await;
    let r = res.unwrap();
    assert!(r.is_error);
    assert_eq!(r.subtype, "error_structured_output");
    assert_eq!(r.structured_output, None);
    f.p.shutdown().await;
}

/// A bridge whose port dies before anything streamed (CreateAgent refused)
/// is replaced and the turn retried once.
#[tokio::test]
async fn run_turn_self_heals_a_dead_port() {
    let f = fixture(true, "sk-test");
    marker(&f, "refuse-once", "");
    let wt = tempfile::tempdir().unwrap();
    let (res, evs) = turn(&f.p, wt.path(), CancellationToken::new()).await;
    let r = res.unwrap_or_else(|e| panic!("self-heal failed: {}", e.message));
    assert!(r.text.starts_with("fake ok "));
    assert!(!f.data.path().join("cursor-bridge/bin/refuse-once").exists());
    assert_eq!(
        kinds(&evs),
        ["init", "result"],
        "nothing streamed from the dead bridge"
    );
    f.p.shutdown().await;
}

#[tokio::test]
async fn status_probes() {
    let f = fixture(false, "sk-test");
    let s = f.p.cursor_status().await;
    assert!(
        !s.bridge_installed && s.error.starts_with("cursor bridge not found"),
        "{s:?}"
    );

    let f = fixture(true, "");
    let s = f.p.cursor_status().await;
    assert!(s.bridge_installed && !s.authenticated);
    assert_eq!(s.error, NO_API_KEY);

    let f = fixture(true, "sk-test");
    std::fs::write(
        f.data.path().join("cursor-bridge/manifest.json"),
        r#"{"sdkVersion":"1.0.27"}"#,
    )
    .unwrap();
    assert!(f.p.cached_models().is_empty());
    let s = f.p.cursor_status().await;
    assert!(s.bridge_installed && s.authenticated, "{s:?}");
    assert_eq!(
        (s.bridge_version.as_str(), s.pinned_version.as_str()),
        ("1.0.27", crate::cursor::PINNED_SDK_VERSION)
    );
    assert!(s.update_available);
    assert_eq!(s.model_count, 3);
    assert_eq!(
        (
            s.email.as_str(),
            s.account.as_str(),
            s.api_key_name.as_str(),
            s.name.as_str()
        ),
        ("dev@example.com", "dev@example.com", "laptop", "Ada")
    );
    // The probe warms the offline catalog.
    let cached: Vec<String> =
        f.p.cached_models()
            .into_iter()
            .map(|m| m.model_ref)
            .collect();
    assert_eq!(cached, ["cursor/composer-2.5", "cursor/gpt-5.6-sol"]);
    let ps: ProviderStatus = f.p.status().await;
    assert!(ps.installed && ps.authenticated, "{ps:?}");
    assert_eq!(ps.login_method, "API key laptop");

    let bad = fixture(true, "sk-bad");
    let s = bad.p.cursor_status().await;
    assert_eq!(s.error, "that API key was rejected by Cursor");
    let ps: ProviderStatus = bad.p.status().await;
    assert_eq!(ps.error, "that API key was rejected by Cursor");
}

#[tokio::test]
async fn test_key() {
    let f = fixture(true, "");
    let s = f.p.test_key("").await;
    assert_eq!(s.error, "Enter an API key first.");
    let s = f.p.test_key("sk-draft").await;
    assert!(
        s.authenticated && s.bridge_installed && s.model_count == 3,
        "{s:?}"
    );
    assert!(f.p.cached_models().is_empty(), "a draft key fills no cache");
    // An empty draft falls back to the configured key.
    let s = fixture(true, "sk-test").p.test_key("").await;
    assert!(s.authenticated);
}

#[tokio::test]
async fn live_models() {
    let unkeyed = fixture(true, "").p.models().await.unwrap_err();
    assert_eq!(unkeyed.kind, ErrorKind::Unavailable);
    let f = fixture(true, "sk-test");
    let refs: Vec<String> =
        f.p.models()
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.model_ref)
            .collect();
    assert_eq!(refs, ["cursor/composer-2.5", "cursor/gpt-5.6-sol"]);
    assert_eq!(f.p.cached_models().len(), 2);
    let none = fixture(false, "sk-test").p.models().await.unwrap_err();
    assert_eq!(none.kind, ErrorKind::Unavailable, "not installed");
}

#[tokio::test]
async fn release_cwd_drops_bridge_and_project_dirs() {
    let f = fixture(true, "sk-test");
    let wt = tempfile::tempdir().unwrap();
    let (res, _) = turn(&f.p, wt.path(), CancellationToken::new()).await;
    res.unwrap();
    let slug = crate::cursor::cursor_project_slug(&wt.path().to_string_lossy());
    let proj = f.home.path().join(".cursor/projects").join(&slug);
    assert!(proj.join("terminals").is_dir());
    f.p.release_cwd(wt.path()).await.unwrap();
    assert!(!proj.exists());
    assert!(f.p.pool.state.lock().await.entries.is_empty());
    f.p.release_cwd(wt.path()).await.unwrap();

    // A failure reads as a sentence.
    use std::os::unix::fs::PermissionsExt;
    let projects = f.home.path().join(".cursor/projects");
    std::fs::create_dir_all(projects.join(&slug).join("x")).unwrap();
    std::fs::set_permissions(&projects, std::fs::Permissions::from_mode(0o500)).unwrap();
    let err = f.p.release_cwd(wt.path()).await.unwrap_err();
    std::fs::set_permissions(&projects, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        err.message
            .starts_with("Could not remove Cursor project dirs: "),
        "{}",
        err.message
    );
}

#[test]
fn context_window_for_a_session_model() {
    let f = fixture(false, "");
    assert_eq!(
        f.p.context_window("gemini-3.1-pro", &Default::default()),
        1_000_000
    );
}
