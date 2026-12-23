//! Claude Code provider (headless `claude -p` stream-json).
//!
//! `TurnRequest::allowed_tools` becomes `--allowedTools`; the edit builtins
//! are denied when the list omits them, plus [`ALWAYS_DENIED`] and
//! [`ClaudeConfig::deny_builtins`].

mod flags;
#[cfg(test)]
mod golden;
mod proc;
#[cfg(feature = "remote-auth")]
mod remote_auth;
mod runner;
mod status;
#[cfg(feature = "testing")]
pub mod testing;
#[cfg(feature = "usage")]
mod usage;
internal_mods!(args, input, stream);

pub use args::{
    ALWAYS_DENIED, ASK_USER_BUILTIN, BACKGROUND_BUILTINS, CLOUD_BUILTINS, EDIT_BUILTINS,
    REPORT_FINDINGS_BUILTIN, SKILL_BUILTIN, SUBAGENT_BUILTINS, TODO_BUILTINS,
};
pub use stream::{ParseError, parse_line};

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use saddler_core::catalog::PROVIDER_CLAUDE_CODE;
use saddler_core::{
    Availability, ErrorKind, Flags, HistoryMode, McpTransports, ModelChoice, PermissionMode,
    PermissionRoute, Provider, ProviderCaps, ProviderError, ProviderStatus, ReadOnlySupport,
    SteerSupport, ToolDisplay, ToolTransport, TurnContext, TurnRequest, TurnResult,
};

use crate::ClientInfo;
use crate::discover::find_binary;
use crate::display::canonical_claude_tool;
use crate::session_files::{files_below, plain_id};

/// The command that logs Claude Code in.
pub const LOGIN_HINT: &str = "claude auth login";

/// The login with the later expiry (0 when unknown), so a leftover copy cannot
/// shadow the live one; the Keychain's when neither says.
#[cfg(any(feature = "remote-auth", feature = "usage"))]
fn newer_login<T>(
    keychain: Option<T>,
    file: Option<T>,
    expires_at: impl Fn(&T) -> i64,
) -> Option<T> {
    // The last of equals wins.
    [file, keychain]
        .into_iter()
        .flatten()
        .max_by_key(expires_at)
}

/// How the provider launches `claude`.
#[derive(Debug, Clone, Default)]
pub struct ClaudeConfig {
    /// The executable; empty = `claude` found by [`find_binary`].
    pub bin: String,
    /// Extra environment for every spawned `claude`.
    pub env: BTreeMap<String, String>,
    /// Environment variables spawned CLIs must not inherit (secrets), for
    /// probes and turns; turns add [`TurnRequest::env_scrub`].
    pub env_scrub: Vec<String>,
    /// Builtins denied on top of [`ALWAYS_DENIED`] whenever builtins are
    /// visible, e.g. [`SKILL_BUILTIN`], [`SUBAGENT_BUILTINS`] or
    /// [`TODO_BUILTINS`] when the app serves those itself.
    pub deny_builtins: Vec<String>,
    /// Where each running turn records its pid, so the next launch can kill
    /// what a crashed host app left running; empty = untracked.
    pub turn_pid_dir: PathBuf,
    /// Claude Code's `projects` dir, holding each session's `<id>.jsonl`;
    /// empty = `$CLAUDE_CONFIG_DIR/projects`, else `~/.claude/projects`.
    /// Claude prunes old transcripts (`cleanupPeriodDays`), so a handle
    /// whose file is gone cannot `--resume`: such a turn starts fresh with
    /// [`TurnRequest::resume_fallback_prompt`]. `--resume` only looks in the
    /// project of the turn's `cwd`, so a session begun in another directory
    /// is moved there first.
    pub projects_dir: PathBuf,
    /// Neither checks nor moves transcripts, for a `bin` that keeps them where
    /// the app cannot see them (a container, another host): `--resume` of a
    /// pruned session, or of one begun in another directory, fails the turn.
    pub unchecked_resume: bool,
    /// Send [`TurnRequest::system_prompt`] as `--system-prompt`, replacing
    /// Claude Code's own coding-agent prompt, for apps that are not coding
    /// tools. Off: it is appended to Claude Code's prompt.
    /// `append_system_prompt` is appended either way.
    pub replace_system_prompt: bool,
    /// The `User-Agent` of usage requests; Claude Code itself is not told.
    pub client: ClientInfo,
}

impl ClaudeConfig {
    /// `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
    fn config_dir(&self) -> PathBuf {
        self.var("CLAUDE_CONFIG_DIR").map_or_else(
            || {
                let home = self.var("HOME").map(PathBuf::from);
                let home = home.or_else(std::env::home_dir).unwrap_or_default();
                home.join(".claude")
            },
            PathBuf::from,
        )
    }

    fn transcripts_dir(&self) -> PathBuf {
        if self.projects_dir.as_os_str().is_empty() {
            self.config_dir().join("projects")
        } else {
            self.projects_dir.clone()
        }
    }

    /// Where to check transcripts; empty for no checks.
    fn checked_projects(&self) -> PathBuf {
        if self.unchecked_resume {
            PathBuf::new()
        } else {
            self.transcripts_dir()
        }
    }

    /// `key` as a spawned `claude` sees it; `None` when blank.
    fn var(&self, key: &str) -> Option<String> {
        let own = self.env.get(key).cloned();
        own.or_else(|| std::env::var(key).ok())
            .filter(|v| !v.trim().is_empty())
    }

    /// The Keychain item of Claude Code's login: one per custom config dir.
    #[cfg(any(feature = "remote-auth", feature = "usage"))]
    fn keychain_service(&self) -> String {
        use sha2::{Digest as _, Sha256};
        let default = "Claude Code-credentials";
        self.var("CLAUDE_CONFIG_DIR").map_or_else(
            || default.into(),
            |dir| {
                let hash = format!("{:x}", Sha256::digest(dir));
                format!("{default}-{}", &hash[..8])
            },
        )
    }

    /// A `Command` for `bin` with [`Self::env`] set and [`Self::env_scrub`]
    /// removed.
    pub(crate) fn command(&self, bin: impl AsRef<std::ffi::OsStr>) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(bin);
        cmd.envs(&self.env);
        for key in &self.env_scrub {
            cmd.env_remove(key);
        }
        cmd
    }

    fn bin_name(&self) -> &str {
        if self.bin.is_empty() {
            "claude"
        } else {
            &self.bin
        }
    }

    /// The binary [`find_binary`] resolves, else the configured name (spawn
    /// then reports it missing).
    pub fn resolved_bin(&self) -> String {
        find_binary(self.bin_name()).map_or_else(
            || self.bin_name().into(),
            |p| p.to_string_lossy().into_owned(),
        )
    }
}

/// The production Claude Code provider.
pub struct ClaudeProvider {
    cfg: parking_lot::RwLock<Arc<ClaudeConfig>>,
    /// The catalog from the last probe that reported models, so
    /// account-only models do not flicker out when a probe fails.
    probed: parking_lot::Mutex<Option<Vec<ModelChoice>>>,
    /// One login refresh at a time: refresh tokens are single-use.
    #[cfg(feature = "remote-auth")]
    refreshing: tokio::sync::Mutex<()>,
}

const CAPS: ProviderCaps = ProviderCaps {
    permission: PermissionRoute::McpPromptTool,
    steer: SteerSupport::Live,
    history: HistoryMode::Native,
    tool_transport: ToolTransport::Mcp,
    native_fork: true,
    images: true,
    can_disable_tools: true,
    max_turns: true,
    partials: true,
    user_mcp: McpTransports {
        http: true,
        stdio: true,
    },
    structured_output: true,
    mcp_call_hold: None,
    read_only: ReadOnlySupport::Tools,
    ..ProviderCaps::BASELINE
};

impl ClaudeProvider {
    /// A provider that launches `claude` per `cfg`. Spawns nothing until a turn
    /// or probe runs.
    pub fn new(cfg: ClaudeConfig) -> Self {
        Self {
            cfg: parking_lot::RwLock::new(Arc::new(cfg)),
            probed: parking_lot::Mutex::default(),
            #[cfg(feature = "remote-auth")]
            refreshing: tokio::sync::Mutex::default(),
        }
    }

    /// Replaces the config: running turns keep the old one, everything
    /// started from now on uses `cfg`. The probed models are kept.
    pub fn reconfigure(&self, cfg: ClaudeConfig) {
        *self.cfg.write() = Arc::new(cfg);
    }

    fn cfg(&self) -> Arc<ClaudeConfig> {
        self.cfg.read().clone()
    }

    /// The last good probed catalog, probing only until one succeeds.
    pub async fn known_models(&self) -> Vec<ModelChoice> {
        if let Some(last) = self.probed.lock().clone() {
            return last;
        }
        self.models().await.unwrap_or_default()
    }

    /// Kills the turns a crashed host app left running. Run before any turn: an
    /// orphan keeps appending to the session transcript, and the next
    /// `--resume` follows its stale branch.
    pub async fn reap_stale_turns(&self) {
        proc::reap_stale_turns(&self.cfg().turn_pid_dir).await;
    }

    /// What makes session `handle` resumable on another host: the root
    /// ([`ClaudeConfig::projects_dir`]) and the absolute paths of the
    /// session's files below it, `<project>/<id>.jsonl` and `<project>/<id>/`.
    /// Copy them to the same places under the other host's root; a turn moves
    /// the session to the project of its `cwd`. An empty or unknown handle has
    /// no files. `None` when `handle` is not a session id.
    pub fn session_files(&self, handle: &str) -> Option<(PathBuf, Vec<PathBuf>)> {
        let root = self.cfg().transcripts_dir();
        if root.as_os_str().is_empty() || !plain_id(handle) {
            return None;
        }
        let mut files = Vec::new();
        if handle.is_empty() {
            return Some((root, files));
        }
        for p in std::fs::read_dir(&root).into_iter().flatten().flatten() {
            if !p.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            // Symlinks could lead out of the root.
            let real = |path: &PathBuf| std::fs::symlink_metadata(path).ok();
            let file = p.path().join(format!("{handle}.jsonl"));
            if real(&file).is_some_and(|m| m.is_file()) {
                files.push(file);
                let side = p.path().join(handle);
                if real(&side).is_some_and(|m| m.is_dir()) {
                    files.extend(files_below(&side));
                }
            }
        }
        Some((root, files))
    }

    /// Claude Code's own login, for a `claude` that runs in a sandbox behind
    /// the app's proxy. Read from Claude Code's store for every request and
    /// refreshed by Claude Code (`claude auth status`).
    #[cfg(feature = "remote-auth")]
    pub fn remote_auth(self: &Arc<Self>) -> Arc<dyn crate::remote_auth::RemoteAuth> {
        Arc::new(remote_auth::Login(Arc::clone(self)))
    }
}

#[async_trait::async_trait]
impl Provider for ClaudeProvider {
    fn id(&self) -> &str {
        PROVIDER_CLAUDE_CODE
    }

    fn label(&self) -> &str {
        "Claude Code"
    }

    fn caps(&self) -> &ProviderCaps {
        &CAPS
    }

    fn availability(&self) -> Availability {
        if find_binary(self.cfg().bin_name()).is_none() {
            return Availability::Unavailable(format!(
                "Claude Code not found: install it, then run `{LOGIN_HINT}`"
            ));
        }
        Availability::Ready
    }

    async fn status(&self) -> ProviderStatus {
        status::probe(&self.cfg()).await
    }

    /// The pinned list plus any extra models the local CLI reports for the
    /// account.
    async fn models(&self) -> Result<Vec<ModelChoice>, ProviderError> {
        let probed = status::probe_models(&self.cfg()).await;
        if probed.is_empty() {
            return Ok(self.cached_models());
        }
        let models = flags::with_probed(&probed);
        *self.probed.lock() = Some(models.clone());
        Ok(models)
    }

    fn cached_models(&self) -> Vec<ModelChoice> {
        self.probed.lock().clone().unwrap_or_else(flags::catalog)
    }

    fn resolve_model(&self, model: &str, flags: &Flags) -> String {
        flags::resolve_model(model, flags)
    }

    fn context_window(&self, model: &str, flags: &Flags) -> i64 {
        flags::context_window(model, flags)
    }

    fn model_label(&self, model: &str) -> String {
        flags::model_label(model)
    }

    fn oneshot_flags(&self, _model: &str) -> Flags {
        Flags::from([("effort".to_owned(), "low".to_owned())])
    }

    /// A `resume_session` whose transcript is confirmed gone starts a fresh
    /// session with [`TurnRequest::resume_fallback_prompt`] on stdin (the
    /// CLI would refuse `--resume` with "No conversation found"). With
    /// [`ClaudeConfig::unchecked_resume`], that refusal fails the turn instead. A
    /// transcript under another project moves to the project of `cwd`.
    async fn run_turn(
        &self,
        mut req: TurnRequest,
        cx: TurnContext,
    ) -> Result<TurnResult, ProviderError> {
        CAPS.check(&req, self.label())?;
        let cfg = self.cfg();
        let projects = cfg.checked_projects();
        drop_missing_resume(&projects, &mut req);
        move_transcript(&projects, &req.cwd, &req.resume_session);
        if req.permission_mode == PermissionMode::Ask
            && req
                .host_mcp
                .as_ref()
                .is_none_or(|h| h.url.is_empty() || h.name.is_empty())
        {
            return Err(ProviderError::new(
                ErrorKind::Unavailable,
                "Claude Code asks for permission through the host MCP server: set \
                 TurnRequest.host_mcp, or use PermissionMode::Deny or Bypass",
            ));
        }
        runner::run(&cfg, req, cx).await
    }

    fn defers_prompt(&self) -> bool {
        true
    }

    /// Claude persists UUIDs; `agent-` ids belong to another harness. A
    /// handle whose transcript Claude pruned no longer fits either; one under
    /// any project fits (the turn moves it to its `cwd`).
    fn resume_handle_fits(&self, handle: &str) -> bool {
        let h = handle.trim();
        h.is_empty()
            || (!h.starts_with("agent-") && transcript_kept(&self.cfg().checked_projects(), h))
    }

    /// Claude defined most of the common vocabulary; only `Agent` (renamed
    /// from `Task` in v2.1.63) maps back to the subagent card's `Task`.
    fn display_tool(&self, name: &str, input: &str) -> ToolDisplay {
        ToolDisplay {
            name: canonical_claude_tool(name).to_owned(),
            input: input.to_owned(),
        }
    }
}

/// Turns a resume of a pruned transcript into a fresh session carrying the
/// fallback prompt.
fn drop_missing_resume(projects_dir: &std::path::Path, req: &mut TurnRequest) {
    let id = req.resume_session.trim();
    if id.is_empty() || transcript_kept(projects_dir, id) {
        return;
    }
    tracing::warn!("claude session {id:?} is gone: starting a new session");
    if !req.resume_fallback_prompt.is_empty() {
        req.prompt = std::mem::take(&mut req.resume_fallback_prompt);
        req.prompt_on_stdin = true;
    }
    req.resume_session.clear();
    req.fork_session = false;
}

/// Whether any project under `projects_dir` still holds `<id>.jsonl`. True
/// when the dir is empty or unreadable: only a confirmed miss drops a handle.
fn transcript_kept(projects_dir: &std::path::Path, id: &str) -> bool {
    if projects_dir.as_os_str().is_empty() || id.contains(['/', '\\']) {
        return true;
    }
    let Ok(dirs) = std::fs::read_dir(projects_dir) else {
        return true;
    };
    let file = format!("{id}.jsonl");
    dirs.flatten().any(|d| d.path().join(&file).is_file())
}

/// Moves session `id` (`<id>.jsonl` and its `<id>/` side dir) into the
/// project of `cwd`, where `--resume` looks for it, so a session begun in
/// another directory (a worktree that moved, a different checkout) resumes
/// where the turn runs now.
fn move_transcript(projects_dir: &std::path::Path, cwd: &std::path::Path, id: &str) {
    if projects_dir.as_os_str().is_empty() || id.is_empty() || id.contains(['/', '\\', '.']) {
        return;
    }
    let Ok(real) = std::fs::canonicalize(cwd) else {
        return;
    };
    // simplify: Claude hashes project names over 200 characters; those are
    // not found here, and such a session stays put.
    let key: String = real
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let here = projects_dir.join(key);
    let file = format!("{id}.jsonl");
    if here.join(&file).is_file() {
        return;
    }
    let Ok(dirs) = std::fs::read_dir(projects_dir) else {
        return;
    };
    let Some(from) = dirs
        .flatten()
        .map(|d| d.path())
        .find(|d| d.join(&file).is_file())
    else {
        return;
    };
    // Best effort: a session that stays put fails `--resume` with Claude's own error.
    let _ = std::fs::create_dir_all(&here);
    for name in [file, id.to_owned()] {
        let _ = std::fs::rename(from.join(&name), here.join(&name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_moves_to_the_directory_it_resumes_in() {
        let tmp = tempfile::tempdir().unwrap();
        let projects = tmp.path().join("projects");
        let old = projects.join("-Users-me-repo");
        std::fs::create_dir_all(old.join("s1/subagents")).unwrap();
        std::fs::write(old.join("s1.jsonl"), "history").unwrap();
        let cwd = tmp.path().join("worktrees/w1");
        std::fs::create_dir_all(&cwd).unwrap();
        let p = ClaudeProvider::new(ClaudeConfig {
            projects_dir: projects.clone(),
            ..Default::default()
        });
        assert!(p.resume_handle_fits("s1"));
        move_transcript(&projects, &cwd, "s1");
        let key: String = std::fs::canonicalize(&cwd)
            .unwrap()
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let here = projects.join(key);
        assert_eq!(
            std::fs::read_to_string(here.join("s1.jsonl")).unwrap(),
            "history"
        );
        assert!(here.join("s1/subagents").is_dir());
        assert!(!old.join("s1.jsonl").exists());
        move_transcript(&projects, &cwd, "s1");
        assert!(here.join("s1.jsonl").is_file(), "already there stays");
        assert!(p.resume_handle_fits("s1"));
        move_transcript(&projects, &cwd, "../s1");
        move_transcript(&projects, &cwd, "missing");
        assert!(here.join("s1.jsonl").is_file());
    }

    fn script(dir: &std::path::Path, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("claude");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    /// A failed probe keeps the last good list; `known_models` spawns
    /// claude only until a probe succeeds.
    #[tokio::test]
    async fn probed_models_survive_failures_and_cache() {
        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("ran");
        let reply = r#"{"type":"control_response","response":{"request_id":"models","response":{"models":[{"value":"claude-mythos-5-1","displayName":"Mythos 5.1"}]}}}"#;
        let bin = script(
            dir.path(),
            &format!(
                "touch '{}'\n[ -f '{}.off' ] || echo '{reply}'",
                ran.display(),
                ran.display()
            ),
        );
        let p = ClaudeProvider::new(ClaudeConfig {
            bin,
            ..Default::default()
        });
        let mythos = |m: &[ModelChoice]| m.iter().any(|m| m.label == "Mythos 5.1");

        assert!(mythos(&p.known_models().await));
        assert!(ran.exists());

        std::fs::remove_file(&ran).unwrap();
        assert!(mythos(&p.known_models().await));
        assert!(!ran.exists(), "spawned despite a cached probe");

        std::fs::write(ran.with_extension("off"), "").unwrap();
        assert!(mythos(&p.models().await.unwrap()));
        assert!(ran.exists());
        assert!(mythos(&p.cached_models()));
    }

    #[test]
    fn availability_and_identity() {
        let p = ClaudeProvider::new(ClaudeConfig::default());
        let found = find_binary("claude").is_some();
        assert_eq!(p.availability() == Availability::Ready, found);
        assert_eq!((p.id(), p.label()), ("claude-code", "Claude Code"));
        let missing = ClaudeProvider::new(ClaudeConfig {
            bin: "/no/such/claude".into(),
            ..Default::default()
        });
        p.reconfigure(ClaudeConfig {
            bin: "/no/such/claude".into(),
            ..Default::default()
        });
        assert_eq!(p.availability(), missing.availability());
        assert_eq!(
            missing.availability(),
            Availability::Unavailable(
                "Claude Code not found: install it, then run `claude auth login`".into()
            )
        );
        assert_eq!(p.caps().permission, PermissionRoute::McpPromptTool);
        assert_eq!(p.oneshot_flags("haiku")["effort"], "low");
    }

    #[test]
    fn resume_handles() {
        let p = ClaudeProvider::new(ClaudeConfig {
            unchecked_resume: true,
            ..Default::default()
        });
        assert!(p.resume_handle_fits(""));
        assert!(p.resume_handle_fits("7f0c2c0e-uuid"));
        assert!(!p.resume_handle_fits("agent-123"));
    }

    #[test]
    fn a_pruned_transcript_does_not_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("-Users-me-repo");
        std::fs::create_dir(&proj).unwrap();
        std::fs::write(proj.join("kept.jsonl"), "").unwrap();
        let p = ClaudeProvider::new(ClaudeConfig {
            projects_dir: tmp.path().into(),
            ..Default::default()
        });
        assert!(p.resume_handle_fits("kept"));
        assert!(!p.resume_handle_fits("pruned"));
        let unread = ClaudeProvider::new(ClaudeConfig {
            projects_dir: tmp.path().join("missing"),
            ..Default::default()
        });
        assert!(unread.resume_handle_fits("pruned"));

        let mut req = TurnRequest {
            prompt: "hi".into(),
            resume_session: "pruned".into(),
            fork_session: true,
            resume_fallback_prompt: "history hi".into(),
            ..Default::default()
        };
        let mut kept = TurnRequest {
            resume_session: "kept".into(),
            ..req.clone()
        };
        drop_missing_resume(tmp.path(), &mut kept);
        assert_eq!(
            (kept.resume_session.as_str(), kept.prompt.as_str()),
            ("kept", "hi")
        );
        drop_missing_resume(tmp.path(), &mut req);
        assert_eq!(req.prompt, "history hi");
        assert!(req.prompt_on_stdin && req.resume_session.is_empty() && !req.fork_session);
    }

    #[test]
    fn session_files_stay_below_the_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("projects");
        let proj = root.join("-Users-me-repo");
        std::fs::create_dir_all(proj.join("s1/subagents")).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        for f in [
            proj.join("s1.jsonl"),
            proj.join("s1/subagents/a.jsonl"),
            proj.join("s2.jsonl"),
            outside.join("s1.jsonl"),
            outside.join("s3.jsonl"),
        ] {
            std::fs::write(f, "").unwrap();
        }
        for (to, from) in [
            (outside.clone(), root.join("linked")),
            (outside.join("s3.jsonl"), proj.join("s3.jsonl")),
            (outside.clone(), proj.join("s2")),
            (outside.join("s3.jsonl"), proj.join("s1/link.jsonl")),
        ] {
            std::os::unix::fs::symlink(to, from).unwrap();
        }
        let p = ClaudeProvider::new(ClaudeConfig {
            projects_dir: root.clone(),
            ..Default::default()
        });
        let files = |h: &str| p.session_files(h).map(|(r, f)| (r == root, f));
        let s1 = vec![proj.join("s1.jsonl"), proj.join("s1/subagents/a.jsonl")];
        assert_eq!(files("s1"), Some((true, s1)));
        assert_eq!(files("s2"), Some((true, vec![proj.join("s2.jsonl")])));
        for h in ["", "s3", "gone"] {
            assert_eq!(files(h), Some((true, vec![])), "{h}");
        }
        let abs = outside.join("s1");
        for h in [
            "..",
            "../outside/s1",
            "s1/..",
            "a\\b",
            &abs.to_string_lossy(),
        ] {
            assert_eq!(files(h), None, "{h}");
        }
        let env = |key: &str, dir: &std::path::Path| ClaudeConfig {
            env: [(key.to_owned(), dir.to_string_lossy().into_owned())].into(),
            ..Default::default()
        };
        let configured = ClaudeProvider::new(env("CLAUDE_CONFIG_DIR", tmp.path()));
        assert_eq!(configured.session_files("gone"), Some((root, vec![])));
        assert!(configured.resume_handle_fits("s1") && !configured.resume_handle_fits("gone"));
        let unchecked = ClaudeProvider::new(ClaudeConfig {
            unchecked_resume: true,
            ..env("CLAUDE_CONFIG_DIR", tmp.path())
        });
        assert!(unchecked.resume_handle_fits("gone"));
        if std::env::var_os("CLAUDE_CONFIG_DIR").is_none() {
            let home = env("HOME", tmp.path()).transcripts_dir();
            assert_eq!(home, tmp.path().join(".claude/projects"));
        }
    }

    #[test]
    fn display_maps_agent_to_task() {
        let p = ClaudeProvider::new(ClaudeConfig::default());
        let d = p.display_tool("Agent", r#"{"x":1}"#);
        assert_eq!((d.name.as_str(), d.input.as_str()), ("Task", r#"{"x":1}"#));
        assert_eq!(p.display_tool("Bash", "{}").name, "Bash");
    }
}
