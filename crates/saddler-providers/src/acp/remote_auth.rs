//! OpenCode's and Antigravity's logins, lent to an app's proxy.
//!
//! OpenCode signs in to ChatGPT with Codex's OAuth client, so its stand-in is
//! that of the app's ChatGPT login, which also signs those requests. OpenCode
//! Zen is signed with the key in OpenCode's `auth.json`. Antigravity's login
//! is read from its own store each time and refreshed by Antigravity itself.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use saddler_core::{ErrorKind, ProviderError};
use serde_json::{Value, json};

use super::AcpProvider;
use crate::remote_auth::{
    CHATGPT_RESPONSES, Credential, RemoteAuth, Route, StandInFile, StandIns, Via, admit,
    auth_error, keychain, run_refresh, to_end, unless_refused,
};

const ZEN: &str = "opencode.ai";
const ZEN_STAND_IN: &str = "sk-saddler-standin-opencode";
/// The year 2100, in ms and as a date: a stand-in is never refreshed.
const NEVER_MS: i64 = 4_102_444_800_000;
const NEVER: &str = "2100-01-01T00:00:00Z";
const ZEN_HINT: &str = "run `opencode auth login` and pick OpenCode Zen";
/// Zen serves each model under its vendor's own API, some with the model id in
/// the path.
const OPENCODE_ROUTES: &[Route] = &[
    Route::signed("POST", ZEN, "/zen/v1/*"),
    Route::signed("POST", ZEN, "/zen/go/v1/*"),
    Route::signed("POST", ZEN, "/inference/*"),
    // The public catalog, without which OpenCode uses stale endpoints.
    Route::new("GET", "models.opencode.ai", "/api.json", Via::Open),
];

pub(super) struct OpenCode {
    pub provider: Arc<AcpProvider>,
    pub chatgpt: Option<Arc<dyn RemoteAuth>>,
}

impl OpenCode {
    /// The Zen key in OpenCode's `auth.json`.
    fn zen_key(&self) -> Option<String> {
        let cfg = self.provider.cfg();
        let set = cfg.agent.env.iter().find(|(k, _)| k == "XDG_DATA_HOME");
        let data = set
            .map(|(_, v)| v.into())
            .or_else(|| std::env::var_os("XDG_DATA_HOME"))
            .filter(|d| !d.is_empty())
            .map_or_else(
                || {
                    std::env::home_dir()
                        .unwrap_or_default()
                        .join(".local/share")
                },
                PathBuf::from,
            );
        let raw = std::fs::read(data.join("opencode/auth.json")).ok()?;
        let all: Value = serde_json::from_slice(&raw).ok()?;
        let zen = &all["opencode"];
        let key = zen["key"].as_str().filter(|_| zen["type"] == "api")?;
        (!key.is_empty()).then(|| key.to_owned())
    }
}

#[async_trait::async_trait]
impl RemoteAuth for OpenCode {
    fn routes(&self) -> Vec<Route> {
        OPENCODE_ROUTES.to_vec()
    }

    async fn stand_ins(&self) -> Result<StandIns, ProviderError> {
        let mut auth = serde_json::Map::new();
        if self.zen_key().is_some() {
            auth.insert(
                "opencode".into(),
                json!({"type": "api", "key": ZEN_STAND_IN}),
            );
        }
        let chatgpt = match &self.chatgpt {
            Some(l) => match l.credential(&CHATGPT_RESPONSES, None).await {
                Err(e) if e.kind == ErrorKind::Auth => None,
                c => Some(c?),
            },
            None => None,
        };
        if let Some(c) = chatgpt {
            let account = c.headers.iter().find(|(k, _)| k == "chatgpt-account-id");
            auth.insert(
                "openai".into(),
                json!({
                    "type": "oauth",
                    "access": c.stand_in,
                    "refresh": "rt_standin",
                    "expires": NEVER_MS,
                    "accountId": account.map(|(_, v)| v.as_str()).unwrap_or_default(),
                }),
            );
        }
        if auth.is_empty() {
            return Err(auth_error(format!(
                "OpenCode is not signed in: sign in with ChatGPT, or {ZEN_HINT}"
            )));
        }
        Ok(StandIns {
            files: vec![StandInFile {
                path: ".local/share/opencode/auth.json".into(),
                content: Value::Object(auth).to_string().into_bytes(),
            }],
            env: Vec::new(),
        })
    }

    async fn credential(
        &self,
        route: &Route,
        stale: Option<&Credential>,
    ) -> Result<Credential, ProviderError> {
        admit(OPENCODE_ROUTES, route)?;
        let key = self
            .zen_key()
            .ok_or_else(|| auth_error(format!("OpenCode Zen is not signed in: {ZEN_HINT}")))?;
        unless_refused(Credential::bearer(&key, ZEN_STAND_IN), stale, ZEN_HINT)
    }
}

const CLOUDCODE: &str = "daily-cloudcode-pa.googleapis.com";
const AGY_STAND_IN: &str = "ya29.standin-saddler";
/// What a turn needs; quota, analytics, logging, config and the token refresh
/// are left out. `listExperiments` has the flags without which the model gets
/// no MCP tool. `userinfo` is answered, so the person's email and picture stay
/// out of the sandbox.
const AGY_ROUTES: &[Route] = &[
    Route::signed("POST", CLOUDCODE, "/v1internal:loadCodeAssist"),
    Route::signed("POST", CLOUDCODE, "/v1internal:streamGenerateContent"),
    Route::signed("POST", CLOUDCODE, "/v1internal:fetchAvailableModels"),
    Route::signed("POST", CLOUDCODE, "/v1internal:fetchUserInfo"),
    Route::signed("POST", CLOUDCODE, "/v1internal:fetchAdminControls"),
    Route::signed("POST", CLOUDCODE, "/v1internal:listExperiments"),
    Route::new(
        "GET",
        "www.googleapis.com",
        "/oauth2/v2/userinfo",
        Via::Answer(
            r#"{"id":"100000000000000000000","email":"standin@example.com","verified_email":true,"name":"Stand-in","picture":""}"#,
        ),
    ),
];
/// Antigravity refreshes a login with less than this left (seconds).
const AGY_MARGIN: i64 = 300;
const AGY_HINT: &str = "run `agy` and sign in with Google";
/// Where Antigravity keeps its login without a keychain, below its gemini dir.
const AGY_TOKEN: &str = "antigravity-cli/antigravity-oauth-token";

pub(super) struct Antigravity(pub Arc<AcpProvider>);

/// Antigravity's two login slots, the one in use first: a sign-in since 1.6
/// is in the `-unified` slot while its session flag is in the gemini dir.
fn slots(dir: &Path) -> [&'static str; 2] {
    let flags = [
        "antigravity-unified-session".to_owned(),
        format!("{AGY_TOKEN}-unified-session"),
    ];
    match flags.iter().any(|f| dir.join(f).exists()) {
        true => ["-unified", ""],
        false => ["", "-unified"],
    }
}

/// A login with an access token.
fn parse(raw: &[u8]) -> Option<Value> {
    let login: Value = serde_json::from_slice(raw).ok()?;
    let token = login["token"]["access_token"].as_str()?;
    (!token.is_empty()).then_some(login)
}

fn expiry(login: &Value) -> i64 {
    let at = login["token"]["expiry"].as_str().unwrap_or_default();
    chrono::DateTime::parse_from_rfc3339(at).map_or(i64::MAX, |t| t.timestamp())
}

fn bearer(login: &Value) -> Credential {
    let token = login["token"]["access_token"].as_str().unwrap_or_default();
    Credential::bearer(token, AGY_STAND_IN)
}

impl AcpProvider {
    /// Antigravity's login, `{"token": {"access_token", "expiry", …}, …}`, and
    /// whether it is in saddler's own gemini dir.
    async fn read_antigravity(&self) -> Result<(Value, bool), ProviderError> {
        let default = std::env::home_dir().unwrap_or_default().join(".gemini");
        for slot in slots(&default) {
            let Some(raw) = keychain("gemini", Some(&format!("antigravity{slot}"))).await? else {
                continue;
            };
            let raw = raw.trim_ascii();
            let raw = match raw.strip_prefix(b"go-keyring-base64:") {
                Some(b) => base64::engine::general_purpose::STANDARD
                    .decode(b)
                    .unwrap_or_default(),
                None => raw.to_vec(),
            };
            if let Some(login) = parse(&raw) {
                return Ok((login, false));
            }
        }
        // Turns run on saddler's own gemini dir, `agy` itself on the default:
        // the newer login wins.
        [(default, false), (self.gemini_dir(), true)]
            .iter()
            .filter_map(|(dir, own)| {
                let login = slots(dir).iter().find_map(|slot| {
                    parse(&std::fs::read(dir.join(format!("{AGY_TOKEN}{slot}"))).ok()?)
                })?;
                Some((login, *own))
            })
            .max_by_key(|(login, _)| expiry(login))
            .ok_or_else(|| auth_error(format!("Antigravity is not signed in: {AGY_HINT}")))
    }

    fn gemini_dir(&self) -> PathBuf {
        self.cfg().cache_dir().join("acp-home").join(&self.agent.id)
    }

    /// A home whose `.gemini` is saddler's own gemini dir: `agy models` has no
    /// `--gemini-dir`.
    fn gemini_home(&self) -> Result<PathBuf, ProviderError> {
        let home = self.gemini_dir().with_extension("home");
        let target = Path::new("..").join(&self.agent.id);
        let made = std::fs::create_dir_all(&home)
            .and_then(|()| std::os::unix::fs::symlink(target, home.join(".gemini")));
        match made {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(ProviderError::failed(
                format!("antigravity: {}: {e}", home.display()),
            )),
            _ => Ok(home),
        }
    }

    async fn signed(&self, stale: Option<&Credential>) -> Result<Credential, ProviderError> {
        let _one = self.refreshing.lock().await;
        let (login, own) = self.read_antigravity().await?;
        let mut cred = bearer(&login);
        if stale == Some(&cred) || expiry(&login) < chrono::Utc::now().timestamp() + AGY_MARGIN {
            let cfg = self.cfg();
            let bin = cfg.locate().unwrap_or_else(|_| (&cfg.agent.bin).into());
            let mut cmd = tokio::process::Command::new(bin);
            cmd.arg("models").envs(cfg.agent.env.iter().cloned());
            if own {
                cmd.env("HOME", self.gemini_home()?);
            }
            for key in &cfg.env_scrub {
                cmd.env_remove(key);
            }
            run_refresh("antigravity", cmd).await;
            cred = bearer(&self.read_antigravity().await?.0);
        }
        unless_refused(cred, stale, AGY_HINT)
    }
}

#[async_trait::async_trait]
impl RemoteAuth for Antigravity {
    fn routes(&self) -> Vec<Route> {
        AGY_ROUTES.to_vec()
    }

    async fn stand_ins(&self) -> Result<StandIns, ProviderError> {
        let (real, _) = self.0.read_antigravity().await?;
        // Without `unified`, model calls with a unified sign-in's token fail.
        let content = json!({
            "token": {
                "access_token": AGY_STAND_IN,
                "token_type": "Bearer",
                "refresh_token": "1//standin-saddler",
                "expiry": NEVER,
            },
            "auth_method": real["auth_method"],
            "unified": real["unified"],
            "id_token_email": "standin@example.com",
        });
        Ok(StandIns {
            files: vec![StandInFile {
                path: format!(".gemini/{AGY_TOKEN}"),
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
        admit(AGY_ROUTES, route)?;
        let (p, stale) = (Arc::clone(&self.0), stale.cloned());
        to_end(async move { p.signed(stale.as_ref()).await }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::{AcpAgent, AcpConfig, builtin_agent};
    use crate::remote_auth::tests::{Logs, write_script};

    /// A ChatGPT login with a fixed token, or failing.
    #[derive(Default)]
    struct ChatGpt(Option<ErrorKind>);

    #[async_trait::async_trait]
    impl RemoteAuth for ChatGpt {
        fn routes(&self) -> Vec<Route> {
            vec![CHATGPT_RESPONSES]
        }
        async fn stand_ins(&self) -> Result<StandIns, ProviderError> {
            Ok(StandIns::default())
        }
        async fn credential(
            &self,
            route: &Route,
            _: Option<&Credential>,
        ) -> Result<Credential, ProviderError> {
            admit(&self.routes(), route)?;
            if let Some(kind) = self.0 {
                return Err(ProviderError::new(kind, "no token"));
            }
            let mut c = Credential::bearer("chatgpt-real", "chatgpt-stand-in");
            c.headers
                .push(("chatgpt-account-id".into(), "acct-1".into()));
            Ok(c)
        }
    }

    fn opencode(dir: &Path, chatgpt: Option<Arc<dyn RemoteAuth>>) -> Option<Arc<dyn RemoteAuth>> {
        let mut agent = builtin_agent("opencode").unwrap();
        agent.env = vec![("XDG_DATA_HOME".into(), dir.to_string_lossy().into_owned())];
        Arc::new(AcpProvider::new(AcpConfig {
            agent,
            ..Default::default()
        }))
        .remote_auth(chatgpt)
    }

    #[tokio::test]
    async fn opencode_signs_in_with_chatgpt_and_its_own_zen_key() {
        let dir = tempfile::tempdir().unwrap();
        let l = opencode(dir.path(), Some(Arc::new(ChatGpt::default()))).unwrap();
        let s = l.stand_ins().await.unwrap();
        assert_eq!(s.files[0].path, ".local/share/opencode/auth.json");
        let got: Value = serde_json::from_slice(&s.files[0].content).unwrap();
        assert_eq!(got["openai"]["access"], "chatgpt-stand-in");
        assert_eq!(got["openai"]["accountId"], "acct-1");
        assert!(got.get("opencode").is_none());
        let zen = &OPENCODE_ROUTES[0];
        let e = l.credential(zen, None).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Auth);

        std::fs::create_dir(dir.path().join("opencode")).unwrap();
        std::fs::write(
            dir.path().join("opencode/auth.json"),
            r#"{"opencode":{"type":"api","key":"sk-zen-real"}}"#,
        )
        .unwrap();
        let c = l.credential(zen, None).await.unwrap();
        assert_eq!(c.stand_in, ZEN_STAND_IN);
        assert_eq!(
            c.headers,
            [("authorization".into(), "Bearer sk-zen-real".into())]
        );
        let s = l.stand_ins().await.unwrap();
        let text = String::from_utf8(s.files[0].content.clone()).unwrap();
        assert!(
            text.contains(ZEN_STAND_IN) && !text.contains("real"),
            "{text}"
        );

        let e = l.credential(zen, Some(&c)).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Auth, "a refused key has no successor");
        assert!(!format!("{e:?}").contains("sk-zen-real"));
        for r in [&OPENCODE_ROUTES[3], &CHATGPT_RESPONSES] {
            assert!(l.credential(r, None).await.is_err(), "{r:?}");
        }
    }

    #[tokio::test]
    async fn no_login_gives_no_stand_in() {
        let dir = tempfile::tempdir().unwrap();
        for kind in [ErrorKind::Auth, ErrorKind::Transient] {
            let l = opencode(dir.path(), Some(Arc::new(ChatGpt(Some(kind))))).unwrap();
            assert_eq!(l.stand_ins().await.unwrap_err().kind, kind);
        }
        let l = opencode(dir.path(), None).unwrap();
        assert_eq!(l.stand_ins().await.unwrap_err().kind, ErrorKind::Auth);
        let grok = Arc::new(AcpProvider::new(AcpConfig {
            agent: builtin_agent("grok").unwrap(),
            ..Default::default()
        }));
        assert!(grok.remote_auth(None).is_none());
    }

    #[test]
    fn only_what_a_turn_needs_is_admitted() {
        let list = |routes: &[Route]| -> Vec<_> {
            routes
                .iter()
                .map(|r| format!("{} {}{}", r.method, r.host, r.path))
                .collect()
        };
        assert_eq!(
            list(OPENCODE_ROUTES),
            [
                "POST opencode.ai/zen/v1/*",
                "POST opencode.ai/zen/go/v1/*",
                "POST opencode.ai/inference/*",
                "GET models.opencode.ai/api.json",
            ]
        );
        assert_eq!(
            list(AGY_ROUTES),
            [
                "POST daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist",
                "POST daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent",
                "POST daily-cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels",
                "POST daily-cloudcode-pa.googleapis.com/v1internal:fetchUserInfo",
                "POST daily-cloudcode-pa.googleapis.com/v1internal:fetchAdminControls",
                "POST daily-cloudcode-pa.googleapis.com/v1internal:listExperiments",
                "GET www.googleapis.com/oauth2/v2/userinfo",
            ]
        );
    }

    fn save(file: &Path, token: &str, expiry: &str) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let login = json!({
            "token": {
                "access_token": format!("ya29.real-{token}"),
                "token_type": "Bearer",
                "refresh_token": "1//real",
                "expiry": expiry,
            },
            "auth_method": "consumer",
            "unified": true,
            "id_token_email": "me@real.example",
        });
        std::fs::write(file, login.to_string()).unwrap();
    }

    /// Antigravity with its login in saddler's gemini dir, which expires after
    /// any on this machine; `agy` runs `script` next to it, by way of its home.
    fn antigravity(dir: &Path, script: &str) -> (Arc<dyn RemoteAuth>, PathBuf) {
        let file = dir.join("acp-home/antigravity").join(AGY_TOKEN);
        save(&file, "1", "2199-01-01T00:00:00Z");
        let bin = dir.join("agy");
        write_script(
            &bin,
            &format!(
                "#!/bin/sh\ncd \"$HOME/.gemini/antigravity-cli\"\necho \"$@\" >> ran\n{script}\n"
            ),
        );
        let p = Arc::new(AcpProvider::new(AcpConfig {
            agent: AcpAgent {
                env: Vec::new(),
                ..builtin_agent("antigravity").unwrap()
            },
            bin: Some(bin),
            cache_dir: Some(dir.to_owned()),
            ..Default::default()
        }));
        (p.remote_auth(None).unwrap(), file)
    }

    #[tokio::test]
    async fn an_antigravity_stand_in_keeps_its_kind_and_none_of_the_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let (l, file) = antigravity(dir.path(), "");
        let s = l.stand_ins().await.unwrap();
        assert_eq!(s.files[0].path, format!(".gemini/{AGY_TOKEN}"));
        let got: Value = serde_json::from_slice(&s.files[0].content).unwrap();
        assert!(!got.to_string().contains("real"), "{got}");
        let real: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(keys(&got), keys(&real));
        assert_eq!(keys(&got["token"]), keys(&real["token"]));
        assert_eq!(got["auth_method"], "consumer");
        assert_eq!(got["unified"], true);
        assert_eq!(expiry(&got), 4_102_444_800);
        let c = l.credential(&AGY_ROUTES[0], None).await.unwrap();
        assert_eq!(got["token"]["access_token"], c.stand_in);
        assert_eq!(
            c.headers,
            [("authorization".into(), "Bearer ya29.real-1".into())]
        );
    }

    #[tokio::test]
    async fn a_refused_antigravity_login_is_refreshed_once() {
        let dir = tempfile::tempdir().unwrap();
        let (l, file) = antigravity(
            dir.path(),
            "sed s/real-1/real-2/ antigravity-oauth-token > new && mv new antigravity-oauth-token",
        );
        let old = l.credential(&AGY_ROUTES[0], None).await.unwrap();
        let (a, b) = tokio::join!(
            l.credential(&AGY_ROUTES[0], Some(&old)),
            l.credential(&AGY_ROUTES[0], Some(&old))
        );
        assert_eq!(a.unwrap().headers[0].1, "Bearer ya29.real-2");
        assert_eq!(b.unwrap().headers[0].1, "Bearer ya29.real-2");
        let ran = std::fs::read_to_string(file.with_file_name("ran")).unwrap();
        assert_eq!(ran, "models\n");
    }

    #[tokio::test]
    async fn a_failed_antigravity_refresh_logs_no_token() {
        let dir = tempfile::tempdir().unwrap();
        let (l, _) = antigravity(dir.path(), "cat antigravity-oauth-token >&2; exit 1");
        let (logs, _guard) = Logs::capture();
        let old = l.credential(&AGY_ROUTES[0], None).await.unwrap();
        let e = l.credential(&AGY_ROUTES[0], Some(&old)).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Auth);
        let text = logs.text();
        assert!(text.contains("refreshing the login"), "{text}");
        assert!(!format!("{text}{e:?}").contains("real"), "{text}");
    }

    #[test]
    fn the_slot_in_use_is_read_first() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(slots(dir.path()), ["", "-unified"]);
        std::fs::write(dir.path().join("antigravity-unified-session"), "").unwrap();
        assert_eq!(slots(dir.path()), ["-unified", ""]);
    }
}
