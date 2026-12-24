//! The auth file, token refresh and ID-token verification.

use std::io::Write as _;
use std::sync::Arc;
use std::time::Duration;

use aws_lc_rs::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use reqwest::header::{CONTENT_TYPE, USER_AGENT};
use saddler_core::{ErrorKind, ProviderError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::login::Pending;
use super::{BASE_URL, ChatGptAccess, ChatGptAccount, ChatGptConfig, ChatGptStatus};
use crate::compatible::err_chain;
use crate::jwt;

/// Codex's public OAuth client, the one the ChatGPT Codex route accepts. Not
/// a secret.
pub(super) const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
/// The Codex release the model list is asked for.
// simplify: OpenAI may leave out models that need a newer Codex; bump it when
// one is missing from `ChatGptLogin::models`.
const CODEX_VERSION: &str = "0.163.0";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// One account in the auth file. No `Debug`: it holds tokens.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Credentials {
    #[serde(flatten)]
    pub account: ChatGptAccount,
    pub subject: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub client_id: String,
    #[serde(rename = "chatgptAccountId", skip_serializing_if = "String::is_empty")]
    pub workspace_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub access_token: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub refresh_token: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub id_token: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub scope: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct AuthFile {
    pub active: String,
    pub accounts: Vec<Credentials>,
}

impl AuthFile {
    pub fn account(&mut self, id: &str) -> Option<&mut Credentials> {
        self.accounts
            .iter_mut()
            .find(|a| a.account.id == id && a.client_id == CLIENT_ID)
    }

    pub fn signed_in(&mut self, id: &str) -> Option<&mut Credentials> {
        self.account(id)
            .filter(|a| !a.access_token.is_empty() && !a.workspace_id.is_empty())
    }
}

/// A token endpoint answer; what it left out is empty.
pub(super) struct Tokens {
    pub access: String,
    pub refresh: String,
    pub id: String,
    pub scope: String,
    pub expires_at: DateTime<Utc>,
}

pub(super) struct Auth {
    pub cfg: ChatGptConfig,
    pub http: reqwest::Client,
    pub models_url: String,
    /// Held while the auth file is changed, across a whole refresh.
    pub store: Mutex<()>,
    pub pending: Mutex<Option<Pending>>,
    pub closed: CancellationToken,
    /// The localhost ports OpenAI accepts callbacks on.
    pub callback_ports: Vec<u16>,
    /// Added to the polling interval the server asks for.
    pub poll_margin: Duration,
}

impl Auth {
    pub fn new(cfg: ChatGptConfig) -> Self {
        Self {
            cfg,
            http: crate::http::client(|b| b.timeout(REQUEST_TIMEOUT)),
            models_url: format!("{BASE_URL}/models?client_version={CODEX_VERSION}"),
            store: Mutex::default(),
            pending: Mutex::default(),
            closed: CancellationToken::new(),
            callback_ports: vec![1455, 1457],
            poll_margin: Duration::from_secs(3),
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.cfg.issuer)
    }

    pub fn read(&self) -> Result<AuthFile, ProviderError> {
        let path = self.cfg.auth_file.display();
        match std::fs::read(&self.cfg.auth_file) {
            // serde's own message can quote a token.
            Ok(raw) => serde_json::from_slice(&raw).map_err(|e| {
                ProviderError::failed(format!("read {path}: invalid JSON at line {}", e.line()))
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AuthFile::default()),
            Err(e) => Err(ProviderError::failed(format!("read {path}: {e}"))),
        }
    }

    /// Replaces the auth file atomically; `NamedTempFile` creates it 0600.
    pub fn write(&self, file: &AuthFile) -> Result<(), ProviderError> {
        let path = &self.cfg.auth_file;
        let dir = path.parent().unwrap_or(path);
        let write = || -> std::io::Result<()> {
            std::fs::create_dir_all(dir)?;
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            tmp.write_all(&serde_json::to_vec(file)?)?;
            tmp.as_file().sync_all()?;
            tmp.persist(path)?;
            Ok(())
        };
        write().map_err(|e| ProviderError::failed(format!("write {}: {e}", path.display())))
    }

    pub fn status(&self) -> Result<ChatGptStatus, ProviderError> {
        let mut file = self.read()?;
        let active = std::mem::take(&mut file.active);
        Ok(ChatGptStatus {
            account: file.signed_in(&active).map(|a| a.account.clone()),
            accounts: file
                .accounts
                .into_iter()
                .filter(|a| a.client_id == CLIENT_ID)
                .map(|a| a.account)
                .collect(),
        })
    }

    /// `account` (`None` = the signed-in one) with a current token. Runs as
    /// its own task: a cancelled turn drops its request, and must not take
    /// along a refresh token the server already rotated.
    pub async fn access(
        self: &Arc<Self>,
        account: Option<&str>,
        rejected: Option<&str>,
    ) -> Result<ChatGptAccess, ProviderError> {
        let me = Arc::clone(self);
        let account = account.map(str::to_owned);
        let rejected = rejected.map(str::to_owned);
        tokio::spawn(async move { me.refreshed(account, rejected).await })
            .await
            .map_err(|e| ProviderError::failed(e.to_string()))?
    }

    async fn refreshed(
        &self,
        account: Option<String>,
        rejected: Option<String>,
    ) -> Result<ChatGptAccess, ProviderError> {
        let _one = self.store.lock().await;
        if self.closed.is_cancelled() {
            return Err(ProviderError::failed("shutting down"));
        }
        let mut file = self.read()?;
        let id = account.unwrap_or_else(|| file.active.clone());
        let a = file
            .signed_in(&id)
            .ok_or_else(|| auth_error("Not signed in to ChatGPT"))?;
        let expired = Utc::now() + chrono::Duration::minutes(1) >= a.expires_at;
        let stale = expired || rejected.is_some_and(|t| t == a.access_token);
        if stale {
            if a.refresh_token.is_empty() {
                return Err(auth_error("The ChatGPT session expired. Sign in again"));
            }
            let t = self
                .exchange(&[
                    ("grant_type", "refresh_token"),
                    ("client_id", CLIENT_ID),
                    ("refresh_token", &a.refresh_token),
                ])
                .await?;
            // The old refresh token is spent, so no other request (like
            // fetching the signing keys) may come before the save. The ID
            // token's source is the token endpoint itself.
            if let Some(claims) = jwt::claims(&t.id) {
                let workspace = workspace(&claims);
                if claims["sub"] != a.subject.as_str()
                    || (!workspace.is_empty() && workspace != a.workspace_id)
                {
                    return Err(auth_error("The ChatGPT refresh returned another account"));
                }
                a.id_token = t.id;
            }
            a.access_token = t.access;
            if !t.refresh.is_empty() {
                a.refresh_token = t.refresh;
            }
            if !t.scope.is_empty() {
                a.scope = t.scope;
            }
            a.expires_at = t.expires_at;
        }
        let out = ChatGptAccess {
            account: a.account.clone(),
            workspace_id: a.workspace_id.clone(),
            access_token: a.access_token.clone(),
        };
        if stale {
            self.write(&file)?;
        }
        Ok(out)
    }

    pub async fn logout(&self) -> Result<(), ProviderError> {
        let _one = self.store.lock().await;
        let mut file = self.read()?;
        let active = std::mem::take(&mut file.active);
        if let Some(a) = file.account(&active) {
            a.access_token.clear();
            a.refresh_token.clear();
            a.id_token.clear();
            a.scope.clear();
            a.expires_at = DateTime::default();
        }
        self.write(&file)
    }

    pub async fn shutdown(&self) {
        self.closed.cancel();
        self.cancel_login(None).await;
        drop(self.store.lock().await);
    }

    /// Sends `req`; returns the status and body.
    pub async fn send(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<(u16, Vec<u8>), ProviderError> {
        let unreachable = |e| {
            ProviderError::new(
                ErrorKind::Transient,
                format!("could not reach OpenAI: {}", err_chain(&e)),
            )
        };
        let resp = req
            .header(USER_AGENT, &self.cfg.originator)
            .send()
            .await
            .map_err(unreachable)?;
        let status = resp.status().as_u16();
        let body = resp.bytes().await.map_err(unreachable)?;
        Ok((status, body.to_vec()))
    }

    /// The JSON of a success answer. Error bodies can hold credentials, so
    /// only their status is reported.
    pub async fn request(&self, req: reqwest::RequestBuilder) -> Result<Value, ProviderError> {
        match self.send(req).await? {
            (200..300, raw) => serde_json::from_slice(&raw)
                .map_err(|_| ProviderError::failed("OpenAI's answer is not JSON")),
            (status @ (400 | 401), _) => Err(auth_error(format!(
                "OpenAI rejected the ChatGPT session (HTTP {status}). Sign in again"
            ))),
            (status, _) => Err(ProviderError::new(
                match status {
                    429 | 500.. => ErrorKind::Transient,
                    _ => ErrorKind::Failed,
                },
                format!("OpenAI request failed (HTTP {status})"),
            )),
        }
    }

    /// POSTs a form to the token endpoint.
    pub async fn exchange(&self, form: &[(&str, &str)]) -> Result<Tokens, ProviderError> {
        let url = self.url("/oauth/token");
        let body = reqwest::Url::parse_with_params(&url, form)
            .map_err(|e| ProviderError::failed(format!("ChatGPT token URL: {e}")))?
            .query()
            .unwrap_or_default()
            .to_owned();
        let v = self
            .request(
                self.http
                    .post(url)
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(body),
            )
            .await?;
        let text = |k: &str| v[k].as_str().unwrap_or_default().to_owned();
        let kind = text("token_type");
        if text("access_token").is_empty()
            || !(kind.is_empty() || kind.eq_ignore_ascii_case("bearer"))
        {
            return Err(ProviderError::failed("OpenAI returned no access token"));
        }
        let seconds = v["expires_in"]
            .as_u64()
            .filter(|s| (1..1 << 32).contains(s))
            .unwrap_or(3600);
        Ok(Tokens {
            access: text("access_token"),
            refresh: text("refresh_token"),
            id: text("id_token"),
            scope: text("scope"),
            expires_at: Utc::now() + Duration::from_secs(seconds),
        })
    }

    /// The claims of an ID token signed by the issuer for this client.
    pub async fn verify_id_token(&self, token: &str) -> Result<Value, ProviderError> {
        let invalid = |what: &str| auth_error(format!("The ChatGPT ID token is invalid: {what}"));
        let [header, payload, signature] = token.split('.').collect::<Vec<_>>()[..] else {
            return Err(invalid("not a JWT"));
        };
        let (Some(head), Some(claims), Ok(signature)) = (
            jwt::part(token, 0),
            jwt::claims(token),
            URL_SAFE_NO_PAD.decode(signature),
        ) else {
            return Err(invalid("malformed"));
        };
        if head["alg"] != "RS256" {
            return Err(invalid("unsupported algorithm"));
        }
        let jwks = self
            .request(self.http.get(self.url("/.well-known/jwks.json")))
            .await?;
        // aws-lc refuses the leading zero octet some encoders add.
        let number = |v: &Value| -> Option<Vec<u8>> {
            let raw = URL_SAFE_NO_PAD.decode(v.as_str()?).ok()?;
            Some(raw.into_iter().skip_while(|b| *b == 0).collect())
        };
        let (n, e) = jwks["keys"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|k| k["kid"].is_string() && k["kid"] == head["kid"] && k["kty"] == "RSA")
            .and_then(|k| Some((number(&k["n"])?, number(&k["e"])?)))
            .ok_or_else(|| invalid("unknown signing key"))?;
        RsaPublicKeyComponents { n, e }
            .verify(
                &RSA_PKCS1_2048_8192_SHA256,
                format!("{header}.{payload}").as_bytes(),
                &signature,
            )
            .map_err(|_| invalid("wrong signature"))?;
        let aud = &claims["aud"];
        let ours = aud == CLIENT_ID
            || aud
                .as_array()
                .is_some_and(|all| all.iter().any(|a| a == CLIENT_ID));
        if !ours
            || claims["iss"] != self.cfg.issuer.as_str()
            || claims["sub"].as_str().is_none_or(str::is_empty)
            || claims["exp"].as_f64().unwrap_or(0.0) <= Utc::now().timestamp() as f64
        {
            return Err(invalid("wrong issuer, audience, subject or expiry"));
        }
        Ok(claims)
    }
}

/// The ChatGPT workspace a token's claims route to; empty when absent.
pub(super) fn workspace(claims: &Value) -> String {
    [
        &claims["chatgpt_account_id"],
        &claims["https://api.openai.com/auth"]["chatgpt_account_id"],
        &claims["organizations"][0]["id"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .find(|s| !s.is_empty())
    .unwrap_or_default()
    .to_owned()
}

pub(super) fn auth_error(message: impl Into<String>) -> ProviderError {
    ProviderError::new(ErrorKind::Auth, message)
}
