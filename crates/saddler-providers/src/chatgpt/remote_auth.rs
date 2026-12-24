//! The app's ChatGPT login, lent to an app's proxy.

use std::sync::{Arc, OnceLock};

use saddler_core::ProviderError;

use super::auth::{Auth, AuthFile, CLIENT_ID, Credentials, auth_error};
use super::{ChatGptAccount, ChatGptLogin};
use crate::remote_auth::chatgpt::{ChatGptTokens, NEVER};
use crate::remote_auth::{
    CHATGPT_RESPONSES, Credential, RemoteAuth, Route, StandInFile, StandIns, admit, unless_refused,
};

/// The model requests and [`ChatGptLogin::models`].
const ROUTES: &[Route] = &[
    CHATGPT_RESPONSES,
    Route::signed("GET", "chatgpt.com", "/backend-api/codex/models"),
];

struct Login {
    auth: Arc<Auth>,
    /// The account of the first use.
    account: OnceLock<String>,
    auth_file: String,
}

impl ChatGptLogin {
    /// This login, for a [`ChatGptLogin`] in a sandbox behind the app's proxy.
    /// `auth_file` is that one's [`auth_file`](super::ChatGptConfig::auth_file),
    /// relative to the sandbox's home. Stays on the account signed in at its
    /// first use, so take one per sandbox.
    pub fn remote_auth(&self, auth_file: impl Into<String>) -> Arc<dyn RemoteAuth> {
        Arc::new(Login {
            auth: Arc::clone(&self.auth),
            account: OnceLock::new(),
            auth_file: auth_file.into(),
        })
    }
}

impl Login {
    /// The account's id and what signs its requests.
    async fn signed(&self, rejected: Option<&str>) -> Result<(String, Credential), ProviderError> {
        let account = self.account.get().map(String::as_str);
        let a = self.auth.access(account, rejected).await?;
        if self.account.get_or_init(|| a.account.id.clone()) != &a.account.id {
            return Err(auth_error("The ChatGPT account changed. Try again"));
        }
        let tokens = ChatGptTokens {
            access: a.access_token,
            account: a.workspace_id,
            plan: String::new(),
            expires: NEVER,
        };
        Ok((a.account.id, tokens.credential()))
    }
}

#[async_trait::async_trait]
impl RemoteAuth for Login {
    fn routes(&self) -> Vec<Route> {
        ROUTES.to_vec()
    }

    async fn stand_ins(&self) -> Result<StandIns, ProviderError> {
        let (id, cred) = self.signed(None).await?;
        let workspace = cred.headers.iter().find(|(k, _)| k == "chatgpt-account-id");
        let file = AuthFile {
            active: id.clone(),
            accounts: vec![Credentials {
                account: ChatGptAccount {
                    id,
                    email: "standin@example.invalid".into(),
                },
                subject: "standin".into(),
                client_id: CLIENT_ID.into(),
                workspace_id: workspace.map(|(_, v)| v.clone()).unwrap_or_default(),
                access_token: cred.stand_in,
                expires_at: chrono::DateTime::from_timestamp(NEVER, 0).unwrap_or_default(),
                ..Default::default()
            }],
        };
        Ok(StandIns {
            files: vec![StandInFile {
                path: self.auth_file.clone(),
                content: serde_json::to_vec(&file)
                    .map_err(|e| ProviderError::failed(e.to_string()))?,
            }],
            env: Vec::new(),
        })
    }

    async fn credential(
        &self,
        route: &Route,
        stale: Option<&Credential>,
    ) -> Result<Credential, ProviderError> {
        admit(ROUTES, route)?;
        let rejected = stale
            .and_then(|c| c.headers.iter().find(|(k, _)| k == "authorization"))
            .and_then(|(_, v)| v.strip_prefix("Bearer "));
        let (_, cred) = self.signed(rejected).await?;
        unless_refused(cred, stale, "sign in to ChatGPT again")
    }
}
