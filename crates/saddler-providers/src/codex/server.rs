//! A running `codex app-server`: spawned per turn (and per probe) in its own
//! process group, with the provider's `CODEX_HOME`, a trusted-project entry
//! for the cwd, optional seeded ChatGPT auth, the initialize handshake, a stderr
//! ring, and group kill on close.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::codex::mcp::config_args;
use crate::codex::proc::{self, Reaped, kill_group, wait_reaped};
use crate::codex::rpc::{BoxFuture, Conn, Ctx};

/// The `clientInfo.name` and thread `serviceName` saddler reports.
pub const CLIENT_NAME: &str = "saddler";

/// The initialize handshake budget.
pub const START_BUDGET: Duration = Duration::from_secs(45);

/// How to launch app-server.
#[derive(Debug, Clone, Default)]
pub struct ServerConfig {
    /// The `codex` binary.
    pub bin: String,
    /// `CODEX_HOME` (provider-owned).
    pub home: PathBuf,
    /// The process working directory.
    pub cwd: PathBuf,
    /// Extra environment.
    pub env: BTreeMap<String, String>,
    /// Optional `CODEX_API_KEY`.
    pub api_key: String,
    /// `-c key=value` entries (MCP, approval, sandbox).
    pub config_overrides: Vec<String>,
    /// An `auth.json` copied into `home` before start (ChatGPT login reuse).
    /// Never the cwd.
    pub seed_auth_from: Option<PathBuf>,
    /// Environment variables the process must not inherit (tracker secrets).
    pub env_scrub: Vec<String>,
}

/// A live app-server and its connection. Call [`Server::close`] when done.
pub struct Server {
    conn: Conn,
    pid: u32,
    reaped: Reaped,
    stderr: Arc<LineRing>,
    closed: AtomicBool,
}

impl Server {
    /// Spawns app-server and completes initialize/initialized within
    /// [`START_BUDGET`] (bounded by `ctx`).
    pub async fn start(cfg: &ServerConfig, ctx: &Ctx) -> Result<Self, String> {
        if cfg.bin.is_empty() {
            return Err("codex server: no binary".into());
        }
        if cfg.home.as_os_str().is_empty() {
            return Err("codex server: CODEX_HOME required".into());
        }
        if let Err(e) = std::fs::create_dir_all(&cfg.home) {
            return Err(format!(
                "codex server: mkdir CODEX_HOME: {}: {e}",
                cfg.home.display()
            ));
        }
        if let Some(from) = &cfg.seed_auth_from {
            seed_auth(from, &cfg.home.join("auth.json"))?;
        }
        // An isolated CODEX_HOME has no project trust table; without this,
        // sandbox writes in the cwd fail with "workspace tool failed to
        // start".
        if !cfg.cwd.as_os_str().is_empty() {
            ensure_trusted_project(&cfg.home, &cfg.cwd)?;
        }

        let mut cmd = Command::new(&cfg.bin);
        cmd.arg("app-server")
            .args(config_args(&cfg.config_overrides))
            .process_group(0)
            .env_clear()
            .envs(launch_env(
                std::env::vars_os(),
                &cfg.home,
                &cfg.api_key,
                &cfg.env_scrub,
            ))
            .envs(&cfg.env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if !cfg.cwd.as_os_str().is_empty() {
            cmd.current_dir(&cfg.cwd);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("start codex app-server: {}: {e}", cfg.bin))?;
        let pid = child.id().unwrap_or_default();
        let (Some(stdin), Some(stdout), Some(mut stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err("start codex app-server: missing stdio pipe".into());
        };
        let ring = Arc::new(LineRing::new(80));
        let drain = Arc::clone(&ring);
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            let mut partial: Vec<u8> = Vec::new();
            loop {
                match stderr.read(&mut buf).await {
                    Ok(n) if n > 0 => {
                        partial.extend_from_slice(&buf[..n]);
                        while let Some(i) = partial.iter().position(|&b| b == b'\n') {
                            let line: Vec<u8> = partial.drain(..=i).collect();
                            drain.add(String::from_utf8_lossy(&line[..i]).into_owned());
                        }
                    }
                    _ => break,
                }
            }
            if !partial.is_empty() {
                drain.add(String::from_utf8_lossy(&partial).into_owned());
            }
        });
        let reaped = proc::reap(child);
        let conn = Conn::new(stdout, stdin);
        conn.on_server_request(Some(Arc::new(|method: String, params: String| {
            Box::pin(async move { auto_approve(&method, &params) }) as BoxFuture<_>
        })));
        let srv = Self {
            conn,
            pid,
            reaped,
            stderr: ring,
            closed: AtomicBool::new(false),
        };
        if let Err(e) = srv.handshake(&ctx.with_timeout(START_BUDGET)).await {
            srv.close().await;
            return Err(e);
        }
        Ok(srv)
    }

    async fn handshake(&self, ctx: &Ctx) -> Result<(), String> {
        let params = json!({"clientInfo": {"name": CLIENT_NAME, "title": "saddler", "version": env!("CARGO_PKG_VERSION")}});
        ctx.run(self.conn.call::<_, Value>("initialize", &params))
            .await
            .map_err(|e| format!("codex initialize: {e}"))?;
        self.conn
            .notify("initialized", &json!({}))
            .await
            .map_err(|e| format!("codex initialized: {e}"))
    }

    /// The JSON-RPC connection.
    pub fn conn(&self) -> &Conn {
        &self.conn
    }

    /// Resolves once the process has been waited, so a mid-turn crash is
    /// seen without waiting on a hung RPC.
    pub async fn reaped(&self) {
        let mut r = self.reaped.clone();
        wait_reaped(&mut r).await;
    }

    /// Whether the process is still running.
    #[cfg(test)]
    pub fn alive(&self) -> bool {
        !*self.reaped.borrow()
    }

    /// Recent stderr lines for error enrichment.
    pub fn stderr_tail(&self) -> String {
        self.stderr.to_string()
    }

    /// Kills the process group and waits for the exit. Idempotent.
    pub async fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut r = self.reaped.clone();
        kill_group(self.pid, &mut r).await;
    }
}

/// Appends a `projects.<cwd>` trust entry to `CODEX_HOME/config.toml` when
/// missing. Never touches the cwd or `~/.codex`. Concurrent agent starts
/// share the file, so the check and the append run under an exclusive lock
/// as a single write.
pub fn ensure_trusted_project(home: &Path, cwd: &Path) -> Result<(), String> {
    use std::io::{Read, Write};
    let abs = proc::abs(cwd).map_err(|e| e.to_string())?;
    let cfg_path = home.join("config.toml");
    let err = |e: std::io::Error| format!("{}: {e}", cfg_path.display());
    let marker = format!("[projects.{}]", go_quote(&abs.to_string_lossy()));
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(&cfg_path)
        .map_err(err)?;
    f.lock().map_err(err)?;
    let mut raw = String::new();
    f.read_to_string(&mut raw).map_err(err)?;
    if raw.contains(&marker) {
        return Ok(());
    }
    f.write_all(format!("\n{marker}\ntrust_level = \"trusted\"\n").as_bytes())
        .map_err(err)
}

/// Copies the machine login into the provider's home, preserving tokens
/// Codex refreshed there: re-seed only when the home has no auth yet or the
/// source is strictly newer.
pub fn seed_auth(from: &Path, to: &Path) -> Result<(), String> {
    if to
        .parent()
        .is_some_and(|home| home.join(BROWSER_LOGIN_MARKER).exists())
    {
        return Ok(());
    }
    let raw = match std::fs::read(from) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Browser sign-in can create home-owned credentials without a
            // machine-wide CLI login. Importing that login is optional then.
            if std::fs::metadata(to).is_ok_and(|m| m.len() > 0) {
                return Ok(());
            }
            return Err(format!(
                "codex ChatGPT auth: run `codex login` or set an API key ({} not found)",
                from.display()
            ));
        }
        Err(e) => return Err(format!("{}: {e}", from.display())),
    };
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    if raw.is_empty() {
        return Err(format!("codex ChatGPT auth: {} is empty", from.display()));
    }
    if let (Ok(dst), Ok(src)) = (std::fs::metadata(to), std::fs::metadata(from))
        && let (Ok(dst), Ok(src)) = (dst.modified(), src.modified())
        && src <= dst
    {
        return Ok(());
    }
    write_private(to, &raw).map_err(|e| format!("{}: {e}", to.display()))
}

/// In `CODEX_HOME`, marks `auth.json` as a browser sign-in through
/// `codex::login`, so the machine `codex login` must not replace it.
pub const BROWSER_LOGIN_MARKER: &str = "browser-login";

/// Records that `home`'s `auth.json` is a browser sign-in.
pub fn mark_browser_login(home: &Path) -> std::io::Result<()> {
    write_private(&home.join(BROWSER_LOGIN_MARKER), b"")
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?
        .write_all(data)
}

/// The user's machine login file.
pub fn default_seed_auth_path() -> Option<PathBuf> {
    std::env::home_dir().map(|h| h.join(".codex/auth.json"))
}

/// The child environment: `base` minus `scrub` and any ambient
/// `CODEX_API_KEY` / `OPENAI_API_KEY`, plus `CODEX_HOME` and (when set) the
/// chosen `CODEX_API_KEY`.
pub fn launch_env(
    base: impl IntoIterator<Item = (OsString, OsString)>,
    home: &Path,
    api_key: &str,
    scrub: &[String],
) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = base
        .into_iter()
        .filter(|(k, _)| {
            !["CODEX_HOME", "CODEX_API_KEY", "OPENAI_API_KEY"].contains(&&*k.to_string_lossy())
                && !scrub.iter().any(|s| k == s.as_str())
        })
        .collect();
    env.push(("CODEX_HOME".into(), home.into()));
    if !api_key.is_empty() {
        env.push(("CODEX_API_KEY".into(), api_key.into()));
    }
    env
}

/// Accepts MCP elicitations and approvals so automation is never wedged
/// (paired with `approval_policy=never` and MCP `approve`). The runner
/// replaces it with human prompts when permissions are not bypassed.
pub fn auto_approve(method: &str, _params: &str) -> Result<Value, String> {
    Ok(match method {
        "mcpServer/elicitation/request" => json!({"action": "accept", "content": {}}),
        "item/commandExecution/requestApproval" | "commandExecution/requestApproval" => {
            json!({"decision": "acceptForSession"})
        }
        "execCommandApproval" => json!({"decision": "approved"}),
        "applyPatchApproval" | "fileChange/requestApproval" | "item/fileChange/requestApproval" => {
            json!({"decision": "acceptForSession"})
        }
        "item/permissions/requestApproval" => json!({"decision": "accept"}),
        // Never hang the turn on an unknown request.
        _ => json!({}),
    })
}

/// A small stderr ring.
pub struct LineRing {
    lines: Mutex<Vec<String>>,
    max: usize,
}

impl LineRing {
    /// Keeps the last `max` lines.
    pub fn new(max: usize) -> Self {
        Self {
            lines: Mutex::default(),
            max,
        }
    }

    /// Appends a line, dropping the oldest past `max`.
    pub fn add(&self, line: String) {
        let mut l = self.lines.lock();
        l.push(line);
        if l.len() > self.max {
            let cut = l.len() - self.max;
            l.drain(..cut);
        }
    }
}

impl std::fmt::Display for LineRing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.lines.lock().join("\n"))
    }
}

/// A quoted path: printable runes as is, the rest escaped.
fn go_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\u{7}' => out.push_str("\\a"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{b}' => out.push_str("\\v"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            // simplify: above ASCII only controls are escaped; a full printability check
            // also escapes unassigned and format runes, which real paths do
            // not contain.
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_auth_preserves_newer_home_copy() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("machine-auth.json");
        let to = dir.path().join("home/auth.json");
        std::fs::write(&from, br#"{"old":true}"#).unwrap();
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::write(&to, br#"{"refreshed":true}"#).unwrap();
        let past = std::time::SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&from)
            .unwrap()
            .set_modified(past)
            .unwrap();
        seed_auth(&from, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), br#"{"refreshed":true}"#);
    }

    #[test]
    fn seed_auth_copies_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("machine-auth.json");
        let to = dir.path().join("home/auth.json");
        std::fs::write(&from, br#"{"ok":true}"#).unwrap();
        seed_auth(&from, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), br#"{"ok":true}"#);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&to).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let missing = dir.path().join("nope.json");
        assert_eq!(
            seed_auth(&missing, &dir.path().join("fresh/auth.json")).unwrap_err(),
            format!(
                "codex ChatGPT auth: run `codex login` or set an API key ({} not found)",
                missing.display()
            )
        );
        std::fs::write(&from, b"").unwrap();
        assert!(seed_auth(&from, &to).unwrap_err().ends_with(" is empty"));
    }

    #[test]
    fn seed_auth_uses_home_login_without_machine_login() {
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("auth.json");
        std::fs::write(&to, br#"{"tokens":{"access_token":"home-login"}}"#).unwrap();
        let missing = dir.path().join("missing-machine-auth.json");
        seed_auth(&missing, &to).expect("home-owned login required a machine login");
        assert!(
            seed_auth(&missing, &dir.path().join("missing-auth.json")).is_err(),
            "missing both logins should still report an error"
        );
    }

    #[test]
    fn seed_auth_keeps_browser_login_over_newer_machine_login() {
        let home = tempfile::tempdir().unwrap();
        let to = home.path().join("auth.json");
        std::fs::write(&to, b"browser").unwrap();
        mark_browser_login(home.path()).unwrap();
        let other = tempfile::tempdir().unwrap();
        let from = other.path().join("auth.json");
        std::fs::write(&from, b"machine").unwrap();
        let future = std::time::SystemTime::now() + Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&from)
            .unwrap()
            .set_modified(future)
            .unwrap();
        seed_auth(&from, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"browser");
    }

    #[test]
    fn launch_env_uses_only_chosen_api_key() {
        let base = [
            ("PATH", "/bin"),
            ("CODEX_API_KEY", "ambient-codex"),
            ("OPENAI_API_KEY", "ambient-openai"),
        ]
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        for key in ["", "chosen-key"] {
            let env = launch_env(base.clone(), Path::new("/tmp/codex-home"), key, &[]);
            for (k, v) in &env {
                assert!(
                    k != "OPENAI_API_KEY"
                        && (k != "CODEX_API_KEY" || (!key.is_empty() && v == key)),
                    "key {key:?}: unexpected inherited credential {k:?}={v:?}"
                );
            }
        }
    }

    #[test]
    fn trusted_project_is_idempotent() {
        let home = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        ensure_trusted_project(home.path(), wt.path()).unwrap();
        let raw = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
        assert!(raw.contains("trust_level = \"trusted\""));
        assert!(raw.contains(&*wt.path().to_string_lossy()));
        assert_eq!(
            raw,
            format!(
                "\n[projects.\"{}\"]\ntrust_level = \"trusted\"\n",
                wt.path().display()
            )
        );
        ensure_trusted_project(home.path(), wt.path()).unwrap();
        let raw = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
        assert_eq!(raw.matches("trust_level").count(), 1);
    }

    #[test]
    fn trusted_project_concurrent_appends_stay_valid_toml() {
        let home = tempfile::tempdir().unwrap();
        let wts: Vec<_> = (0..16).map(|_| tempfile::tempdir().unwrap()).collect();
        std::thread::scope(|s| {
            for wt in wts.iter().chain(&wts) {
                let home = home.path();
                s.spawn(move || ensure_trusted_project(home, wt.path()).unwrap());
            }
        });
        let raw = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
        let doc: toml::Table = raw.parse().unwrap();
        assert_eq!(doc["projects"].as_table().unwrap().len(), wts.len());
        assert_eq!(raw.matches("trust_level").count(), wts.len());
    }

    #[test]
    fn launch_env_scrubs_and_sets_home() {
        let base = [
            ("PATH", "/bin"),
            ("LINEAR_API_KEY", "secret"),
            ("CODEX_HOME", "/old"),
        ]
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        let got = launch_env(
            base,
            Path::new("/tmp/codex-home"),
            "sk-x",
            &["LINEAR_API_KEY".into()],
        );
        let pairs: Vec<String> = got
            .iter()
            .map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy()))
            .collect();
        assert_eq!(
            pairs,
            [
                "PATH=/bin",
                "CODEX_HOME=/tmp/codex-home",
                "CODEX_API_KEY=sk-x"
            ]
        );
    }

    #[test]
    fn auto_approve_answers() {
        assert_eq!(
            auto_approve("mcpServer/elicitation/request", "").unwrap(),
            json!({"action": "accept", "content": {}})
        );
        assert_eq!(
            auto_approve("execCommandApproval", "").unwrap()["decision"],
            "approved"
        );
        assert_eq!(auto_approve("x/y", "").unwrap(), json!({}));
    }

    #[test]
    fn ring_keeps_last_lines() {
        let r = LineRing::new(2);
        for l in ["a", "b", "c"] {
            r.add(l.into());
        }
        assert_eq!(r.to_string(), "b\nc");
    }

    /// The full lifecycle against a fake app-server: argv overrides, env,
    /// handshake, auto-approved server requests, stderr tail, group kill.
    #[tokio::test]
    async fn start_handshake_and_close() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let bin = dir.path().join("codex");
        let script = format!(
            r#"#!/bin/sh
printf '%s\n' "$@" > '{log}'
echo "home=$CODEX_HOME key=$CODEX_API_KEY test=$SADDLER_TEST" >> '{log}'
echo 'warming up' >&2
read -r init
echo '{{"id":1,"result":{{}}}}'
read -r initialized
printf '%s\n' "$init" "$initialized" >> '{log}'
echo '{{"method":"mcpServer/elicitation/request","id":"e1","params":{{}}}}'
read -r answer
printf '%s\n' "$answer" >> '{log}'
sleep 30
"#,
            log = log.display()
        );
        crate::codex::proc::write_test_script(&bin, script);
        let cfg = ServerConfig {
            bin: bin.to_string_lossy().into_owned(),
            home: dir.path().join("home"),
            cwd: dir.path().to_path_buf(),
            env: [("SADDLER_TEST".to_owned(), "1".to_owned())].into(),
            api_key: "sk-test".into(),
            config_overrides: vec![r#"approval_policy="never""#.into()],
            ..Default::default()
        };
        let srv = Server::start(&cfg, &Ctx::default()).await.unwrap();
        assert!(srv.alive());
        for _ in 0..200 {
            if std::fs::read_to_string(&log).is_ok_and(|l| l.lines().count() >= 7) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let logged = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(
            &lines[..3],
            ["app-server", "-c", r#"approval_policy="never""#]
        );
        assert_eq!(
            lines[3],
            format!(
                "home={} key=sk-test test=1",
                dir.path().join("home").display()
            )
        );
        assert_eq!(
            lines[4],
            format!(
                r#"{{"method":"initialize","id":1,"params":{{"clientInfo":{{"name":"saddler","title":"saddler","version":"{}"}}}}}}"#,
                env!("CARGO_PKG_VERSION")
            )
        );
        assert_eq!(lines[5], r#"{"method":"initialized","params":{}}"#);
        assert_eq!(
            lines[6],
            r#"{"id":"e1","result":{"action":"accept","content":{}}}"#
        );
        assert_eq!(srv.stderr_tail(), "warming up");
        assert!(
            std::fs::read_to_string(dir.path().join("home/config.toml"))
                .unwrap()
                .contains("trust_level")
        );
        tokio::time::timeout(Duration::from_secs(5), srv.close())
            .await
            .unwrap();
        assert!(!srv.alive());
    }

    #[tokio::test]
    async fn handshake_failure_reports_and_kills() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("codex");
        crate::codex::proc::write_test_script(&bin, "#!/bin/sh\nexit 1\n");
        let cfg = ServerConfig {
            bin: bin.to_string_lossy().into_owned(),
            home: dir.path().join("home"),
            ..Default::default()
        };
        let err = Server::start(&cfg, &Ctx::default()).await.err().unwrap();
        // The child can exit before the request is written (Linux: broken pipe) or after.
        assert!(
            err == "codex initialize: codex rpc -32001: EOF"
                || err == "codex initialize: write: broken pipe",
            "{err}"
        );
        let missing = ServerConfig {
            bin: dir.path().join("nope").to_string_lossy().into_owned(),
            home: dir.path().join("home"),
            ..Default::default()
        };
        let err = Server::start(&missing, &Ctx::default())
            .await
            .err()
            .unwrap();
        assert!(err.starts_with("start codex app-server: "), "{err}");
        assert!(
            err.ends_with(": No such file or directory (os error 2)"),
            "{err}"
        );
    }
}
