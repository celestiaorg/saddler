//! A ChatGPT login: what signs its requests, and its stand-in.

use serde_json::{Value, json};

use super::Credential;
use crate::jwt;

/// The year 2100: a stand-in the CLI never tries to refresh.
pub(crate) const NEVER: i64 = 4_102_444_800;
const AUTH_CLAIM: &str = "https://api.openai.com/auth";

/// What requests need of a ChatGPT login.
pub(crate) struct ChatGptTokens {
    pub access: String,
    pub account: String,
    pub plan: String,
    /// When `access` expires (unix seconds).
    pub expires: i64,
}

impl ChatGptTokens {
    /// The login in a Codex `auth.json`; `None` without one.
    pub(crate) fn from_auth_json(raw: &[u8]) -> Option<Self> {
        let auth: Value = serde_json::from_slice(raw).ok()?;
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        let t = &auth["tokens"];
        let (access, account) = (text(&t["access_token"]), text(&t["account_id"]));
        if access.is_empty() || account.is_empty() {
            return None;
        }
        let id = jwt::claims(&text(&t["id_token"])).unwrap_or_default();
        let expires = jwt::claims(&access).and_then(|c| c.get("exp")?.as_i64());
        Some(Self {
            plan: id
                .get(AUTH_CLAIM)
                .map(|a| text(&a["chatgpt_plan_type"]))
                .unwrap_or_default(),
            access,
            account,
            expires: expires.unwrap_or(i64::MAX),
        })
    }

    pub(crate) fn credential(&self) -> Credential {
        let mut c = Credential::bearer(&self.access, &self.stand_in_tokens().1);
        c.headers
            .push(("chatgpt-account-id".into(), self.account.clone()));
        c
    }

    /// A Codex `auth.json` with the stand-in tokens.
    pub(crate) fn stand_in_auth_json(&self) -> Value {
        let (id, access) = self.stand_in_tokens();
        json!({
            "auth_mode": "chatgpt",
            "OPENAI_API_KEY": null,
            "tokens": {
                "id_token": id,
                "access_token": access,
                "refresh_token": "rt_standin",
                "account_id": self.account,
            },
            "last_refresh": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        })
    }

    /// The stand-in id and access tokens: unsigned, with the account and plan
    /// (identifiers that requests are routed by) and nothing of the person's.
    fn stand_in_tokens(&self) -> (String, String) {
        let account = &self.account;
        let auth = json!({
            "user_id": "user-standin",
            "chatgpt_account_id": account,
            "chatgpt_user_id": "user-standin",
            "chatgpt_plan_type": self.plan,
            "chatgpt_account_user_id": format!("user-standin__{account}"),
        });
        let mut id_auth = auth.clone();
        id_auth["groups"] = json!([]);
        id_auth["organizations"] = json!([]);
        id_auth["chatgpt_subscription_active_until"] = json!("2099-01-01T00:00:00+00:00");
        let id = json!({
            AUTH_CLAIM: id_auth,
            "email": "standin@example.invalid",
            "email_verified": true,
            "sub": "standin",
            "iss": "https://auth.openai.com",
            "aud": ["app_standin"],
            "iat": 0,
            "exp": NEVER,
            "auth_time": 0,
        });
        let access = json!({
            AUTH_CLAIM: auth,
            "https://api.openai.com/profile": {
                "email": "standin@example.invalid",
                "email_verified": true,
            },
            "sub": "standin",
            "iss": "https://auth.openai.com",
            "aud": ["https://api.openai.com/v1"],
            "client_id": "app_standin",
            "scp": ["openid", "profile", "email", "offline_access"],
            "iat": 0,
            "nbf": 0,
            "exp": NEVER,
        });
        (jwt::unsigned(&id), jwt::unsigned(&access))
    }
}
