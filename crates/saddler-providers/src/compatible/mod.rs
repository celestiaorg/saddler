//! OpenAI-compatible provider over `/v1/responses` or
//! `/v1/chat/completions` ([`CompatibleApi`]): saddler runs the agent loop,
//! the app's tools run in-process through `TurnContext::tools`, and history
//! is rebuilt from `TurnContext::history` every turn.
//!
//! [`CompatibleHarness::with_chatgpt`] switches to the ChatGPT Codex route
//! (`{base_url}/responses`, stateless streaming, per-request OAuth from an
//! [`Authorize`]). `chatgpt::ChatGptLogin` (feature `chatgpt`) also brings the
//! sign-in; with another authorizer the app owns it and the account.

mod catalog;
mod chat;
mod chatgpt;
mod client;
mod config;
mod flags;
mod harness;
mod history;
#[cfg(feature = "remote-auth")]
mod remote_auth;
mod sse;
mod types;
#[cfg(feature = "usage")]
mod usage;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use saddler_core::{
    Availability, Flags, HistoryMode, McpTransports, ModelChoice, PermissionRoute, Problem,
    Provider, ProviderCaps, ProviderError, ProviderStatus, ReadOnlySupport, SteerSupport,
    ToolDisplay, ToolTransport, TurnContext, TurnRequest, TurnResult,
};
#[cfg(feature = "chatgpt")]
use saddler_core::{ErrorKind, PendingLogin};

#[cfg(test)]
use catalog::compatible_catalog_models;
#[cfg(feature = "chatgpt")]
pub(crate) use client::err_chain;
pub use client::{Authorize, Client, ClientError};
pub use config::{
    CompatibleApi, CompatibleError, CompatibleFlagDim, CompatibleFlagOption, CompatibleModel,
    CompatibleProvider, compatible_flag_preset, normalize_compatible_provider,
    valid_compatible_wire, validate_compatible_providers,
};
#[cfg(test)]
use harness::{
    HARNESS_PARALLEL_LIMIT, responses_fresh_input, terminal_response_error, tool_allowed_on_turn,
};
#[cfg(feature = "remote-auth")]
pub use remote_auth::stand_in_key;
#[cfg(feature = "usage")]
pub use usage::chatgpt_usage_probe;

const TEST_TIMEOUT: Duration = Duration::from_secs(20);

/// The harness: in-process tools, live steers between rounds, history from
/// the app's transcript. The app's [`saddler_core::ToolHost`] does its own
/// permission checks.
const HARNESS_CAPS: ProviderCaps = ProviderCaps {
    permission: PermissionRoute::None,
    steer: SteerSupport::Live,
    history: HistoryMode::App,
    tool_transport: ToolTransport::InProcess,
    native_fork: false,
    images: true,
    can_disable_tools: true,
    max_turns: true,
    partials: true,
    user_mcp: McpTransports {
        http: false,
        stdio: false,
    },
    structured_output: true,
    mcp_call_hold: None,
    read_only: ReadOnlySupport::Tools,
    ..ProviderCaps::BASELINE
};

/// [`CompatibleHarness::with_chatgpt`] on a `ChatGptLogin`.
#[cfg(feature = "chatgpt")]
const CHATGPT_LOGIN_CAPS: ProviderCaps = ProviderCaps {
    browser_login: true,
    ..HARNESS_CAPS
};

/// One compatible provider's setup.
#[derive(Debug, Clone, Default)]
pub struct CompatibleConfig {
    /// The endpoint.
    pub provider: CompatibleProvider,
    /// Leaves out the built-in environment block (working directory,
    /// platform, date) and the cwd's `AGENTS.md`/`CLAUDE.md`, for apps whose
    /// `system_prompt` or `append_system_prompt` describes the environment
    /// instead. Off by default.
    pub omit_environment: bool,
}

/// One endpoint, registered under its own slug.
pub struct CompatibleHarness {
    id: String,
    label: String,
    cfg: RwLock<Arc<CompatibleConfig>>,
    http: reqwest::Client,
    /// The last good `/v1/models` list, used when the config lists none.
    listed: Mutex<Vec<CompatibleModel>>,
    chatgpt: Option<Arc<dyn Authorize>>,
}

impl CompatibleHarness {
    /// A provider for `cfg`. Makes no request until a turn, probe or model
    /// list.
    pub fn new(cfg: CompatibleConfig) -> Self {
        let p = &cfg.provider;
        Self {
            label: if p.name.trim().is_empty() {
                p.id.clone()
            } else {
                p.name.clone()
            },
            id: p.id.clone(),
            http: client::default_http(),
            cfg: RwLock::new(Arc::new(cfg)),
            listed: Mutex::default(),
            chatgpt: None,
        }
    }

    /// Uses `http` for every request (tests, shared pools).
    #[must_use]
    pub fn with_http(mut self, http: reqwest::Client) -> Self {
        self.http = http;
        self
    }

    /// Speaks the ChatGPT Codex route: `POST {base_url}/responses` with
    /// the stateless streaming body (`store: false`, encrypted reasoning
    /// requested and replayed between tool rounds), whatever
    /// [`CompatibleProvider::api`] says. `auth` runs before every request,
    /// so it can refresh tokens and pin the account for the whole turn. A
    /// `ChatGptLogin` also gives the provider its browser sign-in.
    #[must_use]
    pub fn with_chatgpt(mut self, auth: Arc<dyn Authorize>) -> Self {
        self.chatgpt = Some(auth);
        self
    }

    /// Replaces the config: running turns keep the old one, everything
    /// started from now on uses `cfg`. The listed models are kept while the
    /// base URL stays the same. The id and label stay as built.
    pub fn reconfigure(&self, mut cfg: CompatibleConfig) {
        cfg.provider.id.clone_from(&self.id);
        let mut cur = self.cfg.write();
        if cur.provider.base_url != cfg.provider.base_url {
            self.listed.lock().clear();
        }
        *cur = Arc::new(cfg);
    }

    /// The endpoint's key and extra headers, for a harness that runs in a
    /// sandbox behind the app's proxy. It runs in the app's own process there,
    /// so there are no stand-in files: give it [`stand_in_key`] as `api_key`
    /// and no `extra_headers`. Only an `https` endpoint on the default port
    /// has routes, and none on the ChatGPT route
    /// ([`CompatibleHarness::with_chatgpt`]).
    #[cfg(feature = "remote-auth")]
    pub fn remote_auth(self: &Arc<Self>) -> Arc<dyn crate::remote_auth::RemoteAuth> {
        Arc::new(remote_auth::Login(Arc::clone(self)))
    }

    fn cfg(&self) -> Arc<CompatibleConfig> {
        self.cfg.read().clone()
    }

    /// The endpoint config.
    pub fn config(&self) -> CompatibleProvider {
        self.cfg().provider.clone()
    }

    /// The status `draft` would have (a base URL or key the user is typing),
    /// without saving it or the models it lists.
    pub async fn test_credentials(&self, draft: &CompatibleProvider) -> ProviderStatus {
        self.probe(draft).await.0
    }

    /// Pings the selected API with the first model (the server's first when
    /// `p` lists none), or on the ChatGPT route only checks the sign-in; also
    /// returns the models the server listed.
    async fn probe(&self, p: &CompatibleProvider) -> (ProviderStatus, Vec<CompatibleModel>) {
        let mut st = ProviderStatus {
            installed: p.configured(),
            provider: self.label.clone(),
            ..Default::default()
        };
        let mut listed = Vec::new();
        let np = match normalize_compatible_provider(p.clone(), &HashSet::new()) {
            Ok(np) => np,
            Err(e) => {
                st.error = e.to_string();
                st.problem = Some(Problem::NotConfigured);
                return (st, listed);
            }
        };
        let c = self.client_for(&np);
        let check = async {
            if p.models.is_empty() {
                listed = c.list_models().await?;
            }
            let models = if p.models.is_empty() {
                &listed
            } else {
                &p.models
            };
            st.model_count = i64::try_from(models.len()).unwrap_or(0);
            if self.chatgpt.is_some() {
                return c.headers().await.map(drop);
            }
            let model = models.first().map(|m| m.id.clone()).unwrap_or_default();
            c.ping(&model).await
        };
        let failed = match tokio::time::timeout(TEST_TIMEOUT, check).await {
            Err(_) => Some((
                Problem::Other,
                format!("Post {:?}: context deadline exceeded", c.endpoint()),
            )),
            Ok(Err(e @ ClientError::Unauthorized(_))) => {
                Some((Problem::NotSignedIn, e.to_string()))
            }
            Ok(Err(e)) => Some((Problem::Other, e.to_string())),
            Ok(Ok(())) => None,
        };
        st.authenticated = failed.is_none();
        if let Some((problem, e)) = failed {
            st.problem = Some(problem);
            st.error = e;
        }
        (st, listed)
    }

    /// The sign-in the app reaches through [`Provider::start_login`].
    #[cfg(feature = "chatgpt")]
    fn login(&self) -> Result<&crate::chatgpt::ChatGptLogin, ProviderError> {
        self.chatgpt
            .as_ref()
            .and_then(|a| a.login())
            .ok_or_else(|| {
                ProviderError::new(
                    ErrorKind::Unavailable,
                    format!(
                        "{} does not support browser sign-in from the app",
                        self.label
                    ),
                )
            })
    }

    fn client_for(&self, p: &CompatibleProvider) -> Client {
        let c = Client::new(p).with_http(self.http.clone());
        match &self.chatgpt {
            Some(auth) => c.with_chatgpt(auth.for_turn().unwrap_or_else(|| Arc::clone(auth))),
            None => c,
        }
    }

    /// `cfg`'s endpoint with its models, or the last server list when it has
    /// none.
    fn effective(&self, cfg: &CompatibleConfig) -> CompatibleProvider {
        let mut p = cfg.provider.clone();
        if p.models.is_empty() {
            p.models = self.listed.lock().clone();
        }
        p
    }

    /// The configured models, else a fresh `/v1/models` list (kept for
    /// [`Provider::cached_models`]).
    async fn fetch_models(&self) -> Result<(), ClientError> {
        let p = self.config();
        if p.models.is_empty() {
            let listed = self.client_for(&p).list_models().await?;
            self.remember(&p, listed);
        }
        Ok(())
    }

    /// Keeps the models `p` listed, unless the endpoint changed meanwhile.
    fn remember(&self, p: &CompatibleProvider, listed: Vec<CompatibleModel>) {
        let cur = self.cfg.read();
        if !listed.is_empty() && cur.provider.base_url == p.base_url {
            *self.listed.lock() = listed;
        }
    }
}

#[async_trait::async_trait]
impl Provider for CompatibleHarness {
    fn id(&self) -> &str {
        &self.id
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn caps(&self) -> &ProviderCaps {
        #[cfg(feature = "chatgpt")]
        if self.login().is_ok() {
            return &CHATGPT_LOGIN_CAPS;
        }
        &HARNESS_CAPS
    }

    #[cfg(feature = "chatgpt")]
    async fn start_login(&self) -> Result<PendingLogin, ProviderError> {
        let l = self.login()?.start_login(None).await?;
        Ok(PendingLogin {
            login_id: l.login_id,
            auth_url: l.auth_url,
        })
    }

    #[cfg(feature = "chatgpt")]
    async fn wait_login(&self, login_id: &str) -> Result<ProviderStatus, ProviderError> {
        self.login()?.wait_login(login_id).await?;
        Ok(self.status().await)
    }

    #[cfg(feature = "chatgpt")]
    async fn cancel_login(&self, login_id: &str) {
        if let Ok(l) = self.login() {
            l.cancel_login(login_id).await;
        }
    }

    fn availability(&self) -> Availability {
        if self.cfg().provider.configured() {
            return Availability::Ready;
        }
        Availability::Unavailable(format!(
            "{} is not configured: it needs a base URL",
            self.label
        ))
    }

    /// Pings the selected API with the first model (the server's first when
    /// the config lists none): `authenticated` when the endpoint answers
    /// like that API. The ChatGPT route is not pinged: `authenticated` when
    /// the account is signed in.
    async fn status(&self) -> ProviderStatus {
        let p = self.config();
        let (st, listed) = self.probe(&p).await;
        self.remember(&p, listed);
        st
    }

    /// The configured models, else the server's `/v1/models` list.
    async fn models(&self) -> Result<Vec<ModelChoice>, ProviderError> {
        self.fetch_models().await?;
        Ok(self.cached_models())
    }

    fn cached_models(&self) -> Vec<ModelChoice> {
        catalog::compatible_catalog_models(&self.effective(&self.cfg()))
    }

    fn context_window(&self, model: &str, _flags: &Flags) -> i64 {
        self.effective(&self.cfg())
            .model_by_id(model)
            .map_or(0, |m| m.context_window)
    }

    fn model_label(&self, model: &str) -> String {
        match self.effective(&self.cfg()).model_by_id(model) {
            Some(m) if !m.label.is_empty() => m.label.clone(),
            _ => model.to_owned(),
        }
    }

    async fn run_turn(
        &self,
        req: TurnRequest,
        cx: TurnContext,
    ) -> Result<TurnResult, ProviderError> {
        let cfg = self.cfg();
        harness::Harness {
            provider: &self.effective(&cfg),
            client: &self.client_for(&cfg.provider),
            data_root: cx.history.as_ref().and_then(|h| h.image_root()),
            omit_environment: cfg.omit_environment,
        }
        .run(req, cx)
        .await
    }

    /// History lives in the app's store, so any stored handle (a previous
    /// provider's session id) is foreign.
    fn resume_handle_fits(&self, handle: &str) -> bool {
        handle.trim().is_empty()
    }

    fn display_tool(&self, name: &str, input: &str) -> ToolDisplay {
        ToolDisplay {
            name: crate::display::canonical_claude_tool(name).to_owned(),
            input: input.to_owned(),
        }
    }
}

#[cfg(test)]
mod chat_tests;
#[cfg(test)]
mod golden_tests;
#[cfg(test)]
pub(crate) mod tests;
