//! Status and model probes for Codex: throwaway app-servers, so a bad key
//! or missing binary never wedges a turn.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use saddler_core::error::classify;
use saddler_core::{ErrorKind, Problem, ProviderError, ProviderStatus, TurnResult};
use tokio_util::sync::CancellationToken;

use crate::ClientInfo;
use crate::codex::LOGIN_HINT;
use crate::codex::client::Client;
use crate::codex::rpc::Ctx;
use crate::codex::server::{NO_LOGIN, Server, ServerConfig};
use crate::codex::types::{Model, format_plan};

/// How long an account or model probe may run.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

/// Where probes run: the provider's `CODEX_HOME` and a scratch cwd.
#[derive(Debug, Clone, Default)]
pub struct ProbeEnv {
    /// The provider's `CODEX_HOME`.
    pub home: PathBuf,
    /// The probe's working directory.
    pub cwd: PathBuf,
    /// Extra environment for the probe.
    pub env: BTreeMap<String, String>,
    /// Environment variables the probe must not inherit.
    pub env_scrub: Vec<String>,
    /// Copied into `home` when no API key is used.
    pub seed_auth_from: Option<PathBuf>,
    /// Sent in the handshake.
    pub client: ClientInfo,
}

/// A successful account probe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Probe {
    /// How the account is signed in ([`login_method`]).
    pub login_method: String,
    /// The account email, when signed in with ChatGPT.
    pub email: String,
    /// The ChatGPT plan label.
    pub plan: String,
    /// `None` when `model/list` failed.
    pub models: Option<Vec<Model>>,
}

const NOT_AUTHENTICATED: &str = "not authenticated";

/// What a failed probe's message is about.
fn problem(e: &str) -> Problem {
    let failure = classify(Some(&ProviderError::failed(e)), &TurnResult::default());
    let expired = matches!(failure.kind, ErrorKind::LoginExpired(_));
    if expired || e.contains(NOT_AUTHENTICATED) || e.contains(NO_LOGIN) {
        Problem::NotSignedIn
    } else {
        Problem::Other
    }
}

/// The human label of a Codex account type (`ChatGPT account`, `API key`).
pub fn login_method(account_type: &str, has_api_key: bool) -> String {
    match account_type.trim().to_lowercase().as_str() {
        "chatgpt" | "chat_gpt" | "openai" => return "ChatGPT account".into(),
        "apikey" | "api_key" | "api" => return "API key".into(),
        _ => {}
    }
    if has_api_key {
        "API key".into()
    } else if !account_type.is_empty() {
        account_type.into()
    } else {
        "ChatGPT account".into()
    }
}

/// Starts a probe app-server; an empty `api_key` uses the ChatGPT login.
async fn start(env: &ProbeEnv, bin: &str, api_key: &str, ctx: &Ctx) -> Result<Server, String> {
    let api_key = api_key.trim();
    let cfg = ServerConfig {
        bin: bin.into(),
        home: env.home.clone(),
        cwd: env.cwd.clone(),
        env: env.env.clone(),
        api_key: api_key.into(),
        config_overrides: vec![r#"approval_policy="never""#.into()],
        seed_auth_from: if api_key.is_empty() {
            env.seed_auth_from.clone()
        } else {
            None
        },
        env_scrub: env.env_scrub.clone(),
        client: env.client.clone(),
    };
    Server::start(&cfg, ctx).await
}

/// Reads the account (and models) through a throwaway app-server.
pub async fn probe(env: &ProbeEnv, bin: &str, api_key: &str) -> Result<Probe, String> {
    let ctx = Ctx::new(CancellationToken::new()).with_timeout(PROBE_TIMEOUT);
    let srv = start(env, bin, api_key, &ctx).await?;
    let out = async {
        let client = Client::new(srv.conn().clone());
        let acct = client
            .account_read(&ctx, false)
            .await
            .map_err(|e| format!("account/read: {e}"))?;
        let Some(account) = acct.account else {
            return Err(format!(
                "{NOT_AUTHENTICATED}: run `{LOGIN_HINT}` or set an API key"
            ));
        };
        let models = client.model_list(&ctx, 50).await.ok();
        Ok(Probe {
            login_method: login_method(&account.typ, !api_key.trim().is_empty()),
            email: account.email.trim().to_owned(),
            plan: format_plan(&account.plan_type),
            models,
        })
    }
    .await;
    srv.close().await;
    out
}

/// Has a throwaway app-server refresh the ChatGPT login in `env.home`; the
/// refreshed `auth.json` syncs back to `seed_auth_from` on exit.
pub async fn refresh(env: &ProbeEnv, bin: &str) -> Result<(), String> {
    let ctx = Ctx::new(CancellationToken::new()).with_timeout(PROBE_TIMEOUT);
    let srv = start(env, bin, "", &ctx).await?;
    let out = Client::new(srv.conn().clone())
        .account_read(&ctx, true)
        .await;
    srv.close().await;
    out.map(drop).map_err(|e| format!("account/read: {e}"))
}

/// The status card for the located binary (or why it was not found), plus
/// the models the probe listed.
pub async fn status(
    bin: Result<String, String>,
    api_key: &str,
    env: &ProbeEnv,
) -> (ProviderStatus, Option<Vec<Model>>) {
    let mut out = ProviderStatus {
        login_hint: LOGIN_HINT.into(),
        ..Default::default()
    };
    let bin = match bin {
        Ok(bin) => bin,
        Err(e) => {
            out.error = e;
            out.problem = Some(Problem::NotInstalled);
            return (out, None);
        }
    };
    out.installed = true;
    out.path = bin.clone();
    match probe(env, &bin, api_key).await {
        Ok(p) => {
            fill(&mut out, &p);
            (out, p.models)
        }
        Err(e) => {
            out.problem = Some(problem(&e));
            out.error = e;
            (out, None)
        }
    }
}

fn fill(out: &mut ProviderStatus, p: &Probe) {
    out.authenticated = true;
    out.login_hint.clear();
    out.login_method = p.login_method.clone();
    out.email = p.email.clone();
    out.account = p.email.clone();
    out.plan = p.plan.clone();
}

/// The live `model/list` for the picker.
pub async fn list_models(bin: &str, api_key: &str, env: &ProbeEnv) -> Result<Vec<Model>, String> {
    let ctx = Ctx::new(CancellationToken::new()).with_timeout(PROBE_TIMEOUT);
    let srv = start(env, bin, api_key, &ctx).await?;
    let models = Client::new(srv.conn().clone())
        .model_list(&ctx, 50)
        .await
        .map_err(|e| e.to_string());
    srv.close().await;
    models
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_methods() {
        assert_eq!(login_method("chatgpt", false), "ChatGPT account");
        assert_eq!(login_method("apiKey", false), "API key");
        assert_eq!(login_method("", true), "API key");
        assert_eq!(login_method("enterprise_sso", false), "enterprise_sso");
        assert_eq!(login_method("", false), "ChatGPT account");
    }

    #[tokio::test]
    async fn status_without_binary() {
        let (st, models) = status(
            Err("codex binary not found".into()),
            "",
            &ProbeEnv::default(),
        )
        .await;
        assert!(!st.installed && !st.authenticated && models.is_none());
        assert_eq!(st.error, "codex binary not found");
        assert_eq!(st.login_hint, "codex login");
        assert_eq!(st.problem, Some(Problem::NotInstalled));
    }

    #[test]
    fn probe_failures_are_typed() {
        for (e, want) in [
            ("not authenticated: run `codex login`", Problem::NotSignedIn),
            (
                "codex ChatGPT auth: run `codex login` or set an API key (x not found)",
                Problem::NotSignedIn,
            ),
            (
                "account/read: Failed to refresh token: 401",
                Problem::NotSignedIn,
            ),
            ("codex initialize: timed out", Problem::Other),
        ] {
            assert_eq!(problem(e), want, "{e}");
        }
    }
}
