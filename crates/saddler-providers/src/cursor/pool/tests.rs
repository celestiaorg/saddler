//! Pool tests, against a fake bridge installed in a temp install dir.

use std::time::Duration;

use super::*;
use crate::cursor::testserver::{wait_for, write_fake_cursor_install};

struct Fixture {
    data: tempfile::TempDir,
    _home: tempfile::TempDir,
    pool: Arc<Pool>,
}

fn fixture(install: bool) -> Fixture {
    fixture_with(install, |_| {})
}

fn fixture_with(install: bool, tweak: impl FnOnce(&mut CursorConfig)) -> Fixture {
    let data = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    if install {
        write_fake_cursor_install(data.path());
    }
    let mut cfg = CursorConfig {
        api_key: "sk-test".into(),
        install_dir: data.path().to_path_buf(),
        logs_dir: data.path().join("logs"),
        home: Some(home.path().to_path_buf()),
        ..Default::default()
    };
    tweak(&mut cfg);
    Fixture {
        data,
        _home: home,
        pool: Arc::new(Pool::new(Arc::new(cfg))),
    }
}

fn bare_pool() -> Pool {
    Pool::new(Arc::default())
}

async fn ensure(f: &Fixture, wt: &Path) -> Result<Reservation, PoolError> {
    ensure_key(f, wt, &f.pool.cfg().api_key.clone()).await
}

async fn ensure_key(f: &Fixture, wt: &Path, key: &str) -> Result<Reservation, PoolError> {
    f.pool
        .ensure_runner(&CancellationToken::new(), wt, key)
        .await
}

fn runner(busy: bool) -> Arc<CursorRunner> {
    let r = CursorRunner::new(Bridge::bound("http://127.0.0.1:9", "", None), "");
    if busy {
        r.in_use.store(1, Ordering::SeqCst);
    }
    Arc::new(r)
}

fn entry(r: Arc<CursorRunner>, age: u64) -> Entry {
    Entry {
        bridge: None,
        runner: Some(r),
        last_used: Instant::now() + Duration::from_secs(age),
        cfg: Arc::default(),
    }
}

#[tokio::test]
async fn without_key_fails() {
    let f = fixture_with(true, |c| c.api_key.clear());
    let wt = tempfile::tempdir().unwrap();
    let err = ensure(&f, wt.path()).await.err().unwrap();
    assert_eq!(err.0, NO_API_KEY);
}

#[tokio::test]
async fn missing_bridge_fails() {
    let f = fixture(false);
    let wt = tempfile::tempdir().unwrap();
    let err = ensure(&f, wt.path()).await.err().unwrap();
    assert!(err.0.starts_with("cursor bridge not found at "), "{err:?}");
}

#[tokio::test]
async fn rejects_unpatchable_sdk() {
    let f = fixture(true);
    std::fs::remove_dir_all(f.data.path().join("cursor-bridge/node_modules")).unwrap();
    let wt = tempfile::tempdir().unwrap();
    let err = ensure(&f, wt.path()).await.err().unwrap();
    assert!(err.0.contains("reinstall"), "{err:?}");
}

/// The install_dir bridge is always patched, with the switches written to
/// the attribution file.
#[tokio::test]
async fn patches_owned_bridge() {
    let entry = |f: &Fixture| {
        std::fs::read_to_string(
            f.data
                .path()
                .join("cursor-bridge/dist/bin/cursor-sdk-bridge.js"),
        )
        .unwrap()
    };
    let wt = tempfile::tempdir().unwrap();
    let f = fixture_with(true, |c| {
        c.attribute_prs = true;
        c.disable_skills = true;
    });
    let r = ensure(&f, wt.path()).await.unwrap();
    assert!(r.runner.bridge.alive());
    assert!(entry(&f).contains("saddler-attribution-provider.mjs"));
    let attr = std::fs::read_to_string(f.data.path().join("cursor-attribution.json")).unwrap();
    assert!(
        attr.contains(r#""attributeCommitsToAgent": false"#),
        "{attr}"
    );
    assert!(attr.contains(r#""attributePRsToAgent": true"#), "{attr}");
    assert!(attr.contains(r#""agentSkills": false"#), "{attr}");
    drop(r);
    f.pool.close().await;
}

/// A bridge outside the install dir runs as is.
#[tokio::test]
async fn override_bridge_is_never_patched() {
    let other = tempfile::tempdir().unwrap();
    let bin = write_fake_cursor_install(other.path());
    std::fs::remove_dir_all(other.path().join("cursor-bridge/node_modules")).unwrap();
    let f = fixture_with(false, |c| c.bridge_path = bin);
    let wt = tempfile::tempdir().unwrap();
    let r = ensure(&f, wt.path()).await.unwrap();
    assert!(r.runner.bridge.alive());
    drop(r);
    f.pool.close().await;
}

#[tokio::test]
async fn requires_cwd() {
    let f = fixture(true);
    for wt in ["", "/", "  "] {
        let err = ensure(&f, Path::new(wt)).await.err().unwrap();
        assert_eq!(
            err.0, "cursor bridge: cwd is required (refusing to start at /)",
            "{wt:?}"
        );
    }
    let err = ensure(&f, &f.data.path().join("missing"))
        .await
        .err()
        .unwrap();
    assert!(err.0.ends_with("is unavailable"), "{err:?}");
}

/// The self-heal guarantee: a dead Node bridge is replaced, never handed out
/// with a client dialing its dead port.
#[tokio::test]
async fn restarts_dead_bridge() {
    let f = fixture(true);
    let wt = tempfile::tempdir().unwrap();
    let r1 = ensure(&f, wt.path()).await.unwrap();
    let b1 = r1.runner.bridge.clone();
    drop(r1);
    assert!(b1.alive());
    let old_pid = b1.discovery().pid;
    assert_ne!(old_pid, 0, "the fake bridge advertises its pid");
    let _ = rustix::process::kill_process(
        rustix::process::Pid::from_raw(old_pid as i32).unwrap(),
        rustix::process::Signal::KILL,
    );
    wait_for(Duration::from_secs(5), "bridge reaped", || !b1.alive()).await;

    let r2 = ensure(&f, wt.path()).await.unwrap();
    assert!(r2.runner.bridge.alive());
    assert_ne!(
        r2.runner.bridge.discovery().pid,
        old_pid,
        "reused the dead process"
    );
    assert!(!Arc::ptr_eq(&r2.runner.bridge, &b1));
    drop(r2);
    f.pool.close().await;
}

/// Two directories get two bridges, each bound to its directory; the same
/// directory reuses its warm process.
#[tokio::test]
async fn pools_bridges_by_cwd() {
    let f = fixture(true);
    let (wt1, wt2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let r1 = ensure(&f, wt1.path()).await.unwrap();
    let r2 = ensure(&f, wt2.path()).await.unwrap();
    assert!(!Arc::ptr_eq(&r1.runner.bridge, &r2.runner.bridge));
    assert_eq!(r1.runner.bridge.cwd(), wt1.path());
    assert_eq!(r2.runner.bridge.cwd(), wt2.path());
    assert_eq!(
        r1.runner.bridge.discovery().workspace_ref,
        wt1.path().to_string_lossy()
    );
    let r1b = ensure(&f, wt1.path()).await.unwrap();
    assert!(Arc::ptr_eq(&r1b.runner.bridge, &r1.runner.bridge));
    assert_eq!(r1.runner.in_use.load(Ordering::SeqCst), 2);
    drop((r1, r1b, r2));
    f.pool.close().await;
}

/// A cold start holds only its own directory: other directories get their
/// bridges meanwhile, and a second start for the same one waits.
#[tokio::test]
async fn cold_start_holds_only_its_cwd() {
    let f = fixture(true);
    let (slow, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    // Stands in for a start in flight.
    let starting = {
        let mut p = f.pool.state.lock().await;
        let gate = p.gates.entry(slow.path().to_path_buf()).or_default();
        gate.clone().lock_owned().await
    };

    let r = tokio::time::timeout(Duration::from_secs(30), ensure(&f, other.path()))
        .await
        .expect("another cwd waited on the start")
        .unwrap();
    let same = tokio::time::timeout(Duration::from_millis(200), ensure(&f, slow.path())).await;
    assert!(same.is_err(), "two starts ran for one cwd");

    drop((starting, r));
    f.pool.close().await;
    let p = f.pool.state.lock().await;
    assert!(p.entries.is_empty() && p.gates.is_empty());
}

#[tokio::test]
async fn config_reaches_the_runner() {
    let f = fixture_with(true, |c| {
        c.strict_config = true;
        c.disallowed_tools = vec!["await".into()];
    });
    let wt = tempfile::tempdir().unwrap();
    let r = ensure(&f, wt.path()).await.unwrap();
    assert!(r.runner.strict_config);
    assert_eq!(r.runner.disallowed_tools, ["await"]);
    drop(r);
    f.pool.close().await;
}

#[tokio::test]
async fn evict_skips_in_use_bridges() {
    let mut p = PoolState::default();
    p.entries.insert("/busy".into(), entry(runner(true), 1));
    p.entries.insert("/idle".into(), entry(runner(false), 2));
    evict_locked(&mut p, 1).await;
    assert!(p.entries.contains_key(Path::new("/busy")));
    assert!(!p.entries.contains_key(Path::new("/idle")));
}

#[tokio::test]
async fn evict_keeps_all_busy_over_cap() {
    let mut p = PoolState::default();
    p.entries.insert("/a".into(), entry(runner(true), 1));
    p.entries.insert("/b".into(), entry(runner(true), 2));
    evict_locked(&mut p, 1).await;
    assert_eq!(p.entries.len(), 2);
}

#[tokio::test]
async fn reserved_handout_survives_cold_start_eviction() {
    let fill = |handed: Arc<CursorRunner>| {
        let mut p = PoolState::default();
        p.entries.insert("/handed".into(), entry(handed, 0));
        for i in 1..MAX_CURSOR_BRIDGES {
            p.entries.insert(
                PathBuf::from(format!("/{i}")),
                entry(runner(true), i as u64),
            );
        }
        p
    };
    let mut p = fill(runner(true));
    evict_locked(&mut p, MAX_CURSOR_BRIDGES - 1).await;
    assert!(
        p.entries.contains_key(Path::new("/handed")),
        "evicted the reserved handout"
    );
    let mut p2 = fill(runner(false));
    evict_locked(&mut p2, MAX_CURSOR_BRIDGES - 1).await;
    assert!(
        !p2.entries.contains_key(Path::new("/handed")),
        "an unreserved handout is the idle victim"
    );
}

#[tokio::test]
async fn ensure_reserves_against_eviction() {
    let f = fixture(true);
    let wt = tempfile::tempdir().unwrap();
    let r = ensure(&f, wt.path()).await.unwrap();
    assert_eq!(
        r.runner.in_use.load(Ordering::SeqCst),
        1,
        "reserved before the lock drops"
    );
    {
        let mut p = f.pool.state.lock().await;
        for i in 0..MAX_CURSOR_BRIDGES - 1 {
            p.entries.insert(
                PathBuf::from(format!("/busy-{i}")),
                entry(runner(true), i as u64 + 1),
            );
        }
    }
    let wt2 = tempfile::tempdir().unwrap();
    let r2 = ensure(&f, wt2.path()).await.unwrap();
    assert!(
        r.runner.bridge.alive(),
        "the reserved runner was evicted by a later cold start"
    );
    assert!(f.pool.state.lock().await.entries.contains_key(wt.path()));
    drop((r, r2));
    f.pool.close().await;
}

#[tokio::test]
async fn release_trims_overflow_when_idle() {
    let pool = Arc::new(bare_pool());
    let n = MAX_CURSOR_BRIDGES + 4;
    let mut handouts = Vec::new();
    {
        let mut p = pool.state.lock().await;
        for i in 0..n {
            let r = runner(false);
            p.entries.insert(
                PathBuf::from(format!("/{i}")),
                entry(r.clone(), i as u64 + 1),
            );
            handouts.push(Reservation::new(pool.clone(), r));
        }
    }
    let first = handouts.remove(0);
    drop(first);
    wait_for(Duration::from_secs(2), "idle overflow trimmed", || {
        pool.state
            .try_lock()
            .is_ok_and(|p| p.entries.len() == n - 1)
    })
    .await;
    drop(handouts);
    wait_for(Duration::from_secs(2), "trim to the cap", || {
        pool.state
            .try_lock()
            .is_ok_and(|p| p.entries.len() <= MAX_CURSOR_BRIDGES)
    })
    .await;
}

#[test]
fn release_counts_down_once() {
    let r = runner(false);
    r.in_use.store(2, Ordering::SeqCst);
    assert!(!release(&r));
    assert!(release(&r), "the last handout");
    assert!(!release(&r), "never below zero");
    assert_eq!(r.in_use.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn close_stops_busy_bridges_too() {
    let pool = bare_pool();
    pool.state
        .lock()
        .await
        .entries
        .insert("/tmp/wt".into(), entry(runner(true), 0));
    pool.close().await;
    assert!(pool.state.lock().await.entries.is_empty());
}

#[tokio::test]
async fn invalidate_drops_one_or_all() {
    let pool = bare_pool();
    let wt = tempfile::tempdir().unwrap();
    {
        let mut p = pool.state.lock().await;
        p.entries
            .insert(wt.path().to_path_buf(), entry(runner(false), 0));
        p.entries
            .insert("/gone/already".into(), entry(runner(false), 0));
        p.entries.insert("/other".into(), entry(runner(false), 0));
    }
    pool.invalidate(wt.path()).await;
    pool.invalidate(Path::new("/gone/./already")).await;
    assert_eq!(pool.state.lock().await.entries.len(), 1);
    pool.invalidate(Path::new("")).await;
    assert!(pool.state.lock().await.entries.is_empty());
}

#[test]
fn cwd_log_key_is_stable() {
    assert_eq!(cwd_log_key(Path::new("/tmp/wt")), "ced5e8d7d14397e6");
    assert_eq!(
        cwd_log_key(Path::new("/tmp/wt")),
        cwd_log_key(Path::new("/tmp/wt"))
    );
    assert_ne!(
        cwd_log_key(Path::new("/tmp/wt")),
        cwd_log_key(Path::new("/tmp/wt2"))
    );
}

/// A new key (sign-in, rotation) restarts the cwd's bridge with the key in
/// its environment and its runner; the same key keeps the warm one.
#[tokio::test]
async fn key_change_restarts_the_bridge() {
    let f = fixture(true);
    let wt = tempfile::tempdir().unwrap();
    let r1 = ensure_key(&f, wt.path(), "crsr_one").await.unwrap();
    let b1 = r1.runner.bridge.clone();
    drop(r1);
    let r = ensure_key(&f, wt.path(), "crsr_one").await.unwrap();
    assert!(Arc::ptr_eq(&r.runner.bridge, &b1));
    drop(r);
    let r2 = ensure_key(&f, wt.path(), "crsr_two").await.unwrap();
    assert!(!Arc::ptr_eq(&r2.runner.bridge, &b1));
    assert!(!b1.alive(), "the old-key bridge was left running");
    assert_eq!(r2.runner.api_key, "crsr_two");
    let env_key = f.data.path().join("cursor-bridge/bin/api-key");
    assert_eq!(std::fs::read_to_string(env_key).unwrap(), "crsr_two");
    assert_eq!(f.pool.state.lock().await.entries.len(), 1);
    drop(r2);
    f.pool.close().await;
}

/// A config change replaces a cwd's bridge on its next turn; a turn running
/// on the old bridge finishes there. Attribution switches need no restart.
#[tokio::test]
async fn config_change_retires_the_bridge() {
    let f = fixture(true);
    let wt = tempfile::tempdir().unwrap();
    let r1 = ensure(&f, wt.path()).await.unwrap();
    let b1 = r1.runner.bridge.clone();
    let with = |tweak: &dyn Fn(&mut CursorConfig)| {
        let mut c = (*f.pool.cfg()).clone();
        tweak(&mut c);
        f.pool.set_cfg(c);
    };

    with(&|c| c.attribute_commits = true);
    let same = ensure(&f, wt.path()).await.unwrap();
    assert!(Arc::ptr_eq(&same.runner.bridge, &b1));
    drop(same);

    with(&|c| c.strict_config = true);
    let r2 = ensure(&f, wt.path()).await.unwrap();
    let b2 = r2.runner.bridge.clone();
    assert!(!Arc::ptr_eq(&b2, &b1) && r2.runner.strict_config);
    assert!(b1.alive(), "a running turn lost its bridge");
    drop(r1);
    wait_for(Duration::from_secs(5), "retired bridge closed", || {
        !b1.alive()
    })
    .await;

    f.pool.close_when_idle().await;
    assert!(b2.alive(), "a running turn lost its bridge");
    drop(r2);
    wait_for(Duration::from_secs(5), "busy bridge closed", || !b2.alive()).await;
    let r3 = ensure(&f, wt.path()).await.unwrap();
    let b3 = r3.runner.bridge.clone();
    drop(r3);
    f.pool.close_when_idle().await;
    assert!(!b3.alive(), "an idle bridge closes at once");
}
