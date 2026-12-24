//! Agent Client Protocol provider: one generic client for every ACP stdio
//! agent ([`builtin_agents`]: Antigravity `agy acp`, `opencode acp`, Grok
//! `grok agent stdio`, or any [`AcpAgent`] an app describes). The agent is
//! spawned per turn in `TurnRequest::cwd`, speaks ACP v1 JSON-RPC on stdio,
//! and keeps the conversation (`session/resume` or `session/load`).
//! `TurnRequest::ephemeral` deletes the session the turn opened, as
//! [`AcpAgent::ephemeral`] says.

mod agent;
mod launch;
#[cfg(feature = "remote-auth")]
mod remote_auth;
mod rpc;
mod turn;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use saddler_core::{
    Availability, ErrorKind, HistoryMode, McpTransports, ModelChoice, PermissionRoute, Problem,
    Provider, ProviderCaps, ProviderError, ProviderStatus, ReadOnlySupport, SteerSupport,
    ToolDisplay, ToolTransport, TurnContext, TurnRequest, TurnResult,
};

use crate::ClientInfo;

#[cfg(feature = "testing")]
#[doc(hidden)]
pub use turn::replay;

/// How long `models()` reuses a probe, so picker refreshes do not spawn the
/// agent (and create a session) every time.
const MODELS_TTL: Duration = Duration::from_secs(5 * 60);

/// One ACP agent saddler knows how to launch. Apps extend
/// [`builtin_agents`] or describe their own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AcpAgent {
    /// The persisted provider slug (model refs are `<id>/<model>`).
    pub id: String,
    /// The human label ([`saddler_core::Provider::label`]).
    pub label: String,
    /// The binary looked up by [`find_binary`].
    pub bin: String,
    /// Arguments that start the ACP stdio server.
    pub args: Vec<String>,
    /// How to install the CLI, shown when the binary is missing.
    pub install_hint: String,
    /// The bare command that signs in (`opencode auth login`): saddler puts
    /// it in "run `…` in a terminal".
    pub login_hint: String,
    /// The agent's own tools to switch off, each with the tool to use
    /// instead (empty: none), through [`AcpAgent::tool_block`].
    pub blocked_tools: Vec<(String, String)>,
    /// How `blocked_tools` are switched off.
    pub tool_block: AcpToolBlock,
    /// Variables set on the agent process.
    pub env: Vec<(String, String)>,
    /// How a session is deleted after an ephemeral turn or a model probe.
    pub ephemeral: AcpEphemeral,
    /// The agent's own request that adds a message to a running turn, with
    /// `{sessionId, text, content}` (Grok: `_x.ai/interject`). Empty: a steer
    /// is a second `session/prompt`.
    pub steer_method: String,
}

/// How [`AcpAgent::ephemeral`] keeps a session out of the agent's own
/// history (ACP `session/close` only frees it). Only a session the turn
/// opened is deleted: an ephemeral turn that resumes one continues it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AcpEphemeral {
    /// The agent has no way; `ephemeral` is not honored.
    #[default]
    None,
    /// An ACP request with `{sessionId, cwd}` before the agent closes
    /// (Grok: `_x.ai/session/delete`).
    Request(String),
    /// `<bin> <args…> <session id>` in `cwd` after the agent exits, with
    /// the agent's environment (OpenCode: `session delete`).
    Command(Vec<String>),
}

/// How an agent's [`AcpAgent::blocked_tools`], and the tools a turn always
/// refuses, are switched off. Nothing is written into the working directory or the user's own agent config.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AcpToolBlock {
    /// The agent has no switch; blocked tools stay available, and a refusal
    /// only holds for the calls the agent asks permission for.
    #[default]
    None,
    /// Inline `OPENCODE_CONFIG_CONTENT` permission denies, which remove the
    /// tools from the model.
    OpenCodeConfig,
    /// A saddler-owned `--gemini-dir` whose `PreToolUse` hook denies the calls
    /// and names the tool to use instead. The tools stay declared to the
    /// model. Outside `Bypass`, only known reads and MCP calls run without
    /// passing the turn's permission rules.
    GeminiDirHook,
    /// `--deny` rules for the edits, commands and fetches the turn refuses
    /// (Grok). [`AcpAgent::blocked_tools`] stay available.
    GrokDeny,
}

/// The Antigravity agent's id (`agy acp`).
pub const PROVIDER_ANTIGRAVITY: &str = "antigravity";
/// The OpenCode agent's id (`opencode acp`).
pub const PROVIDER_OPENCODE: &str = "opencode";
/// The Grok agent's id (`grok agent stdio`).
pub const PROVIDER_GROK: &str = "grok";

/// The agents saddler ships. Blocked by default: tools that wait on a human
/// in the agent's own UI, or outlive the per-turn process.
pub fn builtin_agents() -> Vec<AcpAgent> {
    let s = |v: &str| v.to_owned();
    let blocked = |tools: &[&str]| tools.iter().map(|t| (s(t), String::new())).collect();
    vec![
        AcpAgent {
            id: s(PROVIDER_ANTIGRAVITY),
            label: s("Antigravity"),
            bin: s("agy"),
            args: vec![s("acp")],
            install_hint: s("Install the Antigravity CLI (agy) from https://antigravity.google"),
            login_hint: s("agy"),
            blocked_tools: blocked(&["ask_question", "manage_task", "schedule"]),
            tool_block: AcpToolBlock::GeminiDirHook,
            env: Vec::new(),
            // A throwaway --app-data-dir lost the keychain sign-in in testing.
            ephemeral: AcpEphemeral::None,
            steer_method: String::new(),
        },
        AcpAgent {
            id: s(PROVIDER_OPENCODE),
            label: s("OpenCode"),
            bin: s("opencode"),
            args: vec![s("acp")],
            install_hint: s("Install OpenCode from https://opencode.ai"),
            login_hint: s("opencode auth login"),
            blocked_tools: blocked(&["question"]),
            tool_block: AcpToolBlock::OpenCodeConfig,
            env: Vec::new(),
            ephemeral: AcpEphemeral::Command(vec![s("session"), s("delete")]),
            steer_method: String::new(),
        },
        AcpAgent {
            id: s(PROVIDER_GROK),
            label: s("Grok"),
            bin: s("grok"),
            // A shared leader process would not get this launch's flags.
            args: vec![s("agent"), s("--no-leader"), s("stdio")],
            install_hint: s("Install the Grok CLI (grok)"),
            login_hint: s("grok login"),
            blocked_tools: Vec::new(),
            tool_block: AcpToolBlock::GrokDeny,
            // Grok also loads Claude and Cursor skills; the app picks the agent.
            env: vec![
                (s("GROK_CLAUDE_SKILLS_ENABLED"), s("0")),
                (s("GROK_CURSOR_SKILLS_ENABLED"), s("0")),
            ],
            ephemeral: AcpEphemeral::Request(s("_x.ai/session/delete")),
            // Grok holds a second prompt until the running one is done.
            steer_method: s("_x.ai/interject"),
        },
    ]
}

/// The built-in agent registered under `id`.
pub fn builtin_agent(id: &str) -> Option<AcpAgent> {
    builtin_agents().into_iter().find(|a| a.id == id)
}

/// One ACP provider's setup.
#[derive(Debug, Clone, Default)]
pub struct AcpConfig {
    /// The agent to run: a [`builtin_agent`] or the app's own.
    pub agent: AcpAgent,
    /// The binary to run; `None` resolves `agent.bin` with [`find_binary`].
    pub bin: Option<PathBuf>,
    /// Where probes (`<dir>/acp-probe/<id>`) and launch homes
    /// (`<dir>/acp-home/<id>`) live; `None` uses `<tmp>/saddler`.
    pub cache_dir: Option<PathBuf>,
    /// Environment variables spawned agents must not inherit (secrets);
    /// turns add `TurnRequest::env_scrub`.
    pub env_scrub: Vec<String>,
    /// Fails a turn when the agent sends no `session/update` and asks no
    /// permission for this long (a model that stopped answering). Time a
    /// permission request waits on the user does not count. `None`: wait
    /// until cancelled.
    pub idle_timeout: Option<Duration>,
    /// What agents are told about the app.
    pub client: ClientInfo,
}

/// One ACP agent as a saddler provider.
pub struct AcpProvider {
    /// The agent the provider was built with: its identity and caps.
    agent: AcpAgent,
    cfg: RwLock<Arc<AcpConfig>>,
    /// The last good model probe and when it ran (offline fallback).
    last_models: Mutex<Option<(Instant, Vec<ModelChoice>)>>,
    /// One login refresh at a time: refresh tokens are single-use.
    #[cfg(feature = "remote-auth")]
    refreshing: tokio::sync::Mutex<()>,
}

const CAPS: ProviderCaps = ProviderCaps {
    permission: PermissionRoute::Callback,
    steer: SteerSupport::Live,
    history: HistoryMode::Native,
    tool_transport: ToolTransport::Mcp,
    native_fork: false,
    images: true,
    can_disable_tools: false,
    max_turns: false,
    partials: true,
    user_mcp: McpTransports {
        http: true,
        stdio: true,
    },
    structured_output: false,
    mcp_call_hold: None,
    read_only: ReadOnlySupport::Tools,
    ..ProviderCaps::BASELINE
};

/// Agents whose limit on an MCP call is not known.
const SHORT_HOLD_CAPS: ProviderCaps = ProviderCaps {
    mcp_call_hold: Some(saddler_core::SHORT_CALL_HOLD),
    ..CAPS
};

/// Agents without a switch: a read-only turn refuses only the calls they ask
/// about.
const UNVERIFIED_CAPS: ProviderCaps = ProviderCaps {
    read_only: ReadOnlySupport::Mode,
    ..SHORT_HOLD_CAPS
};

use crate::discover::find_binary;

impl AcpProvider {
    /// A provider for `cfg`. Spawns nothing until a turn or probe runs.
    pub fn new(cfg: AcpConfig) -> Self {
        Self {
            agent: cfg.agent.clone(),
            cfg: RwLock::new(Arc::new(cfg)),
            last_models: Mutex::default(),
            #[cfg(feature = "remote-auth")]
            refreshing: tokio::sync::Mutex::default(),
        }
    }

    /// The agent this provider was built with.
    pub fn agent(&self) -> &AcpAgent {
        &self.agent
    }

    /// Replaces the config: running turns keep the old one, everything
    /// started from now on uses `cfg`. The model list is kept. The agent's
    /// `id`, `label` and `tool_block` are the provider's identity and
    /// capabilities, so they stay as built.
    pub fn reconfigure(&self, mut cfg: AcpConfig) {
        cfg.agent.id.clone_from(&self.agent.id);
        cfg.agent.label.clone_from(&self.agent.label);
        cfg.agent.tool_block = self.agent.tool_block;
        *self.cfg.write() = Arc::new(cfg);
    }

    fn cfg(&self) -> Arc<AcpConfig> {
        self.cfg.read().clone()
    }

    /// [`AcpConfig::bin`], else `agent.bin` via [`find_binary`].
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Unavailable`] when the binary is missing or not
    /// executable; the message carries the agent's install hint.
    pub fn locate(&self) -> Result<PathBuf, ProviderError> {
        self.cfg().locate()
    }

    /// The agent's own login, for an agent that runs in a sandbox behind the
    /// app's proxy; `None` for an agent other than OpenCode and Antigravity.
    ///
    /// - **OpenCode** lends its OpenCode Zen key. `chatgpt` is the app's
    ///   ChatGPT login (`CodexProvider::remote_auth` or `ChatGptLogin::remote_auth`), if OpenCode's OpenAI
    ///   models should use it: the proxy signs those requests with that login,
    ///   so it must serve its routes too.
    /// - **Antigravity** ignores `chatgpt`. Its stand-in is for `agy`'s default
    ///   gemini dir. saddler runs `agy` on `<cache_dir>/acp-home/antigravity`,
    ///   so when a provider runs in the sandbox, write the file there as well
    ///   (`antigravity-cli/antigravity-oauth-token`).
    #[cfg(feature = "remote-auth")]
    pub fn remote_auth(
        self: &Arc<Self>,
        chatgpt: Option<Arc<dyn crate::remote_auth::RemoteAuth>>,
    ) -> Option<Arc<dyn crate::remote_auth::RemoteAuth>> {
        let provider = Arc::clone(self);
        match self.agent.id.as_str() {
            PROVIDER_OPENCODE => Some(Arc::new(remote_auth::OpenCode { provider, chatgpt })),
            PROVIDER_ANTIGRAVITY => Some(Arc::new(remote_auth::Antigravity(provider))),
            _ => None,
        }
    }

    async fn probe(&self, cfg: &AcpConfig, bin: &Path) -> Result<agent::Probe, String> {
        let dir = cfg.cache_dir();
        let a = &cfg.agent;
        let policy = turn::Policy::default();
        let mut launch = launch::Launch::new(a, bin, &dir, cfg.scrub(&[]), &policy, "")?;
        launch.client = cfg.client.clone();
        let p = agent::probe(a, &launch, &dir).await?;
        if let Ok(info) = &p.session
            && !info.model_options().is_empty()
        {
            *self.last_models.lock() = Some((Instant::now(), info.choices(a)));
        }
        Ok(p)
    }
}

impl AcpConfig {
    fn locate(&self) -> Result<PathBuf, ProviderError> {
        let a = &self.agent;
        let found = match &self.bin {
            Some(p) if crate::discover::executable(p) => Ok(p.clone()),
            Some(p) => Err(format!("{} is not an executable", p.display())),
            None => find_binary(&a.bin)
                .ok_or_else(|| format!("{} not found: {}", a.bin, a.install_hint)),
        };
        found.map_err(|e| ProviderError::new(ErrorKind::Unavailable, e))
    }

    fn scrub(&self, extra: &[String]) -> Vec<String> {
        let mut v = self.env_scrub.clone();
        v.extend(extra.iter().cloned());
        v
    }

    fn cache_dir(&self) -> PathBuf {
        self.cache_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("saddler"))
    }
}

#[async_trait::async_trait]
impl Provider for AcpProvider {
    fn id(&self) -> &str {
        &self.agent.id
    }

    fn label(&self) -> &str {
        &self.agent.label
    }

    fn caps(&self) -> &ProviderCaps {
        match self.agent.tool_block {
            AcpToolBlock::OpenCodeConfig => &CAPS,
            AcpToolBlock::GeminiDirHook | AcpToolBlock::GrokDeny => &SHORT_HOLD_CAPS,
            AcpToolBlock::None => &UNVERIFIED_CAPS,
        }
    }

    fn availability(&self) -> Availability {
        Availability::Ready
    }

    /// `installed`/`path` from [`AcpProvider::locate`], `version` from
    /// `agentInfo`, `authenticated` when a probe session opens, `model_count`
    /// from its models, `error` the install or sign-in reason.
    async fn status(&self) -> ProviderStatus {
        let cfg = self.cfg();
        let mut st = ProviderStatus {
            login_hint: cfg.agent.login_hint.clone(),
            ..Default::default()
        };
        let bin = match cfg.locate() {
            Ok(b) => b,
            Err(e) => {
                return ProviderStatus {
                    error: e.message,
                    problem: Some(Problem::NotInstalled),
                    ..st
                };
            }
        };
        st.installed = true;
        st.path = bin.to_string_lossy().into_owned();
        match self.probe(&cfg, &bin).await {
            Err(e) => {
                st.error = e;
                st.problem = Some(Problem::Other);
            }
            Ok(p) => {
                st.version = p.version;
                match p.session {
                    Ok(info) => {
                        st.authenticated = true;
                        st.login_hint.clear();
                        st.model_count = i64::try_from(info.model_options().len()).unwrap_or(0);
                    }
                    Err((problem, e)) => {
                        st.error = e;
                        st.problem = Some(problem);
                    }
                }
            }
        }
        st
    }

    /// The probed list, reused for `MODELS_TTL`.
    async fn models(&self) -> Result<Vec<ModelChoice>, ProviderError> {
        if let Some((at, m)) = self.last_models.lock().as_ref()
            && at.elapsed() < MODELS_TTL
        {
            return Ok(m.clone());
        }
        let unavailable = |e: String| ProviderError::new(ErrorKind::Unavailable, e);
        let cfg = self.cfg();
        let bin = cfg.locate()?;
        let p = self.probe(&cfg, &bin).await.map_err(unavailable)?;
        p.session
            .map(|info| info.choices(&cfg.agent))
            .map_err(|(_, e)| unavailable(e))
    }

    fn cached_models(&self) -> Vec<ModelChoice> {
        self.last_models
            .lock()
            .as_ref()
            .map(|(_, m)| m.clone())
            .unwrap_or_default()
    }

    fn model_label(&self, model: &str) -> String {
        let want = format!("{}/{model}", self.agent.id);
        self.last_models
            .lock()
            .as_ref()
            .and_then(|(_, m)| m.iter().find(|c| c.model_ref == want))
            .map_or_else(|| model.to_owned(), |c| c.label.clone())
    }

    async fn run_turn(
        &self,
        req: TurnRequest,
        cx: TurnContext,
    ) -> Result<TurnResult, ProviderError> {
        CAPS.check(&req, self.label())?;
        let cfg = self.cfg();
        let a = &cfg.agent;
        let unavailable = |e: String| ProviderError::new(ErrorKind::Unavailable, e);
        let bin = cfg.locate()?;
        let policy = turn::Policy::new(&req, cx.permissions.is_some());
        let mut launch = launch::Launch::new(
            a,
            &bin,
            &cfg.cache_dir(),
            cfg.scrub(&req.env_scrub),
            &policy,
            &req.model,
        )
        .map_err(unavailable)?;
        launch.client = cfg.client.clone();
        turn::run(a, &launch, policy, cfg.idle_timeout, req, cx).await
    }

    /// Handles are stored as `<agent id>:<ACP session id>`.
    fn resume_handle_fits(&self, handle: &str) -> bool {
        let h = handle.trim();
        h.is_empty()
            || h.strip_prefix(self.agent.id.as_str())
                .is_some_and(|rest| rest.starts_with(':'))
    }

    fn display_tool(&self, name: &str, input: &str) -> ToolDisplay {
        turn::display(name, input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup() {
        assert_eq!(
            builtin_agent("antigravity").map(|a| a.bin),
            Some("agy".into())
        );
        assert_eq!(
            builtin_agent("grok").map(|a| a.args),
            Some(vec!["agent".into(), "--no-leader".into(), "stdio".into()])
        );
        assert!(builtin_agent("codex").is_none());
        let mut ids: Vec<_> = builtin_agents().into_iter().map(|a| a.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), builtin_agents().len());
    }

    #[tokio::test]
    async fn reconfigure_keeps_the_identity() {
        let agent = builtin_agent("opencode").unwrap();
        let p = AcpProvider::new(AcpConfig {
            agent: agent.clone(),
            ..Default::default()
        });
        p.reconfigure(AcpConfig {
            agent: AcpAgent {
                id: "other".into(),
                login_hint: "oc login".into(),
                ..agent
            },
            bin: Some("/no/such/opencode".into()),
            ..Default::default()
        });
        assert_eq!((p.id(), p.label()), ("opencode", "OpenCode"));
        let st = p.status().await;
        assert_eq!(st.problem, Some(Problem::NotInstalled));
        assert_eq!(st.login_hint, "oc login");
    }
}
