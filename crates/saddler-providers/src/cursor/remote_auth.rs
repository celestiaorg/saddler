//! Cursor's API key, lent to an app's proxy. The SDK trades its key for a
//! bearer at `/auth/exchange_user_api_key`. The proxy answers the sandbox's
//! exchange with a stand-in bearer; requests to `api2.cursor.sh` are then
//! signed with the bearer the real key is exchanged for, and those to
//! `api.cursor.com` with the key itself.

use std::path::PathBuf;
use std::sync::Arc;

use saddler_core::{ErrorKind, ProviderError};

use super::login::Auth;
use super::provider::{CursorProvider, LOGIN_HINT};
use crate::jwt;
use crate::remote_auth::{
    Credential, RemoteAuth, Route, StandIns, Via, admit, auth_error, to_end, unless_refused,
};

const API2: &str = "api2.cursor.sh";

/// `crsr_` and 64 characters, as a real key.
const STAND_IN_KEY: &str = "crsr_standinsaddler00000000000000000000000000000000000000000000000000";
/// Unsigned, expiring in 2100.
const STAND_IN_BEARER: &str =
    "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.eyJleHAiOjQxMDI0NDQ4MDAsInN1YiI6InN0YW5kaW4ifQ.c3RhbmRpbg";

/// What a turn needs. The server config (which could move the run to HTTP/2),
/// analytics and privacy mode are left out.
const ROUTES: &[Route] = &[
    Route::new(
        "POST",
        API2,
        "/auth/exchange_user_api_key",
        Via::Answer(
            r#"{"accessToken":"eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.eyJleHAiOjQxMDI0NDQ4MDAsInN1YiI6InN0YW5kaW4ifQ.c3RhbmRpbg"}"#,
        ),
    ),
    Route::signed("POST", API2, "/agent.v1.AgentService/RunSSE"),
    Route::signed("POST", API2, "/aiserver.v1.BidiService/BidiAppend"),
    // Without them the team's policy fails closed and every file tool fails.
    Route::signed(
        "POST",
        API2,
        "/aiserver.v1.DashboardService/GetTeamAdminSettingsOrEmptyIfNotInTeam",
    ),
    Route::signed(
        "POST",
        API2,
        "/aiserver.v1.DashboardService/GetTeamReposOrEmptyIfNotInTeam",
    ),
    Route::signed("GET", "api.cursor.com", "/v1/models"),
];

/// A bearer is exchanged again this long (seconds) before it expires.
const MARGIN: i64 = 300;

/// The bearer a key was exchanged for.
pub(super) struct Exchanged {
    key: String,
    cred: Credential,
    expires: i64,
}

pub(super) struct Login(pub Arc<CursorProvider>);

impl CursorProvider {
    /// The key turns use.
    async fn key(&self) -> Result<String, ProviderError> {
        let key = self.credentials().await.0;
        if key.is_empty() {
            return Err(auth_error(LOGIN_HINT));
        }
        Ok(key)
    }

    async fn signed(
        &self,
        route: &Route,
        stale: Option<&Credential>,
    ) -> Result<Credential, ProviderError> {
        let key = self.key().await?;
        if matches!(route.via, Via::Answer(_)) {
            return Ok(Credential {
                headers: Vec::new(),
                stand_in: STAND_IN_KEY.into(),
            });
        }
        if route.host != API2 {
            return unless_refused(Credential::bearer(&key, STAND_IN_KEY), stale, LOGIN_HINT);
        }
        let now = chrono::Utc::now().timestamp();
        let mut last = self.exchanged.lock().await;
        if let Some(e) = &*last
            && e.key == key
            && e.expires >= now + MARGIN
            && stale != Some(&e.cred)
        {
            return Ok(e.cred.clone());
        }
        // The exchange a session refresh makes, with the key in place of the
        // refresh token.
        let auth = Auth::new(
            PathBuf::new(),
            self.cfg().auth_endpoints.clone(),
            "",
            self.key_events.clone(),
        );
        let bearer = auth.refresh(&key).await.map_err(|e| {
            let kind = match e.starts_with("HTTP 401") || e.starts_with("HTTP 403") {
                true => ErrorKind::Auth,
                false => ErrorKind::Failed,
            };
            ProviderError::new(kind, format!("Cursor's key exchange: {e}"))
        })?;
        let expires = jwt::claims(&bearer.access).and_then(|c| c.get("exp")?.as_i64());
        let cred = Credential::bearer(&bearer.access, STAND_IN_BEARER);
        *last = Some(Exchanged {
            key,
            cred: cred.clone(),
            expires: expires.unwrap_or(now + 1800),
        });
        unless_refused(cred, stale, LOGIN_HINT)
    }
}

#[async_trait::async_trait]
impl RemoteAuth for Login {
    fn routes(&self) -> Vec<Route> {
        ROUTES.to_vec()
    }

    async fn stand_ins(&self) -> Result<StandIns, ProviderError> {
        self.0.key().await?;
        Ok(StandIns {
            files: Vec::new(),
            env: vec![
                ("CURSOR_API_KEY".into(), STAND_IN_KEY.into()),
                // The routes are those of its HTTP/1.1 transport.
                ("CURSOR_SDK_USE_HTTP1_FOR_AGENT".into(), "1".into()),
            ],
        })
    }

    async fn credential(
        &self,
        route: &Route,
        stale: Option<&Credential>,
    ) -> Result<Credential, ProviderError> {
        admit(ROUTES, route)?;
        let (p, route, stale) = (Arc::clone(&self.0), route.clone(), stale.cloned());
        to_end(async move { p.signed(&route, stale.as_ref()).await }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cursor::testserver::{TestServer, serve};
    use crate::cursor::{AuthEndpoints, CursorConfig};

    /// Answers the n-th key exchange with `answer(n)`; keeps the
    /// `Authorization` of each.
    async fn exchange(
        answer: fn(usize) -> (u16, String),
    ) -> (TestServer, Arc<parking_lot::Mutex<Vec<String>>>) {
        let seen: Arc<parking_lot::Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&seen);
        let srv = serve(move |req, resp| {
            let (status, body) = {
                let mut log = log.lock();
                log.push(req.header("authorization").to_owned());
                answer(log.len() - 1)
            };
            async move { resp.status(status, &body).await }
        })
        .await;
        (srv, seen)
    }

    fn route(path: &str) -> Route {
        ROUTES.iter().find(|r| r.path == path).unwrap().clone()
    }

    fn login(key: &str, base: &str) -> Arc<dyn RemoteAuth> {
        Arc::new(CursorProvider::new(CursorConfig {
            api_key: key.into(),
            auth_endpoints: AuthEndpoints {
                refresh: format!("{base}/exchange"),
                ..Default::default()
            },
            ..Default::default()
        }))
        .remote_auth()
    }

    #[test]
    fn only_what_a_turn_needs_is_admitted() {
        let routes: Vec<_> = ROUTES
            .iter()
            .map(|r| (r.method, &*r.host, &*r.path))
            .collect();
        assert_eq!(
            routes,
            [
                ("POST", API2, "/auth/exchange_user_api_key"),
                ("POST", API2, "/agent.v1.AgentService/RunSSE"),
                ("POST", API2, "/aiserver.v1.BidiService/BidiAppend"),
                (
                    "POST",
                    API2,
                    "/aiserver.v1.DashboardService/GetTeamAdminSettingsOrEmptyIfNotInTeam"
                ),
                (
                    "POST",
                    API2,
                    "/aiserver.v1.DashboardService/GetTeamReposOrEmptyIfNotInTeam"
                ),
                ("GET", "api.cursor.com", "/v1/models"),
            ]
        );
    }

    #[test]
    fn the_stand_ins_are_shaped_as_real_ones_and_expire_in_2100() {
        assert_eq!(STAND_IN_KEY.len(), "crsr_".len() + 64);
        assert_eq!(
            jwt::claims(STAND_IN_BEARER).unwrap()["exp"],
            4_102_444_800i64
        );
        let Via::Answer(json) = ROUTES[0].via else {
            panic!("the exchange is answered, not forwarded");
        };
        let answer: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(answer["accessToken"], STAND_IN_BEARER);
    }

    #[tokio::test]
    async fn the_key_signs_the_rest_api_and_stays_out_of_the_sandbox() {
        let l = login("crsr_real", "http://127.0.0.1:9");
        let s = l.stand_ins().await.unwrap();
        assert!(s.files.is_empty() && !format!("{s:?}").contains("real"));
        assert_eq!(s.env[0], ("CURSOR_API_KEY".into(), STAND_IN_KEY.into()));
        let ex = l.credential(&ROUTES[0], None).await.unwrap();
        assert_eq!(ex.stand_in, STAND_IN_KEY);
        assert!(ex.headers.is_empty());
        let models = route("/v1/models");
        let c = l.credential(&models, None).await.unwrap();
        assert_eq!(c.stand_in, STAND_IN_KEY);
        assert_eq!(
            c.headers,
            [("authorization".into(), "Bearer crsr_real".into())]
        );
        let e = l.credential(&models, Some(&c)).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Auth, "a refused key has no successor");
        assert!(!format!("{e:?}").contains("crsr_real"));
    }

    #[tokio::test]
    async fn api2_is_signed_with_the_exchanged_bearer() {
        let (srv, seen) = exchange(|n| (200, format!(r#"{{"accessToken":"bearer-{n}"}}"#))).await;
        let l = login("crsr_real", &srv.url);
        let run = route("/agent.v1.AgentService/RunSSE");
        let append = route("/aiserver.v1.BidiService/BidiAppend");
        let c = l.credential(&run, None).await.unwrap();
        assert_eq!(c.stand_in, STAND_IN_BEARER);
        assert_eq!(
            c.headers,
            [("authorization".into(), "Bearer bearer-0".into())]
        );
        assert_eq!(seen.lock()[0], "Bearer crsr_real");
        assert_eq!(l.credential(&append, None).await.unwrap(), c);
        assert_eq!(seen.lock().len(), 1, "kept until it is near its end");
        let (a, b) = tokio::join!(
            l.credential(&append, Some(&c)),
            l.credential(&run, Some(&c))
        );
        assert_eq!(a.unwrap().headers[0].1, "Bearer bearer-1");
        assert_eq!(b.unwrap().headers[0].1, "Bearer bearer-1");
        assert_eq!(seen.lock().len(), 2, "exchanged again once when refused");
    }

    #[tokio::test]
    async fn a_refused_or_missing_key_is_an_auth_error() {
        let (srv, _) = exchange(|_| (401, "no".into())).await;
        let run = route("/agent.v1.AgentService/RunSSE");
        for key in ["crsr_real", ""] {
            let e = login(key, &srv.url)
                .credential(&run, None)
                .await
                .unwrap_err();
            assert_eq!(e.kind, ErrorKind::Auth);
            assert!(!format!("{e:?}").contains("crsr_real"));
        }
        let e = login("", &srv.url).stand_ins().await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Auth);
    }
}
