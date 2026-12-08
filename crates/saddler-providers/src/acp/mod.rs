//! Agent Client Protocol provider: one generic client for every ACP stdio
//! agent ([`builtin_agents`]: Antigravity `agy acp`, `opencode acp`, Grok
//! `grok agent stdio`, or any [`AcpAgent`] an app describes). The agent is
//! spawned per turn in `TurnRequest::cwd`, speaks ACP v1 JSON-RPC on stdio,
//! and keeps the conversation (`session/resume` or `session/load`).

mod agent;
mod launch;
mod rpc;
mod turn;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use saddler_core::{
    Availability, ErrorKind, HistoryMode, McpTransports, ModelChoice, PermissionMode,
    PermissionRoute, Provider, ProviderCaps, ProviderError, ProviderStatus, SteerSupport,
    ToolDisplay, ToolTransport, TurnContext, TurnRequest, TurnResult,
};

pub use turn::display;

/// How long `models()` reuses a probe, so picker refreshes do not spawn the
/// agent (and create a session) every time.
const MODELS_TTL: Duration = Duration::from_secs(5 * 60);

/// One ACP agent saddler knows how to launch. Apps extend
/// [`builtin_agents`] or describe their own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AcpAgent {
    /// The persisted provider slug (model refs are `<id>/<model>`).
    pub id: String,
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
    pub tool_block: AcpToolBlock,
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

pub const PROVIDER_ANTIGRAVITY: &str = "antigravity";
pub const PROVIDER_OPENCODE: &str = "opencode";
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
    pub agent: AcpAgent,
    /// The binary to run; `None` resolves `agent.bin` with [`find_binary`].
    pub bin: Option<PathBuf>,
    /// Where probes (`<dir>/acp-probe/<id>`) and launch homes
    /// (`<dir>/acp-home/<id>`) live; `None` uses `<tmp>/saddler`.
    pub cache_dir: Option<PathBuf>,
    /// Environment variables spawned agents must not inherit (secrets);
    /// turns add `TurnRequest::env_scrub`.
    pub env_scrub: Vec<String>,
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
};

/// Resolves a CLI on `PATH`, then the per-user install dirs GUI apps miss
/// (macOS GUI apps start with a minimal `PATH`).
pub fn find_binary(bin: &str) -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let path = std::env::var_os("PATH").unwrap_or_default();
    let extra = [
        ".local/bin",
        ".opencode/bin",
        ".grok/bin",
        ".claude/local",
        ".bun/bin",
        ".npm-global/bin",
        ".volta/bin",
        "bin",
    ];
    std::env::split_paths(&path)
        .chain(extra.iter().map(|d| home.join(d)))
        .chain(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from))
        .map(|d| d.join(bin))
        .find(|p| is_executable(p))
}

impl AcpProvider {
    pub fn new(cfg: AcpConfig) -> Self {
        Self {
            cfg,
            last_models: Mutex::default(),
        }
    }

    pub fn agent(&self) -> &AcpAgent {
        &self.cfg.agent
    }

    /// [`AcpConfig::bin`], else `agent.bin` via [`find_binary`].
    pub fn locate(&self) -> Result<PathBuf, String> {
        let a = &self.cfg.agent;
        if let Some(p) = &self.cfg.bin {
            return if is_executable(p) {
                Ok(p.clone())
            } else {
                Err(format!("{} is not an executable", p.display()))
            };
        }
        find_binary(&a.bin).ok_or_else(|| format!("{} not found: {}", a.bin, a.install_hint))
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
        let launch = launch::Launch::new(a, bin, &dir, self.scrub(&[]), PermissionMode::Ask)?;
        let p = agent::probe(a, &launch, &dir).await?;
        if let Ok(info) = &p.session {
            *self.last_models.lock() = Some((Instant::now(), info.choices(a)));
        }
        Ok(p)
    }
}

fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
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
        &CAPS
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
            Err(error) => return ProviderStatus { error, ..st },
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

    /// The probed list, reused for [`MODELS_TTL`].
    async fn models(&self) -> Result<Vec<ModelChoice>, ProviderError> {
        if let Some((at, m)) = self.last_models.lock().as_ref()
            && at.elapsed() < MODELS_TTL
        {
            return Ok(m.clone());
        }
        let unavailable = |e: String| ProviderError::new(ErrorKind::Unavailable, e);
        let bin = self.locate().map_err(unavailable)?;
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
        let a = &self.cfg.agent;
        let unavailable = |e: String| ProviderError::new(ErrorKind::Unavailable, e);
        let bin = self.locate().map_err(unavailable)?;
        let launch = launch::Launch::new(
            a,
            &bin,
            &self.cache_dir(),
            self.scrub(&req.env_scrub),
            req.permission_mode,
        )
        .map_err(unavailable)?;
        turn::run(a, &launch, req, cx).await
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
