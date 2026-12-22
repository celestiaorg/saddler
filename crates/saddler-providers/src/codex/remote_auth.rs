//! Codex's ChatGPT login, lent to an app's proxy.

use std::sync::Arc;

use saddler_core::{ErrorKind, ProviderError};

use super::{CodexProvider, LOGIN_HINT};
use crate::remote_auth::chatgpt::ChatGptTokens;
use crate::remote_auth::{
    CHATGPT_RESPONSES, Credential, RemoteAuth, Route, StandInFile, StandIns, admit, auth_error,
    to_end, unless_refused,
};

const HOST: &str = "chatgpt.com";

/// What Codex needs of ChatGPT for a turn; analytics, plugins and settings
/// are left out.
const ROUTES: &[Route] = &[
    CHATGPT_RESPONSES,
    // Its WebSocket.
    Route::signed("GET", HOST, "/backend-api/codex/responses"),
    Route::signed("GET", HOST, "/backend-api/wham/accounts/check"),
    Route::signed("GET", HOST, "/backend-api/codex/models"),
];

/// A login that expires sooner (seconds) is refreshed first.
const MARGIN: i64 = 300;

pub(super) struct Login(pub Arc<CodexProvider>);

impl CodexProvider {
    async fn chatgpt_tokens(&self) -> Result<ChatGptTokens, ProviderError> {
        if !self.cfg().api_key.trim().is_empty() {
            return Err(ProviderError::new(
                ErrorKind::Unavailable,
                "Codex uses an API key: only its ChatGPT login can be lent",
            ));
        }
        ChatGptTokens::from_auth_json(&self.auth_json().await?).ok_or_else(|| {
            auth_error(format!(
                "Codex is not signed in with ChatGPT: run `{LOGIN_HINT}`"
            ))
        })
    }

    async fn signed(&self, stale: Option<&Credential>) -> Result<Credential, ProviderError> {
        let _one = self.refreshing.lock().await;
        let tokens = self.chatgpt_tokens().await?;
        let mut cred = tokens.credential();
        if stale == Some(&cred) || tokens.expires < chrono::Utc::now().timestamp() + MARGIN {
            // Codex's message may quote the login. An access token that still
            // works outlives a failed refresh.
            if let Err(e) = self.refresh_now().await {
                tracing::warn!("codex: refreshing the login failed: {:?}", e.kind);
            }
            cred = self.chatgpt_tokens().await?.credential();
        }
        unless_refused(cred, stale, &format!("run `{LOGIN_HINT}`"))
    }
}

#[async_trait::async_trait]
impl RemoteAuth for Login {
    fn routes(&self) -> Vec<Route> {
        ROUTES.to_vec()
    }

    async fn stand_ins(&self) -> Result<StandIns, ProviderError> {
        let auth = self.0.chatgpt_tokens().await?.stand_in_auth_json();
        Ok(StandIns {
            files: vec![StandInFile {
                path: ".codex/auth.json".into(),
                content: auth.to_string().into_bytes(),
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
        let (p, stale) = (Arc::clone(&self.0), stale.cloned());
        to_end(async move { p.signed(stale.as_ref()).await }).await
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::{Value, json};

    use super::*;
    use crate::codex::CodexConfig;
    use crate::jwt;
    use crate::remote_auth::tests::Logs;

    const FAR: i64 = 4_102_444_800;

    fn auth(sub: &str, exp: i64) -> Value {
        let id =
            jwt::unsigned(&json!({"https://api.openai.com/auth": {"chatgpt_plan_type": "pro"}}));
        json!({
            "tokens": {
                "id_token": id,
                "access_token": jwt::unsigned(&json!({"sub": sub, "exp": exp})),
                "refresh_token": "rt_real",
                "account_id": "acct-1",
            },
            "last_refresh": "2026-01-01T00:00:00Z",
        })
    }

    fn bearer(auth: &Value) -> String {
        format!(
            "Bearer {}",
            auth["tokens"]["access_token"].as_str().unwrap()
        )
    }

    /// A signed-in provider. Its app-server writes `refreshed` on
    /// `account/read`, or answers with an error that quotes the login.
    fn login(dir: &Path, auth: &Value, refreshed: Option<&Value>) -> Arc<dyn RemoteAuth> {
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("auth.json"), auth.to_string()).unwrap();
        if let Some(r) = refreshed {
            std::fs::write(dir.join("refreshed.json"), r.to_string()).unwrap();
        }
        // `locate` accepts only native binaries: `codex` is `/bin/sh`, which
        // runs `codex app-server` as the script `<probe_dir>/app-server`.
        let script = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialized"'*) continue ;;
    *'"method":"account/read"'*)
      echo refresh >> ran
      if [ -f refreshed.json ]; then
        cp refreshed.json "$CODEX_HOME/auth.json"
      else
        echo "{\"id\":$id,\"error\":{\"code\":-1,\"message\":\"Failed to refresh token: rt_real\"}}"
        continue
      fi ;;
  esac
  echo "{\"id\":$id,\"result\":{}}"
done
"#;
        std::fs::write(dir.join("app-server"), script).unwrap();
        let bin = dir.join("codex");
        std::os::unix::fs::symlink("/bin/sh", &bin).unwrap();
        Arc::new(CodexProvider::new(CodexConfig {
            bin: bin.to_string_lossy().into_owned(),
            home,
            seed_auth_from: Some(dir.join("no-machine-login.json")),
            probe_dir: Some(dir.to_owned()),
            ..Default::default()
        }))
        .remote_auth()
    }

    fn ran(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("ran")).map_or(0, |s| s.lines().count())
    }

    #[test]
    fn only_what_a_turn_needs_is_signed() {
        let routes: Vec<_> = ROUTES
            .iter()
            .map(|r| (r.method, &*r.host, &*r.path))
            .collect();
        assert_eq!(
            routes,
            [
                ("POST", HOST, "/backend-api/codex/responses"),
                ("GET", HOST, "/backend-api/codex/responses"),
                ("GET", HOST, "/backend-api/wham/accounts/check"),
                ("GET", HOST, "/backend-api/codex/models"),
            ]
        );
    }

    #[tokio::test]
    async fn the_sandbox_gets_a_stand_in_and_the_proxy_the_real_token() {
        let dir = tempfile::tempdir().unwrap();
        let real = auth("one", FAR);
        let l = login(dir.path(), &real, None);
        let c = l.credential(&ROUTES[0], None).await.unwrap();
        assert_eq!(
            c.headers,
            [
                ("authorization".into(), bearer(&real)),
                ("chatgpt-account-id".into(), "acct-1".into()),
            ]
        );
        let s = l.stand_ins().await.unwrap();
        assert_eq!(s.files[0].path, ".codex/auth.json");
        let text = String::from_utf8(s.files[0].content.clone()).unwrap();
        for secret in ["access_token", "id_token", "refresh_token"] {
            let secret = real["tokens"][secret].as_str().unwrap();
            assert!(!text.contains(secret), "{text}");
        }
        let got: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(got["tokens"]["access_token"], c.stand_in);
        assert_eq!(got["tokens"]["account_id"], "acct-1");
        let id = jwt::claims(got["tokens"]["id_token"].as_str().unwrap()).unwrap();
        assert_eq!(
            id["https://api.openai.com/auth"]["chatgpt_plan_type"],
            "pro"
        );
        assert_eq!(id["exp"], FAR);
        assert_eq!(ran(dir.path()), 0);
    }

    #[tokio::test]
    async fn a_refused_or_expiring_login_is_refreshed_once() {
        let dir = tempfile::tempdir().unwrap();
        let new = auth("two", FAR);
        let l = login(dir.path(), &auth("one", FAR), Some(&new));
        let old = l.credential(&ROUTES[0], None).await.unwrap();
        let (a, b) = tokio::join!(
            l.credential(&ROUTES[0], Some(&old)),
            l.credential(&ROUTES[0], Some(&old))
        );
        assert_eq!(a.unwrap().headers[0].1, bearer(&new));
        assert_eq!(b.unwrap().headers[0].1, bearer(&new));
        assert_eq!(ran(dir.path()), 1);

        std::fs::write(
            dir.path().join("home/auth.json"),
            auth("one", 1).to_string(),
        )
        .unwrap();
        let c = l.credential(&ROUTES[0], None).await.unwrap();
        assert_eq!(c.headers[0].1, bearer(&new));
        assert_eq!(ran(dir.path()), 2);
    }

    #[tokio::test]
    async fn a_failed_refresh_logs_no_token() {
        let dir = tempfile::tempdir().unwrap();
        let soon = auth("one", chrono::Utc::now().timestamp() + 60);
        let l = login(dir.path(), &soon, None);
        let (logs, _guard) = Logs::capture();
        let c = l.credential(&ROUTES[0], None).await.unwrap();
        assert_eq!(c.headers[0].1, bearer(&soon), "still good for a minute");
        let text = logs.text();
        assert!(text.contains("refreshing the login failed"), "{text}");
        let token = soon["tokens"]["access_token"].as_str().unwrap();
        assert!(!text.contains(token) && !text.contains("rt_real"), "{text}");
        let e = l.credential(&ROUTES[0], Some(&c)).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Auth);
        assert!(!format!("{e:?}").contains("rt_real"), "{e:?}");
    }

    #[tokio::test]
    async fn an_api_key_or_no_login_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let l = login(dir.path(), &json!({"tokens": {}}), None);
        assert_eq!(l.stand_ins().await.unwrap_err().kind, ErrorKind::Auth);
        let key = Arc::new(CodexProvider::new(CodexConfig {
            home: dir.path().join("home"),
            api_key: "sk-real".into(),
            ..Default::default()
        }))
        .remote_auth();
        let e = key.credential(&ROUTES[0], None).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Unavailable);
        assert!(!format!("{e:?}").contains("sk-real"));
    }
}
