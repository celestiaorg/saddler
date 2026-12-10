//! OpenAI-compatible provider over `/v1/responses` or
//! `/v1/chat/completions` ([`CompatibleApi`]): saddler runs the agent loop,
//! the app's tools run in-process through `TurnContext::tools`, and history
//! is rebuilt from `TurnContext::history` every turn.
//!
//! [`CompatibleHarness::with_chatgpt`] switches to the ChatGPT Codex route
//! (`{base_url}/responses`, stateless streaming, per-request OAuth from an
//! [`Authorize`]); the app owns sign-in and the account.

mod catalog;
mod chat;
mod chatgpt;
mod client;
mod config;
mod flags;
mod harness;
mod history;
mod sse;
mod types;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use saddler_core::{
    Availability, Flags, HistoryMode, McpTransports, ModelChoice, PermissionRoute, Provider,
    ProviderCaps, ProviderError, ProviderStatus, SteerSupport, ToolDisplay, ToolTransport,
    TurnContext, TurnRequest, TurnResult,
};

#[cfg(test)]
use catalog::compatible_catalog_models;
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

/// One endpoint, registered under its own slug. Rebuild it to change the
/// config.
pub struct CompatibleHarness {
    label: String,
    cfg: CompatibleConfig,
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
            http: client::default_http(),
            cfg,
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
    /// so it can refresh tokens and pin the account for the whole turn.
    #[must_use]
    pub fn with_chatgpt(mut self, auth: Arc<dyn Authorize>) -> Self {
        self.chatgpt = Some(auth);
        self
    }

    /// The endpoint config.
    pub fn config(&self) -> &CompatibleProvider {
        &self.cfg.provider
    }

    fn client(&self) -> Client {
        self.client_for(&self.cfg.provider)
    }

    fn client_for(&self, p: &CompatibleProvider) -> Client {
        let c = Client::new(p).with_http(self.http.clone());
        match &self.chatgpt {
            Some(auth) => c.with_chatgpt(Arc::clone(auth)),
            None => c,
        }
    }

    /// The config with its models, or the last server list when it has
    /// none.
    fn effective(&self) -> CompatibleProvider {
        let mut p = self.cfg.provider.clone();
        if p.models.is_empty() {
            p.models = self.listed.lock().clone();
        }
        p
    }

    /// The configured models, else a fresh `/v1/models` list (kept for
    /// [`Provider::cached_models`]).
    async fn fetch_models(&self, c: &Client) -> Result<Vec<CompatibleModel>, String> {
        if !self.cfg.provider.models.is_empty() {
            return Ok(self.cfg.provider.models.clone());
        }
        let models = c.list_models().await.map_err(|e| e.to_string())?;
        *self.listed.lock() = models.clone();
        Ok(models)
    }
}

#[async_trait::async_trait]
impl Provider for CompatibleHarness {
    fn id(&self) -> &str {
        &self.cfg.provider.id
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn caps(&self) -> &ProviderCaps {
        &HARNESS_CAPS
    }

    fn availability(&self) -> Availability {
        if self.cfg.provider.configured() {
            return Availability::Ready;
        }
        Availability::Unavailable(format!(
            "{} is not configured: it needs a base URL",
            self.label
        ))
    }

    /// Pings the selected API with the first model (the server's first when
    /// the config lists none): `authenticated` when the endpoint answers
    /// like that API.
    async fn status(&self) -> ProviderStatus {
        let p = &self.cfg.provider;
        let mut st = ProviderStatus {
            installed: p.configured(),
            provider: self.label.clone(),
            ..Default::default()
        };
        let np = match normalize_compatible_provider(p.clone(), &HashSet::new()) {
            Ok(np) => np,
            Err(e) => {
                st.error = e.to_string();
                return st;
            }
        };
        let c = self.client_for(&np);
        let check = async {
            let models = self.fetch_models(&c).await?;
            st.model_count = i64::try_from(models.len()).unwrap_or(0);
            let model = models.first().map(|m| m.id.clone()).unwrap_or_default();
            c.ping(&model).await.map_err(|e| e.to_string())
        };
        match tokio::time::timeout(TEST_TIMEOUT, check).await {
            Err(_) => st.error = format!("Post {:?}: context deadline exceeded", c.endpoint()),
            Ok(Err(e)) => st.error = e,
            Ok(Ok(())) => st.authenticated = true,
        }
        st
    }

    /// The configured models, else the server's `/v1/models` list.
    async fn models(&self) -> Result<Vec<ModelChoice>, ProviderError> {
        self.fetch_models(&self.client())
            .await
            .map_err(ProviderError::failed)?;
        Ok(self.cached_models())
    }

    fn cached_models(&self) -> Vec<ModelChoice> {
        catalog::compatible_catalog_models(&self.effective())
    }

    fn context_window(&self, model: &str, _flags: &Flags) -> i64 {
        self.effective()
            .model_by_id(model)
            .map_or(0, |m| m.context_window)
    }

    fn model_label(&self, model: &str) -> String {
        match self.effective().model_by_id(model) {
            Some(m) if !m.label.is_empty() => m.label.clone(),
            _ => model.to_owned(),
        }
    }

    async fn run_turn(
        &self,
        req: TurnRequest,
        cx: TurnContext,
    ) -> Result<TurnResult, ProviderError> {
        harness::Harness {
            provider: &self.effective(),
            client: &self.client(),
            data_root: cx.history.as_ref().and_then(|h| h.image_root()),
            omit_environment: self.cfg.omit_environment,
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
mod tests;
