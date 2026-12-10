//! OpenAI Codex provider (`codex app-server` JSON-RPC over stdio).
//!
//! The host server's `mcp__<name>__<tool>` allowlist entries become its
//! `enabled_tools`, and an allowlist without Edit/Write/NotebookEdit runs in a
//! read-only sandbox. App-server is spawned per turn (the MCP URL is per
//! turn), so there is no warm pool; thread history persists in the
//! provider's `CODEX_HOME`.

mod client;
mod display;
mod locate;
mod login;
mod proc;
internal_mods!(
    approvals, catalog, items, mcp, rpc, runner, server, status, types
);

pub use login::CodexLogin;
pub use mcp::{NO_SKILLS, NO_SUBAGENTS};

use std::collections::BTreeMap;
use std::path::PathBuf;

use parking_lot::Mutex;
use saddler_core::catalog::PROVIDER_CODEX;
use saddler_core::{
    Availability, ErrorKind, Flags, HistoryMode, McpTransports, ModelChoice, PermissionRoute,
    Provider, ProviderCaps, ProviderError, ProviderStatus, SteerSupport, ToolDisplay,
    ToolTransport, TurnContext, TurnRequest, TurnResult,
};

/// The command that logs Codex in.
pub const LOGIN_HINT: &str = "codex login";

/// How the provider finds its binary, home and credentials.
#[derive(Debug, Clone, Default)]
pub struct CodexConfig {
    /// The native `codex` binary; empty = `codex` on `PATH`, the usual
    /// per-user dirs, then the Homebrew cask locations.
    pub bin: String,
    /// The `CODEX_HOME` this provider owns (auth, threads, project trust);
    /// empty = `<temp>/saddler-codex-home`. Use a durable dir so threads
    /// resume across restarts. Of `~/.codex`, only `auth.json` is touched
    /// (the `seed_auth_from` sync).
    pub home: PathBuf,
    /// `CODEX_API_KEY`; empty = the ChatGPT login, seeded from
    /// `seed_auth_from` or a browser sign-in ([`CodexProvider::start_login`]).
    pub api_key: String,
    /// The machine login kept in sync with `home`'s `auth.json`, newest
    /// wins: copied in before each app-server start, and a token Codex
    /// refreshed during the run written back after it exits (refresh tokens
    /// are single-use). `None` = `~/.codex/auth.json`. Two app-servers that
    /// both refresh during overlapping runs (or the `codex` CLI refreshing
    /// `~/.codex` mid-turn) still race: the later refresh fails for that
    /// run, and the next start picks up the winning copy.
    pub seed_auth_from: Option<PathBuf>,
    /// `sandbox_workspace_write.network_access` on writable turns.
    pub network_access: bool,
    /// Extra environment for every spawned app-server.
    pub env: BTreeMap<String, String>,
    /// Environment variables spawned app-servers must not inherit (secrets),
    /// for probes and turns; turns add [`TurnRequest::env_scrub`].
    pub env_scrub: Vec<String>,
    /// Extra `-c key=value` overrides for turns, e.g. [`NO_SKILLS`] and
    /// [`NO_SUBAGENTS`] when the app serves skills or delegation itself.
    pub config_overrides: Vec<String>,
    /// Turns run inside a sandbox of the app's, where Codex's own (bubblewrap
    /// on Linux) cannot start: every turn gets `danger-full-access`, and a
    /// read-only turn (read-only allowlist or `tools = Some("")`) approvals
    /// `untrusted` instead, so anything but a known-safe read goes to the
    /// human, or is declined when there is none. `false` = Codex's sandbox.
    pub external_sandbox: bool,
}

impl CodexConfig {
    fn home(&self) -> PathBuf {
        if self.home.as_os_str().is_empty() {
            std::env::temp_dir().join("saddler-codex-home")
        } else {
            self.home.clone()
        }
    }

    fn probe_env(&self) -> status::ProbeEnv {
        status::ProbeEnv {
            home: self.home(),
            cwd: std::env::temp_dir(),
            env: self.env.clone(),
            env_scrub: self.env_scrub.clone(),
            seed_auth_from: self
                .seed_auth_from
                .clone()
                .or_else(server::default_seed_auth_path),
        }
    }
}

/// The production Codex provider.
pub struct CodexProvider {
    cfg: CodexConfig,
    /// The last good `model/list` (offline fallback for slot remaps).
    last_models: Mutex<Option<Vec<types::Model>>>,
    logins: login::Logins,
    /// One login refresh at a time: refresh tokens are single-use.
    refreshing: tokio::sync::Mutex<()>,
}

const CAPS: ProviderCaps = ProviderCaps {
    permission: PermissionRoute::Callback,
    steer: SteerSupport::Live,
    history: HistoryMode::Native,
    tool_transport: ToolTransport::Mcp,
    native_fork: false,
    images: true,
    // The shell stays on; `tools = Some("")` only makes the sandbox read-only.
    can_disable_tools: false,
    max_turns: false,
    partials: true,
    user_mcp: McpTransports {
        http: true,
        stdio: true,
    },
    structured_output: true,
    mcp_call_hold: None,
};

impl CodexProvider {
    /// A provider for `cfg`. Spawns nothing until a turn, probe or sign-in
    /// runs.
    pub fn new(cfg: CodexConfig) -> Self {
        Self {
            cfg,
            last_models: Mutex::default(),
            logins: login::Logins::default(),
            refreshing: tokio::sync::Mutex::default(),
        }
    }

    /// The ChatGPT login in the provider's `CODEX_HOME` (`auth.json`), after
    /// the same newest-wins sync with `seed_auth_from` a turn starts with.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Auth`] when there is no login to read.
    pub async fn auth_json(&self) -> Result<Vec<u8>, ProviderError> {
        let env = self.cfg.probe_env();
        let to = env.home.join("auth.json");
        let read = move || {
            let synced = match &env.seed_auth_from {
                Some(from) => server::seed_auth(from, &to)?,
                None => None,
            };
            synced.map_or_else(
                || std::fs::read(&to).map_err(|e| format!("{}: {e}", to.display())),
                Ok,
            )
        };
        tokio::task::spawn_blocking(read)
            .await
            .map_err(|e| e.to_string())
            .flatten()
            .map_err(|e| ProviderError::new(ErrorKind::Auth, e))
    }

    /// Has a throwaway app-server refresh the ChatGPT login in the
    /// provider's `CODEX_HOME` (`account/read` with `refreshToken`), then
    /// syncs it back to `seed_auth_from` like a turn does. Refreshes run one
    /// at a time; read the result with [`CodexProvider::auth_json`].
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Unavailable`] when the Codex binary is not found,
    /// [`ErrorKind::Auth`] when the refresh fails.
    pub async fn refresh_login(&self) -> Result<(), ProviderError> {
        let bin = locate::locate(&self.cfg.bin)
            .map_err(|e| ProviderError::new(ErrorKind::Unavailable, e))?;
        let _one = self.refreshing.lock().await;
        status::refresh(&self.cfg.probe_env(), &bin)
            .await
            .map_err(|e| ProviderError::new(ErrorKind::Auth, e))
    }

    /// Starts a ChatGPT browser sign-in. Credentials land in the provider's
    /// `CODEX_HOME`, never `~/.codex`.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Unavailable`] when the Codex binary is not found,
    /// [`ErrorKind::Auth`] when the sign-in cannot start.
    pub async fn start_login(&self) -> Result<CodexLogin, ProviderError> {
        let bin = locate::locate(&self.cfg.bin)
            .map_err(|e| ProviderError::new(ErrorKind::Unavailable, e))?;
        let env = self.cfg.probe_env();
        self.logins
            .start(server::ServerConfig {
                bin,
                home: env.home,
                cwd: env.cwd,
                env: env.env,
                // Persist in this CODEX_HOME, independent of any global keyring config.
                config_overrides: vec![r#"cli_auth_credentials_store="file""#.into()],
                env_scrub: env.env_scrub,
                // Without a machine login the sign-in starts from nothing
                // instead of failing the seed.
                seed_auth_from: env
                    .seed_auth_from
                    .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.len() > 0)),
                ..Default::default()
            })
            .await
            .map_err(|e| ProviderError::new(ErrorKind::Auth, e))
    }

    /// Waits for the sign-in and remembers the models it listed.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Auth`] when the sign-in fails, expires, is cancelled or
    /// `login_id` is unknown.
    pub async fn wait_login(&self, login_id: &str) -> Result<ProviderStatus, ProviderError> {
        let out = self
            .logins
            .wait(login_id)
            .await
            .map_err(|e| ProviderError::new(ErrorKind::Auth, e))?;
        self.remember(out.models);
        Ok(out.status)
    }

    /// Stops a pending sign-in started by [`CodexProvider::start_login`].
    pub async fn cancel_login(&self, login_id: &str) {
        self.logins.cancel(login_id).await;
    }

    fn remember(&self, models: Option<Vec<types::Model>>) {
        if models.is_some() {
            *self.last_models.lock() = models;
        }
    }
}

#[async_trait::async_trait]
impl Provider for CodexProvider {
    fn id(&self) -> &str {
        PROVIDER_CODEX
    }

    fn label(&self) -> &str {
        "Codex"
    }

    fn caps(&self) -> &ProviderCaps {
        &CAPS
    }

    fn availability(&self) -> Availability {
        match locate::locate(&self.cfg.bin) {
            Ok(_) => Availability::Ready,
            Err(e) => Availability::Unavailable(e),
        }
    }

    async fn status(&self) -> ProviderStatus {
        let bin = locate::locate(&self.cfg.bin);
        let (st, models) = status::status(bin, &self.cfg.api_key, &self.cfg.probe_env()).await;
        self.remember(models);
        st
    }

    /// The live list; a failed probe is an error (keep the cache).
    async fn models(&self) -> Result<Vec<ModelChoice>, ProviderError> {
        let listed = match locate::locate(&self.cfg.bin) {
            Ok(bin) => status::list_models(&bin, &self.cfg.api_key, &self.cfg.probe_env()).await,
            Err(e) => Err(e),
        };
        match listed {
            Ok(models) => {
                let rows = catalog::catalog_models(&models);
                self.remember(Some(models));
                Ok(rows)
            }
            Err(e) => Err(ProviderError::new(ErrorKind::Unavailable, e)),
        }
    }

    fn cached_models(&self) -> Vec<ModelChoice> {
        self.last_models
            .lock()
            .as_deref()
            .map(catalog::catalog_models)
            .unwrap_or_default()
    }

    fn resolve_model(&self, model: &str, _flags: &Flags) -> String {
        model.to_owned()
    }

    /// Codex reports its window on every usage frame
    /// (`modelContextWindow`); nothing is known up front.
    fn context_window(&self, _model: &str, _flags: &Flags) -> i64 {
        0
    }

    fn model_label(&self, model: &str) -> String {
        catalog::friendly_model_label("", model)
    }

    fn oneshot_flags(&self, _model: &str) -> Flags {
        Flags::from([("effort".to_owned(), "low".to_owned())])
    }

    async fn run_turn(
        &self,
        req: TurnRequest,
        cx: TurnContext,
    ) -> Result<TurnResult, ProviderError> {
        CAPS.check(&req, self.label())?;
        let bin = locate::locate(&self.cfg.bin)
            .map_err(|e| ProviderError::new(ErrorKind::Unavailable, e))?;
        let env = self.cfg.probe_env();
        let rc = runner::RunConfig {
            bin,
            api_key: self.cfg.api_key.trim().to_owned(),
            home: env.home,
            network_access: self.cfg.network_access,
            env: env.env,
            env_scrub: env.env_scrub,
            seed_auth_from: env.seed_auth_from,
            config_overrides: self.cfg.config_overrides.clone(),
            external_sandbox: self.cfg.external_sandbox,
        };
        runner::run(rc, req, cx).await
    }

    /// Codex persists UUIDs; `agent-` ids belong to another harness. A
    /// thread whose rollout is gone from `home` no longer fits either.
    fn resume_handle_fits(&self, handle: &str) -> bool {
        let h = handle.trim();
        h.is_empty() || (!h.starts_with("agent-") && rollout_kept(&self.cfg.home(), h))
    }

    fn display_tool(&self, name: &str, input: &str) -> ToolDisplay {
        ToolDisplay {
            name: display::canonical_tool(name).to_owned(),
            input: display::tool_input(name, input),
        }
    }

    /// Joins any sign-in so its callback listener cannot outlive the app.
    async fn shutdown(&self) {
        self.logins.shutdown().await;
    }
}

/// Whether `home/sessions/<yyyy>/<mm>/<dd>/` holds `rollout-…-<id>.jsonl`
/// (the Codex 0.170 layout). True when `sessions` is unreadable: only a
/// confirmed miss drops a handle.
fn rollout_kept(home: &std::path::Path, id: &str) -> bool {
    fn find(dir: &std::path::Path, depth: u8, suffix: &str) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        entries.flatten().any(|e| match depth {
            0 => e.file_name().to_string_lossy().ends_with(suffix),
            _ => find(&e.path(), depth - 1, suffix),
        })
    }
    let sessions = home.join("sessions");
    if id.contains(['/', '\\']) || std::fs::read_dir(&sessions).is_err() {
        return true;
    }
    find(&sessions, 3, &format!("-{id}.jsonl"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_and_availability() {
        let p = CodexProvider::new(CodexConfig::default());
        assert_eq!((p.id(), p.label()), ("codex", "Codex"));
        assert_eq!(p.caps().permission, PermissionRoute::Callback);
        assert_eq!(
            p.availability() == Availability::Ready,
            locate::locate("").is_ok()
        );
    }

    #[test]
    fn display_and_handles() {
        let p = CodexProvider::new(CodexConfig::default());
        let d = p.display_tool("shell", r#"{"command":"ls"}"#);
        assert_eq!(
            (d.name.as_str(), d.input.as_str()),
            ("Bash", r#"{"command":"ls"}"#)
        );
        assert_eq!(p.model_label("gpt-5.6-sol"), "GPT-5.6 Sol");
        assert_eq!(p.context_window("gpt-5.6-sol", &Flags::new()), 0);
        assert!(p.cached_models().is_empty());
    }

    #[tokio::test]
    async fn auth_json_reads_the_synced_login() {
        let tmp = tempfile::tempdir().unwrap();
        let machine = tmp.path().join("machine.json");
        let p = CodexProvider::new(CodexConfig {
            home: tmp.path().join("home"),
            seed_auth_from: Some(machine.clone()),
            ..Default::default()
        });
        assert_eq!(p.auth_json().await.unwrap_err().kind, ErrorKind::Auth);
        std::fs::write(&machine, br#"{"tokens":{}}"#).unwrap();
        assert_eq!(p.auth_json().await.unwrap(), br#"{"tokens":{}}"#);
        assert!(tmp.path().join("home/auth.json").exists());
    }

    #[test]
    fn a_thread_without_a_rollout_does_not_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let p = CodexProvider::new(CodexConfig {
            home: tmp.path().into(),
            ..Default::default()
        });
        assert!(
            p.resume_handle_fits("019a-uuid"),
            "no sessions dir: unchecked"
        );
        assert!(!p.resume_handle_fits("agent-x"));
        let day = tmp.path().join("sessions/2026/12/09");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("rollout-2026-12-09T10-00-00-019a-kept.jsonl"), "").unwrap();
        assert!(p.resume_handle_fits("019a-kept") && p.resume_handle_fits(""));
        assert!(!p.resume_handle_fits("019a-gone"));
    }
}
