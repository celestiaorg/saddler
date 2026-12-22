//! Warm bridges, one per working directory. A single shared bridge with the
//! GUI's cwd "/" leaves agent shells at disk root even with `local.cwd` set,
//! so each cwd gets its own `--workspace` bridge, multiplexing that cwd's
//! agents by agent id.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use parking_lot::RwLock;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::cursor::CursorConfig;
use crate::cursor::attribution::{
    attribution_config_path, ensure_attribution_patch, write_attribution_config,
};
use crate::cursor::bridge::{Bridge, BridgeConfig};
use crate::cursor::locate::{abs, clean, locate, owned_bridge_root};
use crate::cursor::runner::CursorRunner;

/// Bounds the lazy bridge start.
const BRIDGE_START_TIMEOUT: Duration = Duration::from_secs(90);

/// How many idle bridges stay warm. A new cwd evicts the least recently used
/// idle one; in-use bridges are kept even over the cap.
pub(crate) const MAX_CURSOR_BRIDGES: usize = 8;

pub(crate) struct Entry {
    pub(crate) bridge: Option<Arc<Bridge>>,
    pub(crate) runner: Option<Arc<CursorRunner>>,
    pub(crate) last_used: Instant,
    /// The config the bridge started on.
    pub(crate) cfg: Arc<CursorConfig>,
}

/// Whether a bridge started on `a` can serve turns on `b`. The key is checked
/// apart, and the attribution switches are re-read by every turn.
fn same_bridge(a: &CursorConfig, b: &CursorConfig) -> bool {
    a.install_dir == b.install_dir
        && a.bridge_path == b.bridge_path
        && a.logs_dir == b.logs_dir
        && a.home == b.home
        && a.env == b.env
        && a.env_scrub == b.env_scrub
        && a.strict_config == b.strict_config
        && a.disallowed_tools == b.disallowed_tools
}

impl Entry {
    fn busy(&self) -> bool {
        self.runner
            .as_ref()
            .is_some_and(|r| r.in_use.load(Ordering::SeqCst) > 0)
    }
}

#[derive(Default)]
pub(crate) struct PoolState {
    /// Keyed by cleaned absolute cwd.
    pub(crate) entries: HashMap<PathBuf, Entry>,
    /// Bridges replaced while a turn was running on them, closed once idle.
    pub(crate) retired: Vec<(PathBuf, Entry)>,
    /// One gate per cwd, held across that cwd's cold start so other cwds
    /// are not held up by it. Lock order: a gate first, then `Pool::state`;
    /// never wait for a gate while holding the state.
    gates: HashMap<PathBuf, Arc<Mutex<()>>>,
}

impl PoolState {
    /// The live runner for `dir` on `api_key` and `cfg`, marked used.
    fn live(&mut self, dir: &Path, api_key: &str, cfg: &CursorConfig) -> Option<Arc<CursorRunner>> {
        let e = self.entries.get_mut(dir)?;
        let r = e.runner.clone()?;
        if !e.bridge.as_ref().is_some_and(|b| b.alive())
            || r.api_key != api_key
            || !same_bridge(&e.cfg, cfg)
        {
            return None;
        }
        e.last_used = Instant::now();
        Some(r)
    }

    /// Forgets gates nobody holds. Gates are only cloned under the state
    /// lock, so a count of one means no start is using or awaiting it.
    fn prune_gates(&mut self) {
        self.gates.retain(|_, g| Arc::strong_count(g) > 1);
    }
}

pub(crate) struct Pool {
    pub(crate) state: Mutex<PoolState>,
    /// Serializes patching the shared install tree across cold starts.
    patching: Mutex<()>,
    cfg: RwLock<Arc<CursorConfig>>,
}

/// An error that keeps the turn from starting, with its user-facing wording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PoolError(pub String);

impl Pool {
    pub(crate) fn new(cfg: Arc<CursorConfig>) -> Self {
        Self {
            state: Mutex::new(PoolState::default()),
            patching: Mutex::new(()),
            cfg: RwLock::new(cfg),
        }
    }

    pub(crate) fn cfg(&self) -> Arc<CursorConfig> {
        self.cfg.read().clone()
    }

    /// Bridges `cfg` does not fit are replaced by the next turn in their cwd.
    pub(crate) fn set_cfg(&self, cfg: CursorConfig) {
        *self.cfg.write() = Arc::new(cfg);
    }

    /// A runner backed by a live bridge for `cwd`, starting or restarting
    /// that cwd's bridge when needed. The runner is reserved before the lock
    /// drops; dropping the reservation releases it. A cold start holds only
    /// its own cwd's gate, so turns in other cwds keep going.
    ///
    /// A bridge started on another key or config is replaced: both ride its
    /// environment and its agents. A turn still running on it finishes there.
    pub(crate) async fn ensure_runner(
        self: &Arc<Self>,
        cancel: &CancellationToken,
        cwd: &Path,
        api_key: &str,
    ) -> Result<Reservation, PoolError> {
        let cfg = self.cfg();
        if api_key.is_empty() {
            return Err(PoolError(NO_API_KEY.into()));
        }
        let dir = normalize_cursor_cwd(cwd)?;
        let bin = locate(&cfg.install_dir, &cfg.bridge_path).map_err(PoolError)?;

        let gate = {
            let mut p = self.state.lock().await;
            if let Some(r) = p.live(&dir, api_key, &cfg) {
                return Ok(Reservation::new(self.clone(), r));
            }
            p.gates.entry(dir.clone()).or_default().clone()
        };
        let _starting = gate.lock().await;
        {
            let mut p = self.state.lock().await;
            // Another turn may have started it while this one waited.
            if let Some(r) = p.live(&dir, api_key, &cfg) {
                return Ok(Reservation::new(self.clone(), r));
            }
            // Dead, missing or on an old key or config: free just that slot.
            retire_locked(&mut p, &dir).await;
            evict_locked(&mut p, MAX_CURSOR_BRIDGES.saturating_sub(1)).await;
        }

        // Cold start: patch the install_dir bridge (install patches too).
        // Overrides run as is. An unrecognized SDK cannot honor the
        // attribution and skills switches: fail closed.
        let attr_path = if let Some(root) = owned_bridge_root(&cfg.install_dir, &bin) {
            let path = attribution_config_path(&cfg.install_dir);
            let (to, cfg) = (path.clone(), cfg.clone());
            let _patching = self.patching.lock().await;
            tokio::task::spawn_blocking(move || {
                ensure_attribution_patch(&root).map_err(|e| {
                    PoolError(format!(
                        "cursor bridge patch failed; reinstall the bridge: {e}"
                    ))
                })?;
                let Some(to) = &to else {
                    return Ok(());
                };
                write_attribution_config(
                    to,
                    cfg.attribute_commits,
                    cfg.attribute_prs,
                    !cfg.disable_skills,
                )
                .map_err(|e| PoolError(format!("cursor attribution config: {e}")))
            })
            .await
            .map_err(|e| PoolError(format!("cursor bridge patch: {e}")))??;
            path
        } else {
            None
        };

        // Per-cwd log and pidfile so concurrent bridges do not clobber one
        // pidfile.
        let log_dir = if cfg.logs_dir.as_os_str().is_empty() {
            PathBuf::new()
        } else {
            match std::fs::create_dir_all(&cfg.logs_dir) {
                Ok(()) => cfg.logs_dir.join("cursor-bridges").join(cwd_log_key(&dir)),
                Err(_) => PathBuf::new(),
            }
        };
        let bcfg = BridgeConfig {
            bin,
            api_key: api_key.to_owned(),
            cwd: dir.clone(),
            log_dir,
            attribution_config_path: attr_path.unwrap_or_default(),
            home: cfg.home.clone(),
            env: cfg.env.clone(),
            env_scrub: cfg.env_scrub.clone(),
        };
        let start_tok = cancel.child_token();
        let started =
            tokio::time::timeout(BRIDGE_START_TIMEOUT, Bridge::start(bcfg, &start_tok)).await;
        let b = match started {
            Ok(Ok(b)) => b,
            Ok(Err(e)) => return Err(PoolError(format!("start cursor bridge: {e}"))),
            Err(_) => {
                start_tok.cancel();
                return Err(PoolError(
                    "start cursor bridge: context deadline exceeded".into(),
                ));
            }
        };

        // Fail fast and by name when the bridge is too old.
        let Some(cl) = b.connect_client() else {
            b.close().await;
            return Err(PoolError(
                "cursor bridge handshake: bridge not started".into(),
            ));
        };
        let v = match tokio::time::timeout(BRIDGE_START_TIMEOUT, cl.get_version(cancel)).await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                b.close().await;
                return Err(PoolError(format!("cursor bridge handshake: {e}")));
            }
            Err(_) => {
                b.close().await;
                return Err(PoolError(
                    "cursor bridge handshake: context deadline exceeded".into(),
                ));
            }
        };
        for want in ["agent.create", "agent.send"] {
            if !v.has(want) {
                b.close().await;
                return Err(PoolError(format!(
                    "cursor bridge {} lacks capability {want:?}: reinstall the bridge",
                    v.bridge_version
                )));
            }
        }

        let mut r = CursorRunner::new(b.clone(), api_key);
        r.strict_config = cfg.strict_config;
        r.disallowed_tools = cfg.disallowed_tools.clone();
        r.skip_observe = !v.has("run.observe");
        let r = Arc::new(r);
        let mut p = self.state.lock().await;
        p.entries.insert(
            dir,
            Entry {
                bridge: Some(b),
                runner: Some(r.clone()),
                last_used: Instant::now(),
                cfg,
            },
        );
        Ok(Reservation::new(self.clone(), r))
    }

    /// Drops the bridge for `cwd` (or the whole pool for an empty path) so
    /// the next turn starts fresh: used when the process is gone but not
    /// reaped yet, and before a directory is removed.
    pub(crate) async fn invalidate(&self, cwd: &Path) {
        if cwd.to_string_lossy().trim().is_empty() {
            return self.close().await;
        }
        // The path may already be gone: still drop the cleaned absolute key.
        let dir = normalize_cursor_cwd(cwd).unwrap_or_else(|_| {
            let c = clean(cwd);
            abs(&c).unwrap_or(c)
        });
        // Waits out a cold start in flight, then closes what it started.
        let gate = self.state.lock().await.gates.get(&dir).cloned();
        let starting = match gate {
            Some(g) => Some(g.lock_owned().await),
            None => None,
        };
        let mut p = self.state.lock().await;
        close_entry_locked(&mut p, &dir).await;
        for (_, e) in p.retired.extract_if(.., |(d, _)| *d == dir) {
            close(e).await;
        }
        drop(starting);
        p.prune_gates();
    }

    /// Stops every bridge, waiting out cold starts in flight.
    pub(crate) async fn close(&self) {
        let mut gates: Vec<_> = {
            let p = self.state.lock().await;
            p.gates
                .iter()
                .map(|(k, g)| (k.clone(), g.clone()))
                .collect()
        };
        // One order for every caller, so two closes cannot deadlock.
        gates.sort_by(|a, b| a.0.cmp(&b.0));
        let mut starting = Vec::with_capacity(gates.len());
        for (_, g) in gates {
            starting.push(g.lock_owned().await);
        }
        let mut p = self.state.lock().await;
        close_all_locked(&mut p).await;
        drop(starting);
        p.prune_gates();
    }

    /// Closes idle bridges now and busy ones when their turns end, so the
    /// next turn in every cwd starts a fresh one.
    pub(crate) async fn close_when_idle(&self) {
        let mut p = self.state.lock().await;
        let keys: Vec<PathBuf> = p.entries.keys().cloned().collect();
        for k in keys {
            retire_locked(&mut p, &k).await;
        }
    }

    /// Closes replaced bridges and idle overflow once a runner's last
    /// handout returns.
    async fn trim(&self) {
        let mut p = self.state.lock().await;
        for (_, e) in p.retired.extract_if(.., |(_, e)| !e.busy()) {
            close(e).await;
        }
        evict_locked(&mut p, MAX_CURSOR_BRIDGES).await;
    }
}

pub(crate) const NO_API_KEY: &str =
    "Cursor is not signed in: call CursorProvider::start_login or set CursorConfig::api_key";

/// One `ensure_runner` handout. Dropping it releases the runner; the last
/// release trims idle overflow above the cap.
pub(crate) struct Reservation {
    pool: Arc<Pool>,
    pub(crate) runner: Arc<CursorRunner>,
}

impl Reservation {
    fn new(pool: Arc<Pool>, runner: Arc<CursorRunner>) -> Self {
        runner.in_use.fetch_add(1, Ordering::SeqCst);
        Self { pool, runner }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if release(&self.runner)
            && let Ok(h) = tokio::runtime::Handle::try_current()
        {
            let pool = self.pool.clone();
            h.spawn(async move { pool.trim().await });
        }
    }
}

/// Drops one handout; true when it was the last.
pub(crate) fn release(r: &CursorRunner) -> bool {
    r.in_use
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
            (n > 0).then(|| n - 1)
        })
        .is_ok_and(|prev| prev == 1)
}

/// Requires an existing absolute directory: an empty path used to start a
/// bridge at "/".
pub(crate) fn normalize_cursor_cwd(cwd: &Path) -> Result<PathBuf, PoolError> {
    let s = cwd.to_string_lossy();
    let trimmed = s.trim();
    let required = || PoolError("cursor bridge: cwd is required (refusing to start at /)".into());
    if trimmed.is_empty() {
        return Err(required());
    }
    let a = abs(Path::new(trimmed))
        .map_err(|e| PoolError(format!("cursor bridge: cwd {trimmed:?}: {e}")))?;
    if a == Path::new("/") {
        return Err(required());
    }
    if !std::fs::metadata(&a).is_ok_and(|m| m.is_dir()) {
        return Err(PoolError(format!(
            "cursor bridge: cwd {:?} is unavailable",
            a.display().to_string()
        )));
    }
    Ok(a)
}

/// A short stable directory name for per-bridge logs and pidfiles.
pub(crate) fn cwd_log_key(cwd: &Path) -> String {
    let sum = Sha256::digest(cwd.to_string_lossy().as_bytes());
    sum[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// Closes least-recently-used idle entries until at most `max` remain. Busy
/// bridges are skipped so a long turn is never killed by another cwd's cold
/// start.
pub(crate) async fn evict_locked(p: &mut PoolState, max: usize) {
    while p.entries.len() > max {
        let Some(victim) = lru_idle(p) else {
            return;
        };
        close_entry_locked(p, &victim).await;
    }
}

fn lru_idle(p: &PoolState) -> Option<PathBuf> {
    p.entries
        .iter()
        .filter(|(_, e)| !e.busy())
        .min_by_key(|(_, e)| e.last_used)
        .map(|(k, _)| k.clone())
}

async fn close(e: Entry) {
    if let Some(b) = e.bridge {
        b.close().await;
    }
}

async fn close_entry_locked(p: &mut PoolState, cwd: &Path) {
    if let Some(e) = p.entries.remove(cwd) {
        close(e).await;
    }
}

/// Frees `cwd`'s slot: a bridge still running a turn finishes it first.
async fn retire_locked(p: &mut PoolState, cwd: &Path) {
    let Some(e) = p.entries.remove(cwd) else {
        return;
    };
    if e.busy() && e.bridge.as_ref().is_some_and(|b| b.alive()) {
        p.retired.push((cwd.to_owned(), e));
    } else {
        close(e).await;
    }
}

async fn close_all_locked(p: &mut PoolState) {
    let keys: Vec<PathBuf> = p.entries.keys().cloned().collect();
    for k in keys {
        close_entry_locked(p, &k).await;
    }
    for (_, e) in p.retired.drain(..) {
        close(e).await;
    }
}

#[cfg(test)]
mod tests;
