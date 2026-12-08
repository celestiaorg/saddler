//! OpenAI-compatible `/v1/responses` provider: saddler runs the agent loop,
//! the app's tools run in-process through `TurnContext::tools`, and history
//! is rebuilt from `TurnContext::history` every turn.

pub mod catalog;
pub mod client;
pub mod config;
pub mod flags;
mod harness;
pub mod history;
pub mod sse;
pub mod types;

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use saddler_core::{
    Availability, Flags, HistoryMode, McpTransports, ModelChoice, PermissionRoute, Provider,
    ProviderCaps, ProviderError, ProviderStatus, SteerSupport, ToolDisplay, ToolTransport,
    TurnContext, TurnRequest, TurnResult,
};

pub use catalog::{compatible_catalog_models, compatible_flag_dims};
pub use client::{Client, ClientError};
pub use config::{
    CompatibleError, CompatibleFlagDim, CompatibleFlagOption, CompatibleModel, CompatibleProvider,
    compatible_flag_preset, normalize_compatible_provider, valid_compatible_wire,
    validate_compatible_providers,
};
pub use harness::{
    HARNESS_PARALLEL_LIMIT, responses_fresh_input, terminal_response_error, tool_allowed_on_turn,
};

const TEST_TIMEOUT: Duration = Duration::from_secs(20);

/// The harness: in-process tools, live steers between rounds, history from
/// the app's transcript. The app's [`saddler_core::ToolHost`] does its own
/// permission checks.
pub const HARNESS_CAPS: ProviderCaps = ProviderCaps {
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
    structured_output: false,
};

/// One compatible provider's setup.
#[derive(Debug, Clone, Default)]
pub struct CompatibleConfig {
    pub provider: CompatibleProvider,
    /// The root stored image paths (`ImagePayload::path`) resolve under when
    /// history is replayed; `None` drops stored images.
    pub data_dir: Option<PathBuf>,
}

/// One endpoint, registered under its own slug. Rebuild it to change the
/// config.
pub struct CompatibleHarness {
    label: String,
    cfg: CompatibleConfig,
    http: reqwest::Client,
}

impl CompatibleHarness {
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
        }
    }

    /// Uses `http` for every request (tests, shared pools).
    pub fn with_http(mut self, http: reqwest::Client) -> Self {
        self.http = http;
        self
    }

    pub fn config(&self) -> &CompatibleProvider {
        &self.cfg.provider
    }

    fn client(&self) -> Client {
        Client::new(&self.cfg.provider).with_http(self.http.clone())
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
            "{} is not configured: it needs a base URL and at least one model",
            self.label
        ))
    }

    /// Pings `/v1/responses` with the first model: `authenticated` when the
    /// endpoint answers like a Responses server.
    async fn status(&self) -> ProviderStatus {
        let p = &self.cfg.provider;
        let mut st = ProviderStatus {
            installed: p.configured(),
            provider: self.label.clone(),
            model_count: i64::try_from(p.models.len()).unwrap_or(0),
            ..Default::default()
        };
        let np = match normalize_compatible_provider(p.clone(), &HashSet::new()) {
            Ok(np) => np,
            Err(e) => {
                st.error = e.to_string();
                return st;
            }
        };
        let model = np.models.first().map(|m| m.id.clone()).unwrap_or_default();
        let c = Client::new(&np).with_http(self.http.clone());
        match tokio::time::timeout(TEST_TIMEOUT, c.ping(&model)).await {
            Err(_) => st.error = format!("Post {:?}: context deadline exceeded", c.endpoint()),
            Ok(Err(e)) => st.error = e,
            Ok(Ok(())) => st.authenticated = true,
        }
        st
    }

    async fn models(&self) -> Result<Vec<ModelChoice>, ProviderError> {
        Ok(compatible_catalog_models(&self.cfg.provider))
    }

    fn cached_models(&self) -> Vec<ModelChoice> {
        compatible_catalog_models(&self.cfg.provider)
    }

    fn context_window(&self, model: &str, _flags: &Flags) -> i64 {
        self.cfg
            .provider
            .model_by_id(model)
            .map_or(0, |m| m.context_window)
    }

    fn model_label(&self, model: &str) -> String {
        match self.cfg.provider.model_by_id(model) {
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
            provider: &self.cfg.provider,
            client: &self.client(),
            data_root: self.cfg.data_dir.clone(),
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
mod golden_tests;
#[cfg(test)]
mod tests;
