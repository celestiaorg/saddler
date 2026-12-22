//! Claude Code's own login, lent to an app's proxy. It is read from Claude
//! Code's store each time and refreshed by Claude Code itself.

use std::path::PathBuf;
use std::sync::Arc;

use saddler_core::ProviderError;
use serde_json::{Value, json};

use super::{ClaudeProvider, LOGIN_HINT, newer_login};
use crate::remote_auth::{
    Credential, RemoteAuth, Route, StandInFile, StandIns, admit, auth_error, keychain, run_refresh,
    to_end, unless_refused,
};

/// Its model requests; profile, connectors, telemetry and the OAuth refresh
/// are left out.
const ROUTES: &[Route] = &[Route::signed("POST", "api.anthropic.com", "/v1/messages")];
const STAND_IN: &str = "sk-ant-oat01-standin-saddler-000000000000000000000000000000000000000";
/// The year 2100: a stand-in Claude Code never tries to refresh.
const NEVER_MS: i64 = 4_102_444_800_000;
/// Claude Code refreshes a login with less than this left.
const MARGIN_MS: i64 = 5 * 60 * 1000;

pub(super) struct Login(pub Arc<ClaudeProvider>);

impl ClaudeProvider {
    /// Claude Code's `claudeAiOauth`: the macOS keychain's or that of
    /// `.credentials.json` in its config dir, whichever is newer.
    async fn read_login(&self) -> Result<Value, ProviderError> {
        let cfg = self.cfg();
        let dir = cfg.var("CLAUDE_CONFIG_DIR").map_or_else(
            || std::env::home_dir().unwrap_or_default().join(".claude"),
            PathBuf::from,
        );
        let oauth = |raw: Vec<u8>| {
            let mut all: Value = serde_json::from_slice(&raw).ok()?;
            Some(all["claudeAiOauth"].take())
                .filter(|o| o["accessToken"].as_str().is_some_and(|t| !t.is_empty()))
        };
        let keychain = keychain(&cfg.keychain_service(), None).await?;
        let file = std::fs::read(dir.join(".credentials.json")).ok();
        let expires = |o: &Value| o["expiresAt"].as_i64().unwrap_or(0);
        newer_login(keychain.and_then(oauth), file.and_then(oauth), expires)
            .ok_or_else(|| auth_error(format!("Claude Code is not signed in: run `{LOGIN_HINT}`")))
    }

    async fn signed(&self, stale: Option<&Credential>) -> Result<Credential, ProviderError> {
        let _one = self.refreshing.lock().await;
        let bearer = |oauth: &Value| {
            Credential::bearer(oauth["accessToken"].as_str().unwrap_or_default(), STAND_IN)
        };
        let oauth = self.read_login().await?;
        let mut cred = bearer(&oauth);
        let expires = oauth["expiresAt"].as_i64().unwrap_or(i64::MAX);
        let now = chrono::Utc::now().timestamp_millis();
        if stale == Some(&cred) || expires < now + MARGIN_MS {
            let cfg = self.cfg();
            let mut cmd = cfg.command(cfg.resolved_bin());
            cmd.args(["auth", "status"]);
            run_refresh("claude", cmd).await;
            cred = bearer(&self.read_login().await?);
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
        let real = self.0.read_login().await?;
        let content = json!({"claudeAiOauth": {
            "accessToken": STAND_IN,
            "refreshToken": "sk-ant-ort01-standin-saddler",
            "expiresAt": NEVER_MS,
            "scopes": real["scopes"],
            "subscriptionType": real["subscriptionType"],
            "rateLimitTier": real["rateLimitTier"],
        }});
        Ok(StandIns {
            files: vec![StandInFile {
                path: ".claude/.credentials.json".into(),
                content: content.to_string().into_bytes(),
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

    use saddler_core::ErrorKind;

    use super::*;
    use crate::claude::ClaudeConfig;
    use crate::remote_auth::tests::{Logs, write_script};

    fn save(dir: &Path, token: &str, expires: i64) {
        let login = json!({"claudeAiOauth": {
            "accessToken": format!("sk-ant-oat01-real-{token}"),
            "refreshToken": "sk-ant-ort01-real",
            "expiresAt": expires,
            "scopes": ["user:inference"],
            "subscriptionType": "max",
            "rateLimitTier": "default_claude_max_20x",
        }});
        std::fs::write(dir.join(".credentials.json"), login.to_string()).unwrap();
    }

    /// A provider whose `claude` runs `script` in its config dir.
    fn login(dir: &Path, script: &str) -> Arc<dyn RemoteAuth> {
        let bin = dir.join("claude");
        write_script(
            &bin,
            &format!("#!/bin/sh\ncd \"$CLAUDE_CONFIG_DIR\"\necho \"$@\" >> ran\n{script}\n"),
        );
        let dir = dir.to_string_lossy().into_owned();
        Arc::new(ClaudeProvider::new(ClaudeConfig {
            bin: bin.to_string_lossy().into_owned(),
            env: [("CLAUDE_CONFIG_DIR".to_owned(), dir)].into(),
            ..Default::default()
        }))
        .remote_auth()
    }

    fn ran(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("ran")).map_or(0, |s| s.lines().count())
    }

    #[test]
    fn only_model_requests_are_signed() {
        let dir = tempfile::tempdir().unwrap();
        let routes = login(dir.path(), "").routes();
        assert_eq!(
            routes,
            [Route::signed("POST", "api.anthropic.com", "/v1/messages")]
        );
        for path in [
            "/v1/oauth/token",
            "/api/oauth/profile",
            "/v1/messages/batches",
        ] {
            assert!(
                !routes[0].takes("POST", "api.anthropic.com", path),
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn a_stand_in_keeps_the_plan_and_none_of_the_secrets() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), "1", NEVER_MS);
        let l = login(dir.path(), "");
        let s = l.stand_ins().await.unwrap();
        assert!(s.env.is_empty());
        assert_eq!(s.files[0].path, ".claude/.credentials.json");
        let text = String::from_utf8(s.files[0].content.clone()).unwrap();
        assert!(!text.contains("real"), "{text}");
        let o = &serde_json::from_str::<Value>(&text).unwrap()["claudeAiOauth"];
        let c = l.credential(&ROUTES[0], None).await.unwrap();
        assert_eq!(o["accessToken"], c.stand_in);
        assert_eq!(o["expiresAt"], NEVER_MS);
        assert_eq!(o["subscriptionType"], "max");
        assert_eq!(o["scopes"], json!(["user:inference"]));
        assert_eq!(
            c.headers,
            [("authorization".into(), "Bearer sk-ant-oat01-real-1".into())]
        );
        assert_eq!(ran(dir.path()), 0, "a fresh login is not refreshed");
    }

    #[tokio::test]
    async fn a_refused_or_expiring_login_is_refreshed_once() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), "1", NEVER_MS);
        let l = login(
            dir.path(),
            "sed s/real-1/real-2/ .credentials.json > new && mv new .credentials.json",
        );
        let old = l.credential(&ROUTES[0], None).await.unwrap();
        let (a, b) = tokio::join!(
            l.credential(&ROUTES[0], Some(&old)),
            l.credential(&ROUTES[0], Some(&old))
        );
        let new = a.unwrap();
        assert_eq!(new.headers[0].1, "Bearer sk-ant-oat01-real-2");
        assert_eq!(b.unwrap(), new);
        assert_eq!(ran(dir.path()), 1);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("ran")).unwrap(),
            "auth status\n"
        );

        save(dir.path(), "1", 1);
        let c = l.credential(&ROUTES[0], None).await.unwrap();
        assert_eq!(c, new);
        assert_eq!(ran(dir.path()), 2);
    }

    #[tokio::test]
    async fn a_dropped_request_does_not_stop_the_refresh() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), "1", NEVER_MS);
        let l = login(
            dir.path(),
            "sleep 0.5; sed s/real-1/real-2/ .credentials.json > new && mv new .credentials.json",
        );
        let old = l.credential(&ROUTES[0], None).await.unwrap();
        let short = std::time::Duration::from_millis(100);
        let dropped = tokio::time::timeout(short, l.credential(&ROUTES[0], Some(&old))).await;
        assert!(dropped.is_err());
        let new = l.credential(&ROUTES[0], None).await.unwrap();
        assert_eq!(new.headers[0].1, "Bearer sk-ant-oat01-real-2");
    }

    #[tokio::test]
    async fn a_failed_refresh_is_an_error_that_logs_no_token() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), "1", NEVER_MS);
        let l = login(
            dir.path(),
            "cat .credentials.json; cat .credentials.json >&2; exit 3",
        );
        let (logs, _guard) = Logs::capture();
        let old = l.credential(&ROUTES[0], None).await.unwrap();
        let e = l.credential(&ROUTES[0], Some(&old)).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Auth);
        assert!(e.message.contains(LOGIN_HINT), "{e}");
        let text = logs.text();
        assert!(text.contains("refreshing the login"), "{text}");
        assert!(!format!("{text}{e:?}{old:?}").contains("real"), "{text}");
    }

    #[tokio::test]
    async fn no_login_and_no_route_give_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let l = login(dir.path(), "");
        for e in [
            l.stand_ins().await.unwrap_err(),
            l.credential(&ROUTES[0], None).await.unwrap_err(),
        ] {
            assert_eq!(e.kind, ErrorKind::Auth);
        }
        save(dir.path(), "1", NEVER_MS);
        let evil = Route::signed("POST", "evil.example", "/v1/messages");
        let e = l.credential(&evil, None).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Failed);
    }
}
