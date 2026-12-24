//! ChatGPT sign-in for the `compatible` provider's ChatGPT route: browser
//! (PKCE, localhost callback) and device-code flows, one auth file with
//! several accounts, and tokens refreshed as turns need them. No Codex
//! install or API key.
//!
//! ```no_run
//! use std::sync::Arc;
//!
//! use saddler_providers::chatgpt::{BASE_URL, ChatGptConfig, ChatGptLogin};
//! use saddler_providers::compatible::{
//!     CompatibleConfig, CompatibleHarness, CompatibleProvider,
//! };
//!
//! # async fn demo() -> Result<(), saddler_core::ProviderError> {
//! let login = Arc::new(ChatGptLogin::new(ChatGptConfig::new("auth/chatgpt.json")));
//! if login.status()?.account.is_none() {
//!     let pending = login.start_login(None).await?;
//!     println!("open {}", pending.auth_url);
//!     login.wait_login(&pending.login_id).await?;
//! }
//! let provider = CompatibleHarness::new(CompatibleConfig {
//!     provider: CompatibleProvider {
//!         id: "chatgpt".into(),
//!         base_url: BASE_URL.into(),
//!         ..Default::default()
//!     },
//!     ..Default::default()
//! })
//! .with_chatgpt(login);
//! # let _ = provider;
//! # Ok(())
//! # }
//! ```

mod auth;
mod login;
#[cfg(feature = "remote-auth")]
mod remote_auth;

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue, USER_AGENT};
use saddler_core::ProviderError;
use serde::{Deserialize, Serialize};

use crate::ClientInfo;
use crate::compatible::{Authorize, CompatibleModel};
use auth::Auth;

/// The ChatGPT Codex route, for
/// [`CompatibleProvider::base_url`](crate::compatible::CompatibleProvider::base_url).
pub const BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

/// Where the credentials live and how the app names itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatGptConfig {
    /// The JSON file holding every account's tokens, written with mode 0600.
    /// Use one [`ChatGptLogin`] per file: refresh tokens are single-use, and
    /// refreshes are serialized within a login only.
    pub auth_file: PathBuf,
    /// Sent to OpenAI as `originator` and `User-Agent`; a short machine
    /// name like [`ClientInfo::name`].
    pub originator: String,
    /// The OAuth server, for tests.
    pub issuer: String,
}

impl ChatGptConfig {
    /// `auth_file`, with [`ClientInfo::default`]'s name as the originator and
    /// OpenAI's OAuth server.
    pub fn new(auth_file: impl Into<PathBuf>) -> Self {
        Self {
            auth_file: auth_file.into(),
            originator: ClientInfo::default().name,
            issuer: "https://auth.openai.com".into(),
        }
    }
}

/// A saved account.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatGptAccount {
    /// Identifies the user and workspace pair in the auth file.
    pub id: String,
    /// The account's email.
    pub email: String,
}

/// The accounts in the auth file. Never carries tokens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatGptStatus {
    /// The signed-in account; `None` when signed out.
    pub account: Option<ChatGptAccount>,
    /// Every saved account, signed out ones included.
    pub accounts: Vec<ChatGptAccount>,
}

/// A pending sign-in and the URL to open in the browser.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ChatGptSignIn {
    /// Pass to `wait_login` / `cancel_login`.
    pub login_id: String,
    /// The URL to open in the browser.
    pub auth_url: String,
    /// The one-time code to enter at `auth_url`; empty for a browser
    /// sign-in.
    pub user_code: String,
}

/// The signed-in account and a current access token.
#[derive(Clone, PartialEq, Eq)]
pub struct ChatGptAccess {
    /// The signed-in account.
    pub account: ChatGptAccount,
    /// The workspace requests go to (the `ChatGPT-Account-Id` header).
    pub workspace_id: String,
    /// The bearer token.
    pub access_token: String,
}

impl fmt::Debug for ChatGptAccess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatGptAccess")
            .field("account", &self.account)
            .field("workspace_id", &self.workspace_id)
            .finish_non_exhaustive()
    }
}

/// The ChatGPT login behind
/// [`CompatibleHarness::with_chatgpt`](crate::compatible::CompatibleHarness::with_chatgpt).
/// Each turn stays on the account it started with, whoever signs in
/// meanwhile.
pub struct ChatGptLogin {
    auth: Arc<Auth>,
}

impl ChatGptLogin {
    /// The login stored in `cfg.auth_file`. Reads and requests nothing yet.
    pub fn new(cfg: ChatGptConfig) -> Self {
        Self {
            auth: Arc::new(Auth::new(cfg)),
        }
    }

    /// The accounts in the auth file, without checking their tokens.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Failed`](saddler_core::ErrorKind::Failed) when the auth
    /// file cannot be read.
    pub fn status(&self) -> Result<ChatGptStatus, ProviderError> {
        self.auth.status()
    }

    /// The signed-in account with an access token, refreshed when it is
    /// about to expire. Pass a token OpenAI refused as `rejected` to refresh
    /// it early; when it was already replaced, the current one is returned.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Auth`](saddler_core::ErrorKind::Auth) when signed out or
    /// OpenAI refuses the refresh,
    /// [`ErrorKind::Transient`](saddler_core::ErrorKind::Transient) when it
    /// cannot be reached or answers 429 or 5xx,
    /// [`ErrorKind::Failed`](saddler_core::ErrorKind::Failed) on any other
    /// answer or when the auth file cannot be read or written.
    pub async fn access(&self, rejected: Option<&str>) -> Result<ChatGptAccess, ProviderError> {
        self.auth.access(None, rejected).await
    }

    /// The models the signed-in account may pick, in OpenAI's order, for
    /// [`CompatibleProvider::models`](crate::compatible::CompatibleProvider::models).
    /// Fetched on every call; hidden models are left out.
    ///
    /// # Errors
    ///
    /// Like [`ChatGptLogin::access`], and
    /// [`ErrorKind::Failed`](saddler_core::ErrorKind::Failed) when the answer
    /// is not a model list.
    pub async fn models(&self) -> Result<Vec<CompatibleModel>, ProviderError> {
        self.auth.models().await
    }

    /// Starts a browser sign-in, which times out after five minutes. `None`
    /// takes any account; a saved account's id accepts only that one.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Failed`](saddler_core::ErrorKind::Failed) when a sign-in
    /// is already pending, the account is unknown, the auth file cannot be
    /// read or no callback port (1455, 1457) is free.
    pub async fn start_login(
        &self,
        account_id: Option<&str>,
    ) -> Result<ChatGptSignIn, ProviderError> {
        self.auth.start_browser(account_id).await
    }

    /// Like [`ChatGptLogin::start_login`] without a localhost callback: the
    /// user enters [`ChatGptSignIn::user_code`] on any device, within
    /// fifteen minutes.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Failed`](saddler_core::ErrorKind::Failed) when a sign-in
    /// is already pending, the account is unknown, the auth file cannot be
    /// read or OpenAI's answer is unusable,
    /// [`ErrorKind::Transient`](saddler_core::ErrorKind::Transient) when it
    /// cannot be reached or answers 429 or 5xx,
    /// [`ErrorKind::Auth`](saddler_core::ErrorKind::Auth) when it refuses
    /// the request.
    pub async fn start_device_login(
        &self,
        account_id: Option<&str>,
    ) -> Result<ChatGptSignIn, ProviderError> {
        self.auth.start_device(account_id).await
    }

    /// Waits for the sign-in to finish, then reports
    /// [`ChatGptLogin::status`]. New turns use the new account.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Auth`](saddler_core::ErrorKind::Auth) when the sign-in is
    /// declined, expires, is cancelled, returns another account, OpenAI
    /// refuses a device-code poll or `login_id` is unknown,
    /// [`ErrorKind::Transient`](saddler_core::ErrorKind::Transient) when
    /// OpenAI cannot be reached or answers 429 or 5xx once the user has
    /// signed in; device-code polls continue through both,
    /// [`ErrorKind::Failed`](saddler_core::ErrorKind::Failed) when its answer
    /// is unusable or the auth file cannot be read or written.
    pub async fn wait_login(&self, login_id: &str) -> Result<ChatGptStatus, ProviderError> {
        self.auth.wait_login(login_id).await?;
        self.status()
    }

    /// Stops a pending sign-in; its callback port is free on return.
    pub async fn cancel_login(&self, login_id: &str) {
        self.auth.cancel_login(Some(login_id)).await;
    }

    /// Cancels a pending sign-in and deletes the signed-in account's tokens
    /// from the auth file. The account stays listed; OpenAI is not told.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Failed`](saddler_core::ErrorKind::Failed) when the auth
    /// file cannot be read or written.
    pub async fn logout(&self) -> Result<(), ProviderError> {
        self.auth.cancel_login(None).await;
        self.auth.logout().await
    }

    /// Cancels a pending sign-in, waits for a running refresh to be saved
    /// and refuses further sign-ins and tokens. Call it before the app
    /// exits.
    pub async fn shutdown(&self) {
        self.auth.shutdown().await;
    }
}

/// Authorizes requests as the signed-in account.
#[async_trait::async_trait]
impl Authorize for ChatGptLogin {
    async fn authorize(&self, headers: &mut HeaderMap) -> Result<(), ProviderError> {
        self.auth.authorize(headers, None, None).await.map(drop)
    }

    async fn reauthorize(&self, headers: &mut HeaderMap) -> Result<bool, ProviderError> {
        self.auth.reauthorize(headers, None).await
    }

    fn for_turn(&self) -> Option<Arc<dyn Authorize>> {
        Some(Arc::new(Turn {
            auth: Arc::clone(&self.auth),
            account: OnceLock::new(),
        }))
    }

    fn login(&self) -> Option<&ChatGptLogin> {
        Some(self)
    }
}

/// Authorizes one turn's requests as the account its first one used.
struct Turn {
    auth: Arc<Auth>,
    account: OnceLock<String>,
}

#[async_trait::async_trait]
impl Authorize for Turn {
    async fn authorize(&self, headers: &mut HeaderMap) -> Result<(), ProviderError> {
        let account = self.account.get().map(String::as_str);
        let id = self.auth.authorize(headers, account, None).await?;
        let _ = self.account.set(id);
        Ok(())
    }

    async fn reauthorize(&self, headers: &mut HeaderMap) -> Result<bool, ProviderError> {
        let account = self.account.get().map(String::as_str);
        self.auth.reauthorize(headers, account).await
    }
}

impl Auth {
    /// Sets the auth headers for `account` (`None` = the signed-in one) and
    /// returns its id. A token OpenAI refused, `rejected`, is refreshed early.
    async fn authorize(
        self: &Arc<Self>,
        headers: &mut HeaderMap,
        account: Option<&str>,
        rejected: Option<&str>,
    ) -> Result<String, ProviderError> {
        let a = self.access(account, rejected).await?;
        let value =
            |v: &str| HeaderValue::from_str(v).map_err(|e| ProviderError::failed(e.to_string()));
        let mut bearer = value(&format!("Bearer {}", a.access_token))?;
        bearer.set_sensitive(true);
        headers.insert(AUTHORIZATION, bearer);
        headers.insert("ChatGPT-Account-Id", value(&a.workspace_id)?);
        headers.insert("Originator", value(&self.cfg.originator)?);
        headers.insert(USER_AGENT, value(&self.cfg.originator)?);
        Ok(a.account.id)
    }

    /// Replaces the refused token in `headers`; `false` without one.
    async fn reauthorize(
        self: &Arc<Self>,
        headers: &mut HeaderMap,
        account: Option<&str>,
    ) -> Result<bool, ProviderError> {
        let bearer = headers.get(AUTHORIZATION).cloned();
        let bearer = bearer.as_ref().and_then(|v| v.to_str().ok());
        let Some(rejected) = bearer.and_then(|v| v.strip_prefix("Bearer ")) else {
            return Ok(false);
        };
        self.authorize(headers, account, Some(rejected)).await?;
        Ok(true)
    }

    async fn models(self: &Arc<Self>) -> Result<Vec<CompatibleModel>, ProviderError> {
        #[derive(Deserialize)]
        struct List {
            models: Vec<Entry>,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Entry {
            slug: String,
            display_name: String,
            visibility: String,
        }
        let get = |headers: &HeaderMap| {
            let mut headers = headers.clone();
            // `send` adds its own.
            headers.remove(USER_AGENT);
            self.request(self.http.get(&self.models_url).headers(headers))
        };
        let mut headers = HeaderMap::new();
        self.authorize(&mut headers, None, None).await?;
        let mut answer = get(&headers).await;
        if answer
            .as_ref()
            .is_err_and(|e| e.kind == saddler_core::ErrorKind::Auth)
            && self.reauthorize(&mut headers, None).await?
        {
            answer = get(&headers).await;
        }
        let list: List = serde_json::from_value(answer?)
            .map_err(|e| ProviderError::failed(format!("ChatGPT model list: {e}")))?;
        Ok(list
            .models
            .into_iter()
            .filter(|m| m.visibility == "list" && !m.slug.is_empty())
            .map(|m| CompatibleModel {
                label: if m.display_name.is_empty() {
                    m.slug.clone()
                } else {
                    m.display_name
                },
                id: m.slug,
                ..Default::default()
            })
            .collect())
    }
}

#[cfg(test)]
mod tests;
