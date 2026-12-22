//! Quota of the ChatGPT login Codex runs with.

use std::sync::Arc;

use reqwest::header::{AUTHORIZATION, HeaderMap};
use saddler_core::{ErrorKind, ProviderError};
use serde_json::Value;

use crate::ClientInfo;
use crate::codex::CodexProvider;
use crate::jwt;
use crate::usage::read::{Obj, detached, object, string};
use crate::usage::wham::{ACCOUNT, Wham, client_headers, header_value};
use crate::usage::{Quota, UsageProbe};

struct CodexUsage {
    provider: Arc<CodexProvider>,
    wham: Wham,
}

impl CodexProvider {
    /// Reads the quota of the ChatGPT login ([`CodexProvider::auth_json`]),
    /// also while [`CodexConfig::api_key`](super::CodexConfig::api_key) is
    /// what turns bill. A login the service calls expired is refreshed once
    /// ([`CodexProvider::refresh_login`]).
    pub fn usage_probe(self: &Arc<Self>) -> Arc<dyn UsageProbe> {
        Arc::new(CodexUsage {
            provider: self.clone(),
            wham: Wham::default(),
        })
    }
}

impl CodexUsage {
    async fn headers(&self) -> Result<HeaderMap, ProviderError> {
        login_headers(
            &self.provider.auth_json().await?,
            &self.provider.cfg().client,
        )
    }

    /// Reads the quota, running `refresh` when the login has expired.
    async fn fetch_with(
        &self,
        refresh: impl Future<Output = Result<(), ProviderError>> + Send + 'static,
    ) -> Result<Quota, ProviderError> {
        let mut headers = self.headers().await?;
        let mut answer = self.wham.usage(&headers).await?;
        if answer.0 == 401 && detached(refresh).await?.is_ok() {
            headers = self.headers().await?;
            answer = self.wham.usage(&headers).await?;
        }
        self.wham.quota(headers, answer).await
    }
}

#[async_trait::async_trait]
impl UsageProbe for CodexUsage {
    async fn fetch(&self) -> Result<Quota, ProviderError> {
        let provider = self.provider.clone();
        self.fetch_with(async move { provider.refresh_login().await })
            .await
    }
}

/// The request headers for the login in `auth.json`.
fn login_headers(auth_json: &[u8], client: &ClientInfo) -> Result<HeaderMap, ProviderError> {
    // Not the serde error: it can quote the file.
    let auth: Obj = serde_json::from_slice(auth_json)
        .map_err(|_| ProviderError::new(ErrorKind::Auth, "codex auth.json is unreadable"))?;
    let none = Obj::new();
    let tokens = object(&auth, &["tokens"]).unwrap_or(&none);
    let Some(access) = string(tokens, &["access_token"]) else {
        return Err(if string(&auth, &["OPENAI_API_KEY"]).is_some() {
            ProviderError::new(ErrorKind::Unavailable, "an API key has no plan quota")
        } else {
            ProviderError::new(ErrorKind::Auth, "codex auth.json has no ChatGPT login")
        });
    };
    let account = string(tokens, &["account_id"])
        .or_else(|| account_id(&access))
        .or_else(|| account_id(&string(tokens, &["id_token"])?));
    let mut h = client_headers(client)?;
    h.insert(AUTHORIZATION, header_value(format!("Bearer {access}"))?);
    if let Some(id) = account {
        h.insert(ACCOUNT, header_value(id)?);
    }
    Ok(h)
}

/// The workspace a ChatGPT JWT was issued for.
fn account_id(token: &str) -> Option<String> {
    let Value::Object(claims) = jwt::claims(token)? else {
        return None;
    };
    let keys = &["chatgpt_account_id", "account_id", "accountId"];
    object(&claims, &["https://api.openai.com/auth"])
        .and_then(|auth| string(auth, keys))
        .or_else(|| string(&claims, keys))
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::json;

    use super::*;
    use crate::codex::CodexConfig;
    use crate::usage::testserver::serve;

    const PLUS: &str = r#"{"plan_type":"plus","rate_limit":{"primary_window":{"used_percent":5}}}"#;
    const CAPPED: &str = r#"{"account_id":"acc","rate_limit":{"primary_window":{"used_percent":14}},"spend_control":{"individual_limit":null}}"#;

    /// A probe of the login `auth`, served from `base`. Tests call
    /// `fetch_with`: `fetch` would refresh with the Codex installed here.
    fn probe(home: &tempfile::TempDir, base: String, auth: &str) -> CodexUsage {
        std::fs::write(home.path().join("auth.json"), auth).unwrap();
        CodexUsage {
            provider: Arc::new(CodexProvider::new(CodexConfig {
                home: home.path().into(),
                seed_auth_from: Some(home.path().join("no-machine-login.json")),
                client: ClientInfo {
                    name: "my-app".into(),
                    title: "My App".into(),
                    version: "1.2".into(),
                },
                ..Default::default()
            })),
            wham: Wham {
                base,
                ..Default::default()
            },
        }
    }

    async fn no_refresh() -> Result<(), ProviderError> {
        Err(ProviderError::failed("no refresh"))
    }

    #[tokio::test]
    async fn reads_the_login_as_the_app() {
        let (base, seen) = serve(|_| (200, PLUS)).await;
        let home = tempfile::tempdir().unwrap();
        let auth = r#"{"tokens":{"access_token":"tok","account_id":"acc"}}"#;
        let q = probe(&home, base, auth)
            .fetch_with(no_refresh())
            .await
            .unwrap();
        assert_eq!((q.plan.as_deref(), q.windows.len()), (Some("Plus"), 1));
        let seen = seen.lock();
        assert_eq!(seen.len(), 1, "no monthly request without spend controls");
        assert_eq!(seen[0].path, "/wham/usage");
        for (k, v) in [
            ("authorization", "Bearer tok"),
            ("chatgpt-account-id", "acc"),
            ("originator", "my-app"),
            ("user-agent", "my-app/1.2"),
        ] {
            assert_eq!(seen[0].header(k), v);
        }
    }

    #[tokio::test]
    async fn spend_controls_take_a_second_request() {
        let (base, seen) = serve(|r| match r.path.as_str() {
            "/wham/usage" => (200, CAPPED),
            "/accounts/acc/spend-controls/current-user/monthly-usage" => (
                200,
                r#"{"current_month_usage":297.4,"effective_monthly_limit":{"limit":1000,"enforcement_mode":"HARD_CAP"}}"#,
            ),
            _ => (404, ""),
        })
        .await;
        let home = tempfile::tempdir().unwrap();
        let auth = r#"{"tokens":{"access_token":"tok"}}"#;
        let q = probe(&home, base, auth)
            .fetch_with(no_refresh())
            .await
            .unwrap();
        let w = &q.windows[1];
        assert_eq!(
            (w.id.as_str(), w.used_pct, w.detail.as_deref()),
            ("billing", 29.74, Some("297 of 1,000 credits"))
        );
        let monthly = &seen.lock()[1];
        assert_eq!(monthly.header("authorization"), "Bearer tok");
        assert_eq!(monthly.header("chatgpt-account-id"), "acc");
    }

    #[tokio::test]
    async fn a_failed_monthly_request_keeps_the_quota() {
        let (base, seen) = serve(|r| match r.path.as_str() {
            "/wham/usage" => (200, CAPPED),
            _ => (500, ""),
        })
        .await;
        let home = tempfile::tempdir().unwrap();
        let auth = r#"{"tokens":{"access_token":"tok"}}"#;
        let q = probe(&home, base, auth)
            .fetch_with(no_refresh())
            .await
            .unwrap();
        assert_eq!((q.windows.len(), seen.lock().len()), (1, 2));
    }

    #[tokio::test]
    async fn an_expired_login_is_refreshed_once() {
        for (refreshed, want) in [("fresh", Ok(1)), ("stale", Err(ErrorKind::Auth))] {
            let (base, seen) = serve(|r| match r.header("authorization") {
                "Bearer fresh" => (200, PLUS),
                _ => (401, ""),
            })
            .await;
            let home = tempfile::tempdir().unwrap();
            let p = probe(&home, base, r#"{"tokens":{"access_token":"stale"}}"#);
            let file = home.path().join("auth.json");
            let got = p
                .fetch_with(async move {
                    let auth = json!({"tokens": {"access_token": refreshed}});
                    std::fs::write(file, auth.to_string()).unwrap();
                    Ok(())
                })
                .await;
            assert_eq!(got.map(|q| q.windows.len()).map_err(|e| e.kind), want);
            assert_eq!(seen.lock().len(), 2);
        }
    }

    #[tokio::test]
    async fn failures_keep_their_kind() {
        let auth = r#"{"tokens":{"access_token":"tok"}}"#;
        for (status, kind) in [
            (401, ErrorKind::Auth),
            (403, ErrorKind::Auth),
            (429, ErrorKind::Transient),
            (200, ErrorKind::Failed),
        ] {
            let (base, seen) = serve(move |_| (status, "{}")).await;
            let home = tempfile::tempdir().unwrap();
            let e = probe(&home, base, auth)
                .fetch_with(no_refresh())
                .await
                .unwrap_err();
            assert_eq!((e.kind, seen.lock().len()), (kind, 1), "{status}");
            assert!(!e.message.contains("tok"), "{e}");
        }
        for (auth, kind) in [
            (r#"{"OPENAI_API_KEY":"sk-x"}"#, ErrorKind::Unavailable),
            (r#"{"OPENAI_API_KEY":"  "}"#, ErrorKind::Auth),
            (r#"{"tokens":{"access_token":5}}"#, ErrorKind::Auth),
        ] {
            let home = tempfile::tempdir().unwrap();
            let e = probe(&home, "http://127.0.0.1:1".into(), auth)
                .fetch_with(no_refresh())
                .await
                .unwrap_err();
            assert_eq!(e.kind, kind, "{auth}");
        }
    }

    #[test]
    fn the_account_falls_back_to_the_jwts() {
        let jwt = |claims: serde_json::Value| {
            format!("h.{}.s", URL_SAFE_NO_PAD.encode(claims.to_string()))
        };
        let claim =
            |id: &str| jwt(json!({"https://api.openai.com/auth": {"chatgpt_account_id": id}}));
        for (tokens, want) in [
            (
                json!({"access_token": claim("at"), "account_id": "file"}),
                "file",
            ),
            (
                json!({"access_token": claim("at"), "id_token": claim("it")}),
                "at",
            ),
            (
                json!({"access_token": "opaque", "id_token": claim("it")}),
                "it",
            ),
            (
                json!({"access_token": jwt(json!({"account_id": "top"}))}),
                "top",
            ),
            (json!({"access_token": "opaque"}), ""),
        ] {
            let raw = json!({ "tokens": tokens }).to_string();
            let h = login_headers(raw.as_bytes(), &ClientInfo::default()).unwrap();
            let got = h.get(ACCOUNT).map_or("", |v| v.to_str().unwrap());
            assert_eq!(got, want, "{raw}");
        }
    }
}
