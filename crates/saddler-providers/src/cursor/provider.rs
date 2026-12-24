//! [`saddler_core::Provider`] for Cursor: the bridge pool, the bridge
//! self-heal, the status probes, and the catalog.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use saddler_core::catalog::PROVIDER_CURSOR;
use saddler_core::{
    Availability, ErrorKind, Flags, HistoryMode, InstallProgress, McpTransports, ModelChoice,
    PendingLogin, PermissionRoute, Problem, Provider, ProviderCaps, ProviderError, ProviderStatus,
    ReadOnlySupport, SteerSupport, ToolDisplay, ToolTransport, TurnContext, TurnRequest,
    TurnResult,
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::cursor::attribution::{attribution_config_path, write_attribution_config};
use crate::cursor::bridge::BridgeConfig;
use crate::cursor::catalog::cursor_catalog_models;
use crate::cursor::client::Model;
use crate::cursor::connect::Error;
use crate::cursor::context::resolve_context_window;
use crate::cursor::locate::{locate, owned_bridge_root, sdk_version};
use crate::cursor::login::{
    Auth, AuthEndpoints, CursorKeyEvent, CursorLogin, CursorSession, LOGIN_TIMEOUT, Logins,
    read_session,
};
use crate::cursor::pool::{NO_API_KEY, Pool, PoolError};
use crate::cursor::projectdirs::remove_cursor_project_dirs_in;
use crate::cursor::runner::RunFailure;
use crate::cursor::status::{
    CursorStatus, KEY_REJECTED, apply_cursor_pin, apply_cursor_probe, probe_cursor,
};
use crate::cursor::tools::display_tool;

const CAPS: ProviderCaps = ProviderCaps {
    // No prompt tool: the sandbox is off and tools are pre-scoped.
    permission: PermissionRoute::None,
    steer: SteerSupport::LiveOrRestart,
    history: HistoryMode::Native,
    tool_transport: ToolTransport::Mcp,
    native_fork: false,
    images: true,
    // createPlan and the built-ins cannot be turned off.
    can_disable_tools: false,
    read_only: ReadOnlySupport::Tools,
    max_turns: false,
    partials: true,
    user_mcp: McpTransports {
        http: true,
        stdio: true,
    },
    // sdk.v1 `SendOptions.output_schema` (cursor-sdk 1.5.6+).
    structured_output: true,
    mcp_call_hold: Some(saddler_core::SHORT_CALL_HOLD),
    browser_login: true,
    install: true,
};

/// Where to send a user who has no credentials. Apps start the browser
/// sign-in with [`CursorProvider::start_login`].
pub const LOGIN_HINT: &str = "Sign in with your Cursor account, or set a Cursor API key";

const NO_AUTH_FILE: &str = "Cursor sign-in needs CursorConfig::auth_file";

/// How the Cursor provider finds its bridge and credentials.
#[derive(Debug, Clone, Default)]
pub struct CursorConfig {
    /// The Cursor API key (`crsr_…`), exported to every bridge as
    /// `CURSOR_API_KEY`. Wins over [`Self::auth_file`]. Empty = the key
    /// minted at browser sign-in.
    pub api_key: String,
    /// The browser sign-in's token file (session plus minted key), written
    /// by [`CursorProvider::start_login`]. `None` = no browser sign-in.
    pub auth_file: Option<PathBuf>,
    /// The name of the key minted at sign-in, as the Cursor dashboard lists
    /// it. Empty = `saddler`.
    pub key_name: String,
    /// Cursor's sign-in endpoints.
    pub auth_endpoints: AuthEndpoints,
    /// Where [`CursorProvider::install`] unpacks the pinned bridge
    /// (`<install_dir>/cursor-bridge`) and writes the attribution file.
    pub install_dir: PathBuf,
    /// A bridge launcher or bridge root used instead of the install (e.g. an
    /// unpacked `cursor-sdk` wheel or a standalone `cursor/sdk-bridge`
    /// release binary). Empty = `$CURSOR_SDK_BRIDGE_BIN`, then
    /// `<install_dir>/cursor-bridge`. A bridge outside `install_dir` runs as
    /// is: it is never patched, so the switches below do not apply to it
    /// (Cursor's defaults: attribution trailers on, filesystem skills).
    pub bridge_path: PathBuf,
    /// Per-cwd bridge stderr logs and pidfiles go under
    /// `<logs_dir>/cursor-bridges/`; the pidfiles let a restarted app reap
    /// bridges a crash left behind. Empty = in-memory tail only, no reaping.
    pub logs_dir: PathBuf,
    /// The home holding `~/.cursor/projects` (`None` = `$HOME`).
    pub home: Option<PathBuf>,
    /// Extra environment for every bridge.
    pub env: BTreeMap<String, String>,
    /// Environment variables bridges must not inherit (secrets). Bridges are
    /// shared per cwd, so [`TurnRequest::env_scrub`] cannot add to this.
    pub env_scrub: Vec<String>,
    /// Cursor's commit trailer. The `install_dir` bridge is always patched
    /// (pinned PyPI wheel, [`crate::cursor::PINNED_SDK_VERSION`]) so these
    /// switches work and compaction summaries stream as
    /// [`saddler_core::AgentEvent::Compact`]; a bridge whose anchors do not
    /// match fails to start. The switches are written to a file under
    /// `install_dir` on every bridge cold start and read on every turn, so
    /// providers sharing an `install_dir` share them.
    pub attribute_commits: bool,
    /// Cursor's PR attribution.
    pub attribute_prs: bool,
    /// Turns off Cursor's filesystem skills (`getAgentSkills` returns `[]`),
    /// for apps that serve skills themselves.
    pub disable_skills: bool,
    /// Skips ambient Cursor config: `~/.cursor` and the repo's own rules,
    /// skills, subagents, hooks and MCP servers. Off by default: a repo's
    /// rules are project context.
    pub strict_config: bool,
    /// Built-in tools removed from every agent, e.g.
    /// [`crate::cursor::DISALLOWED_BUILTINS`].
    pub disallowed_tools: Vec<String>,
}

impl CursorConfig {
    fn auth(&self, events: &broadcast::Sender<CursorKeyEvent>) -> Option<Arc<Auth>> {
        let path = self.auth_file.clone()?;
        Some(Arc::new(Auth::new(
            path,
            self.auth_endpoints.clone(),
            &self.key_name,
            events.clone(),
        )))
    }

    /// A throwaway probe bridge (no cwd, no log dir).
    fn probe_bridge(&self, bin: PathBuf, api_key: &str) -> BridgeConfig {
        BridgeConfig {
            bin,
            api_key: api_key.to_owned(),
            home: self.home.clone(),
            env: self.env.clone(),
            env_scrub: self.env_scrub.clone(),
            ..Default::default()
        }
    }
}

/// The Cursor provider.
pub struct CursorProvider {
    /// Holds the config.
    pool: Arc<Pool>,
    auth: RwLock<Option<Arc<Auth>>>,
    pub(super) key_events: broadcast::Sender<CursorKeyEvent>,
    /// Serializes session refresh and key rotation.
    auth_lock: tokio::sync::Mutex<()>,
    /// The bearer the key was last exchanged for.
    #[cfg(feature = "remote-auth")]
    pub(super) exchanged: tokio::sync::Mutex<Option<crate::cursor::remote_auth::Exchanged>>,
    logins: Logins,
    /// The last good ListModels result (offline catalog).
    catalog: Mutex<Option<Vec<Model>>>,
}

impl CursorProvider {
    /// A provider for `cfg`. Starts no bridge until a turn, probe or model list
    /// needs one.
    pub fn new(cfg: CursorConfig) -> Self {
        let key_events = broadcast::Sender::new(16);
        Self {
            auth: RwLock::new(cfg.auth(&key_events)),
            pool: Arc::new(Pool::new(Arc::new(cfg))),
            key_events,
            auth_lock: tokio::sync::Mutex::new(()),
            #[cfg(feature = "remote-auth")]
            exchanged: tokio::sync::Mutex::default(),
            logins: Logins::default(),
            catalog: Mutex::new(None),
        }
    }

    /// Replaces the config: running turns and pending sign-ins keep the old
    /// one, everything started from now on uses `cfg`. Warm bridges stay
    /// unless what they were started with changed; then the next turn in
    /// their directory replaces them. The attribution and skills switches
    /// apply to running bridges from their next turn. The model list is kept.
    pub fn reconfigure(&self, cfg: CursorConfig) {
        let old = self.cfg();
        if (&old.auth_file, &old.auth_endpoints, &old.key_name)
            != (&cfg.auth_file, &cfg.auth_endpoints, &cfg.key_name)
        {
            *self.auth.write() = cfg.auth(&self.key_events);
        }
        self.pool.set_cfg(cfg);
        let owned = self
            .locate()
            .is_ok_and(|bin| owned_bridge_root(&self.cfg().install_dir, &bin).is_some());
        if owned {
            self.write_attribution();
        }
    }

    /// Closes warm bridges: idle ones now, busy ones when their turns end.
    /// The next turn starts a fresh bridge, e.g. on a newly installed SDK.
    pub async fn close_when_idle(&self) {
        self.pool.close_when_idle().await;
    }

    pub(super) fn cfg(&self) -> Arc<CursorConfig> {
        self.pool.cfg()
    }

    fn auth(&self) -> Option<Arc<Auth>> {
        self.auth.read().clone()
    }

    fn locate(&self) -> Result<PathBuf, String> {
        let cfg = self.cfg();
        locate(&cfg.install_dir, &cfg.bridge_path)
    }

    fn write_attribution(&self) {
        let cfg = self.cfg();
        if let Some(path) = attribution_config_path(&cfg.install_dir)
            && let Err(e) = write_attribution_config(
                &path,
                cfg.attribute_commits,
                cfg.attribute_prs,
                !cfg.disable_skills,
            )
        {
            tracing::warn!("write cursor attribution config: {e}");
        }
    }

    /// Fills [`Provider::cached_models`] from the `models` array of a
    /// ListModels answer, for tests that must not start a bridge.
    ///
    /// # Errors
    ///
    /// When `models` is not a list of Cursor models.
    #[cfg(feature = "testing")]
    pub fn seed_models(&self, models: serde_json::Value) -> serde_json::Result<()> {
        *self.catalog.lock() = Some(serde_json::from_value(models)?);
        Ok(())
    }

    /// The key turns use: [`CursorConfig::api_key`], else the sign-in's,
    /// with the session refreshed and the key rotated when they near
    /// expiry. Empty = no credentials.
    pub(super) async fn credentials(&self) -> (String, Option<CursorSession>) {
        let cfg = self.cfg();
        let explicit = cfg.api_key.trim();
        if !explicit.is_empty() {
            return (explicit.to_owned(), None);
        }
        match self.session().await {
            Some(s) => (s.api_key.clone(), Some(s)),
            None => Default::default(),
        }
    }

    /// The browser sign-in, with the session refreshed and the key rotated
    /// when they near expiry, for an app that calls Cursor itself. `None` =
    /// not signed in. A turn never refreshes at the same time.
    pub async fn session(&self) -> Option<CursorSession> {
        let auth = self.auth()?;
        let _g = self.auth_lock.lock().await;
        auth.current().await
    }

    /// The key turns use, for a bridge that runs in a sandbox behind the app's
    /// proxy. Its stand-ins are environment variables: the bridge inherits
    /// them, and `CURSOR_API_KEY` is also the [`CursorConfig::api_key`] there.
    /// The bridge's Node reads `HTTPS_PROXY` only with `NODE_USE_ENV_PROXY=1`.
    #[cfg(feature = "remote-auth")]
    pub fn remote_auth(self: &Arc<Self>) -> Arc<dyn crate::remote_auth::RemoteAuth> {
        Arc::new(crate::cursor::remote_auth::Login(Arc::clone(self)))
    }

    /// Reports each change of the key minted from the browser sign-in, for an
    /// app that hands it on. [`CursorProvider::session`] has the new key.
    pub fn key_events(&self) -> broadcast::Receiver<CursorKeyEvent> {
        self.key_events.subscribe()
    }

    /// Starts a browser sign-in and returns the URL to open; a second call
    /// while one is pending returns the same sign-in. It expires after 3
    /// minutes.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Unavailable`] without a [`CursorConfig::auth_file`],
    /// [`ErrorKind::Auth`] when the sign-in cannot start.
    pub async fn start_login(&self) -> Result<CursorLogin, ProviderError> {
        let auth = self.auth().ok_or_else(no_auth_file)?;
        self.logins
            .start(auth, LOGIN_TIMEOUT)
            .await
            .map_err(|e| ProviderError::new(ErrorKind::Auth, e))
    }

    /// Waits for the sign-in to finish (session saved, key minted), then
    /// reports [`Provider::status`]. New turns pick up the key.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Auth`] when the sign-in fails, expires, is cancelled or
    /// `login_id` is unknown.
    pub async fn wait_login(&self, login_id: &str) -> Result<ProviderStatus, ProviderError> {
        self.logins
            .wait(login_id)
            .await
            .map_err(|e| ProviderError::new(ErrorKind::Auth, e))?;
        Ok(self.status().await)
    }

    /// Stops a pending sign-in started by [`CursorProvider::start_login`].
    pub async fn cancel_login(&self, login_id: &str) {
        self.logins.cancel(Some(login_id)).await;
    }

    /// Cancels a pending sign-in, revokes the minted key and deletes
    /// [`CursorConfig::auth_file`]. Bridges on that key stop.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Unavailable`] without a [`CursorConfig::auth_file`],
    /// [`ErrorKind::Failed`] when the key cannot be revoked or the file
    /// cannot be deleted.
    pub async fn logout(&self) -> Result<(), ProviderError> {
        let auth = self.auth().ok_or_else(no_auth_file)?;
        self.logins.cancel(None).await;
        let _g = self.auth_lock.lock().await;
        auth.logout().await.map_err(ProviderError::failed)?;
        if self.cfg().api_key.trim().is_empty() {
            self.pool.close().await;
        }
        Ok(())
    }

    /// The richer status card behind [`Provider::status`].
    pub async fn cursor_status(&self) -> CursorStatus {
        let (key, session) = self.credentials().await;
        let mut out = self.probe(&key, true).await;
        if let Some(s) = session {
            out.browser_login = true;
            if !s.email.is_empty() {
                out.account.clone_from(&s.email);
                out.email = s.email;
            }
        }
        if key.is_empty() {
            out.login_hint = LOGIN_HINT.into();
        }
        out
    }

    /// Validates a key that has not been saved; empty falls back to the
    /// configured one.
    pub async fn test_key(&self, api_key: &str) -> CursorStatus {
        let key = match api_key.trim() {
            "" => self.credentials().await.0,
            k => k.to_owned(),
        };
        if key.is_empty() {
            return CursorStatus {
                error: "Enter an API key first.".into(),
                problem: Some(Problem::NotSignedIn),
                ..Default::default()
            };
        }
        self.probe(&key, false).await
    }

    /// The installed bridge: path, version and pin (the `bridge_*`,
    /// `pinned_version` and `update_available` fields). Needs no key and
    /// starts no process; `authenticated` stays false.
    pub fn bridge(&self) -> CursorStatus {
        let bin = match self.locate() {
            Ok(b) => b,
            Err(e) => {
                return CursorStatus {
                    pinned_version: crate::cursor::PINNED_SDK_VERSION.into(),
                    error: e,
                    problem: Some(Problem::NotInstalled),
                    ..Default::default()
                };
            }
        };
        let mut out = CursorStatus {
            bridge_installed: true,
            bridge_path: bin.to_string_lossy().into_owned(),
            bridge_version: sdk_version(&bin),
            ..Default::default()
        };
        apply_cursor_pin(&mut out, &self.cfg().install_dir, &bin);
        out
    }

    async fn probe(&self, key: &str, remember: bool) -> CursorStatus {
        let mut out = self.bridge();
        let Ok(bin) = self.locate() else {
            return out;
        };
        let cfg = self.cfg();
        if key.is_empty() {
            out.error = NO_API_KEY.into();
            out.problem = Some(Problem::NotSignedIn);
        } else {
            match probe_cursor(cfg.probe_bridge(bin.clone(), key)).await {
                Err(e) => {
                    out.problem = Some(if e == KEY_REJECTED {
                        Problem::NotSignedIn
                    } else {
                        Problem::Other
                    });
                    out.error = e;
                }
                Ok(p) => {
                    apply_cursor_probe(&mut out, &p);
                    if remember {
                        *self.catalog.lock() = Some(p.models);
                    }
                }
            }
        }
        apply_cursor_pin(&mut out, &cfg.install_dir, &bin);
        out
    }

    /// Downloads, unpacks and patches the pinned bridge into
    /// `<install_dir>/cursor-bridge`, returning the launcher. `progress`
    /// reports each step ([`InstallProgress::event_payload`]); on failure an
    /// app can show [`crate::cursor::install_error_payload`]. Warm bridges
    /// keep running the old tree until [`CursorProvider::close_when_idle`].
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Canceled`] when `cancel` fires, else
    /// [`ErrorKind::Failed`] with the step that failed.
    pub async fn install(
        &self,
        cancel: &CancellationToken,
        progress: &(dyn Fn(InstallProgress) + Send + Sync),
    ) -> Result<PathBuf, ProviderError> {
        let bin = crate::cursor::install(&self.cfg().install_dir, cancel, progress).await?;
        self.write_attribution();
        Ok(bin)
    }

    async fn run_once(
        &self,
        req: &TurnRequest,
        cx: &mut TurnContext,
    ) -> Result<Result<TurnResult, RunFailure>, PoolError> {
        let key = self.credentials().await.0;
        let res = self.pool.ensure_runner(&cx.cancel, &req.cwd, &key).await?;
        let runner = res.runner.clone();
        let out = runner
            .run(req, &cx.cancel, cx.sink.clone(), &mut cx.steer)
            .await;
        drop(res);
        Ok(out)
    }
}

fn no_auth_file() -> ProviderError {
    ProviderError::new(ErrorKind::Unavailable, NO_AUTH_FILE)
}

fn unavailable(e: PoolError) -> ProviderError {
    ProviderError::new(ErrorKind::Unavailable, e.0)
}

fn failure(cancel: &CancellationToken, f: RunFailure) -> ProviderError {
    if f.err.is_canceled() || cancel.is_cancelled() {
        return ProviderError::canceled().with_partial(*f.partial);
    }
    let kind = match f.err.connect() {
        Some(c) if c.transient() => ErrorKind::Transient,
        Some(c) if c.unauthenticated() => ErrorKind::Auth,
        _ => ErrorKind::Failed,
    };
    ProviderError::new(kind, f.err.to_string()).with_partial(*f.partial)
}

/// A failure before any run-stream event could be emitted (CreateAgent or
/// ResumeAgent), as opposed to a mid-Send transport drop.
pub(crate) fn cursor_died_before_turn(err: &Error) -> bool {
    err.to_string().contains("cursor create agent:")
}

#[async_trait::async_trait]
impl Provider for CursorProvider {
    fn id(&self) -> &str {
        PROVIDER_CURSOR
    }

    fn label(&self) -> &str {
        "Cursor"
    }

    fn caps(&self) -> &ProviderCaps {
        &CAPS
    }

    fn availability(&self) -> Availability {
        let signed_in = self.auth().is_some_and(|a| read_session(&a.path).is_some());
        if self.cfg().api_key.trim().is_empty() && !signed_in {
            return Availability::Unavailable(NO_API_KEY.into());
        }
        match self.locate() {
            Ok(_) => Availability::Ready,
            Err(e) => Availability::Unavailable(e),
        }
    }

    async fn status(&self) -> ProviderStatus {
        self.cursor_status().await.into()
    }

    /// Live ListModels through a throwaway bridge; the cache only takes a
    /// successful list.
    async fn models(&self) -> Result<Vec<ModelChoice>, ProviderError> {
        let key = self.credentials().await.0;
        if key.is_empty() {
            return Err(ProviderError::new(ErrorKind::Unavailable, NO_API_KEY));
        }
        let bin = self
            .locate()
            .map_err(|e| ProviderError::new(ErrorKind::Unavailable, e))?;
        let models = crate::cursor::status::list_models(self.cfg().probe_bridge(bin, &key))
            .await
            .map_err(ProviderError::failed)?;
        let out = cursor_catalog_models(&models);
        *self.catalog.lock() = Some(models);
        Ok(out)
    }

    fn cached_models(&self) -> Vec<ModelChoice> {
        self.catalog
            .lock()
            .as_deref()
            .map(cursor_catalog_models)
            .unwrap_or_default()
    }

    fn context_window(&self, model: &str, flags: &Flags) -> i64 {
        resolve_context_window(model, flags)
    }

    /// One turn, with the bridge self-heal: a bridge that died before
    /// anything streamed (CreateAgent refused) is replaced and the turn
    /// retried once. A mid-stream drop also replaces the bridge but is not
    /// retried: events may already be recorded.
    async fn run_turn(
        &self,
        req: TurnRequest,
        mut cx: TurnContext,
    ) -> Result<TurnResult, ProviderError> {
        CAPS.check(&req, self.label())?;
        let first = self.run_once(&req, &mut cx).await.map_err(unavailable)?;
        let fail = match first {
            Ok(r) => return Ok(r),
            Err(f) => f,
        };
        if !fail.err.bridge_unreachable() {
            return Err(failure(&cx.cancel, fail));
        }
        self.pool.invalidate(&req.cwd).await;
        if !cursor_died_before_turn(&fail.err) {
            return Err(failure(&cx.cancel, fail));
        }
        // Nothing streamed yet: safe to retry once on a fresh bridge.
        match self.run_once(&req, &mut cx).await {
            Err(e) => Err(failure(
                &cx.cancel,
                RunFailure {
                    err: fail
                        .err
                        .suffix(format!(" (bridge restart failed: {})", e.0)),
                    partial: fail.partial,
                },
            )),
            Ok(Ok(r)) => Ok(r),
            Ok(Err(f)) => Err(failure(&cx.cancel, f)),
        }
    }

    /// Cursor agent ids are `agent-…`; anything else belongs to another
    /// provider. Empty always fits.
    fn resume_handle_fits(&self, handle: &str) -> bool {
        let h = handle.trim();
        h.is_empty() || h.starts_with("agent-")
    }

    fn display_tool(&self, name: &str, input: &str) -> ToolDisplay {
        display_tool(name, input)
    }

    fn display_tool_result(&self, name: &str, result: &str) -> String {
        crate::cursor::cursor_tool_result_text(name, result)
    }

    /// Stops the directory's bridge before it goes away, then removes its
    /// `~/.cursor/projects/<slug>` tree.
    async fn release_cwd(&self, cwd: &Path) -> Result<(), ProviderError> {
        self.pool.invalidate(cwd).await;
        remove_cursor_project_dirs_in(self.cfg().home.as_deref(), cwd).map_err(|e| {
            ProviderError::failed(format!("Could not remove Cursor project dirs: {e}"))
        })
    }

    async fn start_login(&self) -> Result<PendingLogin, ProviderError> {
        CursorProvider::start_login(self).await
    }

    async fn wait_login(&self, login_id: &str) -> Result<ProviderStatus, ProviderError> {
        CursorProvider::wait_login(self, login_id).await
    }

    async fn cancel_login(&self, login_id: &str) {
        CursorProvider::cancel_login(self, login_id).await;
    }

    async fn install(
        &self,
        cancel: &CancellationToken,
        progress: &(dyn Fn(InstallProgress) + Send + Sync),
    ) -> Result<PathBuf, ProviderError> {
        CursorProvider::install(self, cancel, progress).await
    }

    async fn shutdown(&self) {
        self.logins.shutdown().await;
        self.pool.close().await;
    }
}

#[cfg(test)]
mod tests;
