//! Agent Client Protocol provider: one generic client for every ACP stdio
//! agent ([`builtin_agents`]: Antigravity `agy acp`, `opencode acp`, Grok
//! `grok agent stdio`, or any [`AcpAgent`] an app describes). The agent is
//! spawned per turn in `TurnRequest::cwd`, speaks ACP v1 JSON-RPC on stdio,
//! and keeps the conversation (`session/resume` or `session/load`).
//! `TurnRequest::ephemeral` deletes the session the turn opened, as
//! [`AcpAgent::ephemeral`] says.

mod agent;
mod launch;
mod rpc;
mod turn;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use saddler_core::{
    Availability, ErrorKind, HistoryMode, McpTransports, ModelChoice, PermissionMode,
    PermissionRoute, Provider, ProviderCaps, ProviderError, ProviderStatus, SteerSupport,
    ToolDisplay, ToolTransport, TurnContext, TurnRequest, TurnResult,
};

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
    /// The command that signs in (`opencode auth login`).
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

/// How an agent's [`AcpAgent::blocked_tools`] are switched off. Nothing is
/// written into the working directory or the user's own agent config.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AcpToolBlock {
    /// The agent has no switch; blocked tools stay available.
    #[default]
    None,
    /// Inline `OPENCODE_CONFIG_CONTENT` permission denies, which remove the
    /// tools from the model.
    OpenCodeConfig,
    /// A saddler-owned `--gemini-dir` whose `PreToolUse` hook denies the calls
    /// and names the tool to use instead. The tools stay declared to the
    /// model.
    GeminiDirHook,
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
        },
        AcpAgent {
            id: s(PROVIDER_GROK),
            label: s("Grok"),
            bin: s("grok"),
            args: vec![s("agent"), s("stdio")],
            install_hint: s("Install the Grok CLI (grok)"),
            login_hint: s("grok login"),
            blocked_tools: Vec::new(),
            tool_block: AcpToolBlock::None,
            // Grok also loads Claude and Cursor skills; the app picks the agent.
            env: vec![
                (s("GROK_CLAUDE_SKILLS_ENABLED"), s("0")),
                (s("GROK_CURSOR_SKILLS_ENABLED"), s("0")),
            ],
            ephemeral: AcpEphemeral::Request(s("_x.ai/session/delete")),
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
}

/// One ACP agent as a saddler provider.
pub struct AcpProvider {
    cfg: AcpConfig,
    /// The last good model probe and when it ran (offline fallback).
    last_models: Mutex<Option<(Instant, Vec<ModelChoice>)>>,
}

const CAPS: ProviderCaps = ProviderCaps {
    permission: PermissionRoute::Callback,
    steer: SteerSupport::None,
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
};

/// Agents whose limit on an MCP call is not known.
const SHORT_HOLD_CAPS: ProviderCaps = ProviderCaps {
    mcp_call_hold: Some(saddler_core::SHORT_CALL_HOLD),
    ..CAPS
};

use crate::discover::find_binary;

impl AcpProvider {
    /// A provider for `cfg`. Spawns nothing until a turn or probe runs.
    pub fn new(cfg: AcpConfig) -> Self {
        Self {
            cfg,
            last_models: Mutex::default(),
        }
    }

    /// The agent this provider runs.
    pub fn agent(&self) -> &AcpAgent {
        &self.cfg.agent
    }

    /// [`AcpConfig::bin`], else `agent.bin` via [`find_binary`].
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Unavailable`] when the binary is missing or not
    /// executable; the message carries the agent's install hint.
    pub fn locate(&self) -> Result<PathBuf, ProviderError> {
        let a = &self.cfg.agent;
        let found = match &self.cfg.bin {
            Some(p) if crate::discover::executable(p) => Ok(p.clone()),
            Some(p) => Err(format!("{} is not an executable", p.display())),
            None => find_binary(&a.bin)
                .ok_or_else(|| format!("{} not found: {}", a.bin, a.install_hint)),
        };
        found.map_err(|e| ProviderError::new(ErrorKind::Unavailable, e))
    }

    fn scrub(&self, extra: &[String]) -> Vec<String> {
        let mut v = self.cfg.env_scrub.clone();
        v.extend(extra.iter().cloned());
        v
    }

    fn cache_dir(&self) -> PathBuf {
        self.cfg
            .cache_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("saddler"))
    }

    async fn probe(&self, bin: &Path) -> Result<agent::Probe, String> {
        let dir = self.cache_dir();
        let a = &self.cfg.agent;
        let launch = launch::Launch::new(a, bin, &dir, self.scrub(&[]), PermissionMode::Ask, "")?;
        let p = agent::probe(a, &launch, &dir).await?;
        if let Ok(info) = &p.session {
            *self.last_models.lock() = Some((Instant::now(), info.choices(a)));
        }
        Ok(p)
    }
}

#[async_trait::async_trait]
impl Provider for AcpProvider {
    fn id(&self) -> &str {
        &self.cfg.agent.id
    }

    fn label(&self) -> &str {
        &self.cfg.agent.label
    }

    fn caps(&self) -> &ProviderCaps {
        match self.cfg.agent.tool_block {
            AcpToolBlock::OpenCodeConfig => &CAPS,
            _ => &SHORT_HOLD_CAPS,
        }
    }

    fn availability(&self) -> Availability {
        Availability::Ready
    }

    /// `installed`/`path` from [`AcpProvider::locate`], `version` from
    /// `agentInfo`, `authenticated` when a probe session opens, `model_count`
    /// from its models, `error` the install or sign-in reason.
    async fn status(&self) -> ProviderStatus {
        let mut st = ProviderStatus {
            login_hint: self.cfg.agent.login_hint.clone(),
            ..Default::default()
        };
        let bin = match self.locate() {
            Ok(b) => b,
            Err(e) => {
                return ProviderStatus {
                    error: e.message,
                    ..st
                };
            }
        };
        st.installed = true;
        st.path = bin.to_string_lossy().into_owned();
        match self.probe(&bin).await {
            Err(e) => st.error = e,
            Ok(p) => {
                st.version = p.version;
                match p.session {
                    Ok(info) => {
                        st.authenticated = true;
                        st.login_hint.clear();
                        st.model_count = i64::try_from(info.model_options().len()).unwrap_or(0);
                    }
                    Err(e) => st.error = e,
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
        let bin = self.locate()?;
        let p = self.probe(&bin).await.map_err(unavailable)?;
        p.session
            .map(|info| info.choices(&self.cfg.agent))
            .map_err(unavailable)
    }

    fn cached_models(&self) -> Vec<ModelChoice> {
        self.last_models
            .lock()
            .as_ref()
            .map(|(_, m)| m.clone())
            .unwrap_or_default()
    }

    fn model_label(&self, model: &str) -> String {
        let want = format!("{}/{model}", self.cfg.agent.id);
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
        let a = &self.cfg.agent;
        let unavailable = |e: String| ProviderError::new(ErrorKind::Unavailable, e);
        let bin = self.locate()?;
        let launch = launch::Launch::new(
            a,
            &bin,
            &self.cache_dir(),
            self.scrub(&req.env_scrub),
            req.permission_mode,
            &req.model,
        )
        .map_err(unavailable)?;
        turn::run(a, &launch, self.cfg.idle_timeout, req, cx).await
    }

    /// Handles are stored as `<agent id>:<ACP session id>`.
    fn resume_handle_fits(&self, handle: &str) -> bool {
        let h = handle.trim();
        h.is_empty()
            || h.strip_prefix(self.cfg.agent.id.as_str())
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
            Some(vec!["agent".into(), "stdio".into()])
        );
        assert!(builtin_agent("codex").is_none());
        let mut ids: Vec<_> = builtin_agents().into_iter().map(|a| a.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), builtin_agents().len());
    }
}
