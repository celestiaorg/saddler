//! Sign-in and refresh against a local OAuth server that signs its ID tokens.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::{KeyPair, KeySize};
use aws_lc_rs::signature::{KeyPair as _, RSA_PKCS1_SHA256};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use parking_lot::Mutex;
use saddler_core::{ErrorKind, Problem, Provider, TurnContext, TurnRequest};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::auth::{AuthFile, CLIENT_ID, Credentials};
use super::*;
use crate::compatible::tests::http::{Seen, serve};
use crate::compatible::{CompatibleConfig, CompatibleHarness, CompatibleProvider};

type Pairs = Vec<(String, String)>;

fn get(pairs: &[(String, String)], k: &str) -> String {
    pairs
        .iter()
        .find(|(key, _)| key == k)
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

fn pairs(url: &str) -> Pairs {
    let url = reqwest::Url::parse(url).unwrap();
    url.query_pairs().into_owned().collect()
}

/// `n` and `e` of a DER `RSAPublicKey` (`SEQUENCE { INTEGER, INTEGER }`).
fn rsa_public_numbers(der: &[u8]) -> (&[u8], &[u8]) {
    fn tlv(b: &[u8]) -> (&[u8], &[u8]) {
        let (len, off) = match b[1] {
            l if l < 0x80 => (l as usize, 2),
            l => {
                let n = (l & 0x7f) as usize;
                let len = b[2..2 + n].iter().fold(0, |a, &x| a << 8 | x as usize);
                (len, 2 + n)
            }
        };
        (&b[off..off + len], &b[off + len..])
    }
    let (seq, _) = tlv(der);
    let (n, rest) = tlv(seq);
    (n, tlv(rest).0)
}

#[derive(Default)]
struct Knobs {
    challenge: String,
    redirect: String,
    subject: String,
    workspace: String,
    token_fault: &'static str,
    /// The refresh answer carries an ID token for this subject.
    refresh_subject: &'static str,
    /// How long the server sits on a refresh it has already done.
    refresh_delay: Duration,
    pending_statuses: Vec<u16>,
    device_failure: u16,
}

struct Server {
    key: KeyPair,
    knobs: Mutex<Knobs>,
    exchanges: AtomicUsize,
    refreshes: AtomicUsize,
    polls: AtomicUsize,
}

impl Server {
    fn id_token(&self, issuer: &str, subject: &str, workspace: &str, fault: &str) -> String {
        let mut claims = json!({"iss": issuer, "aud": CLIENT_ID, "sub": subject,
            "email": "person@example.com", "exp": Utc::now().timestamp() + 3600,
            "https://api.openai.com/auth": {"chatgpt_account_id": workspace}});
        match fault {
            "issuer" => claims["iss"] = "https://wrong.invalid".into(),
            "audience" => claims["aud"] = "wrong-client".into(),
            "expired" => claims["exp"] = (Utc::now().timestamp() - 60).into(),
            "account" => claims["https://api.openai.com/auth"] = Value::Null,
            _ => {}
        }
        let b64 = |v: &Value| URL_SAFE_NO_PAD.encode(v.to_string());
        let head = json!({"alg": "RS256", "kid": "test-key"});
        let mut signed = format!("{}.{}", b64(&head), b64(&claims));
        let mut sig = vec![0u8; self.key.public_modulus_len()];
        self.key
            .sign(
                &RSA_PKCS1_SHA256,
                &SystemRandom::new(),
                signed.as_bytes(),
                &mut sig,
            )
            .unwrap();
        if fault == "signature" {
            claims["sub"] = "forged".into();
            signed = format!("{}.{}", b64(&head), b64(&claims));
        }
        format!("{signed}.{}", URL_SAFE_NO_PAD.encode(sig))
    }

    fn answer(&self, r: &Seen) -> (u16, Value) {
        let issuer = format!("http://{}", r.header("host"));
        let body: Value = serde_json::from_str(&r.body).unwrap_or_default();
        let k = self.knobs.lock();
        match r.path.as_str() {
            "/.well-known/jwks.json" => {
                let (n, e) = rsa_public_numbers(self.key.public_key().as_ref());
                let key = json!({"kid": "test-key", "kty": "RSA", "alg": "RS256", "use": "sig",
                    "n": URL_SAFE_NO_PAD.encode(n), "e": URL_SAFE_NO_PAD.encode(e)});
                (200, json!({"keys": [key]}))
            }
            "/oauth/token" => {
                let form = pairs(&format!("http://x/?{}", r.body));
                assert_eq!(get(&form, "client_id"), CLIENT_ID);
                if get(&form, "grant_type") == "refresh_token" {
                    self.refreshes.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(get(&form, "refresh_token"), "refresh-one", "token reused");
                    std::thread::sleep(k.refresh_delay);
                    let mut out = json!({"access_token": "access-two",
                        "refresh_token": "refresh-two", "id_token": null, "expires_in": 3600});
                    if !k.refresh_subject.is_empty() {
                        out["id_token"] = self
                            .id_token(&issuer, k.refresh_subject, &k.workspace, "")
                            .into();
                    }
                    return (200, out);
                }
                self.exchanges.fetch_add(1, Ordering::SeqCst);
                let verifier = get(&form, "code_verifier");
                let redirect = get(&form, "redirect_uri");
                if get(&form, "code") == "device-code" {
                    assert_eq!(verifier, "device-verifier");
                    assert_eq!(redirect, format!("{issuer}/deviceauth/callback"));
                } else {
                    let sum = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier));
                    assert_eq!((sum, redirect), (k.challenge.clone(), k.redirect.clone()));
                }
                let id = self.id_token(&issuer, &k.subject, &k.workspace, k.token_fault);
                (
                    200,
                    json!({"access_token": "access-one", "refresh_token": "refresh-one",
                        "id_token": id}),
                )
            }
            "/api/accounts/deviceauth/usercode" => {
                assert_eq!(body["client_id"], CLIENT_ID);
                (
                    200,
                    json!({"device_auth_id": "private-device-id", "user_code": "ABCD-1234",
                        "interval": "1"}),
                )
            }
            "/api/accounts/deviceauth/token" => {
                assert_eq!(body["device_auth_id"], "private-device-id");
                assert_eq!(body["user_code"], "ABCD-1234");
                let n = self.polls.fetch_add(1, Ordering::SeqCst);
                if k.device_failure != 0 {
                    return (k.device_failure, Value::Null);
                }
                match k.pending_statuses.get(n) {
                    Some(status) => (*status, Value::Null),
                    None => (
                        200,
                        json!({"authorization_code": "device-code",
                            "code_verifier": "device-verifier"}),
                    ),
                }
            }
            path if path.starts_with("/models?client_version=") => {
                assert_eq!(r.header("chatgpt-account-id"), k.workspace);
                assert_eq!(r.header("originator"), "test-app");
                let agents = r.headers.iter();
                let agents = agents.filter(|(h, _)| h.eq_ignore_ascii_case("user-agent"));
                assert_eq!(agents.count(), 1);
                if r.header("authorization") != "Bearer access-two" {
                    return (401, Value::Null);
                }
                (
                    200,
                    json!({"models": [
                        {"slug": "gpt-b", "display_name": "GPT B", "visibility": "list"},
                        {"slug": "internal", "display_name": "Internal", "visibility": "hide"},
                        {"slug": "gpt-a", "visibility": "list"},
                    ]}),
                )
            }
            _ => (404, Value::Null),
        }
    }
}

struct Fixture {
    login: ChatGptLogin,
    server: Arc<Server>,
    dir: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        Self::with(|_| {}).await
    }

    async fn with(tune: impl FnOnce(&mut Auth)) -> Self {
        let server = Arc::new(Server {
            key: KeyPair::generate(KeySize::Rsa2048).unwrap(),
            knobs: Mutex::new(Knobs {
                subject: "user-one".into(),
                workspace: "workspace-one".into(),
                ..Default::default()
            }),
            exchanges: AtomicUsize::new(0),
            refreshes: AtomicUsize::new(0),
            polls: AtomicUsize::new(0),
        });
        let s = Arc::clone(&server);
        let (issuer, _) = serve(move |_, r| {
            let (status, body) = s.answer(r);
            (status, "application/json", body.to_string())
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let mut auth = Auth::new(ChatGptConfig {
            originator: "test-app".into(),
            issuer,
            ..ChatGptConfig::new(dir.path().join("data/chatgpt-auth.json"))
        });
        auth.models_url = format!("{}/models?client_version=1", auth.cfg.issuer);
        auth.callback_ports = vec![0];
        auth.poll_margin = Duration::ZERO;
        tune(&mut auth);
        Self {
            login: ChatGptLogin {
                auth: Arc::new(auth),
            },
            server,
            dir,
        }
    }

    async fn start(&self, account: Option<&str>) -> (ChatGptSignIn, Pairs) {
        let login = self.login.start_login(account).await.unwrap();
        let q = pairs(&login.auth_url);
        let mut k = self.server.knobs.lock();
        k.challenge = get(&q, "code_challenge");
        k.redirect = get(&q, "redirect_uri");
        (login, q)
    }

    async fn callback(&self, q: &[(String, String)], state: &str) -> u16 {
        let params = [("state", state), ("code", "test-code")];
        let url = reqwest::Url::parse_with_params(&get(q, "redirect_uri"), params).unwrap();
        reqwest::get(url).await.unwrap().status().as_u16()
    }

    /// Signs in with the browser flow; returns the account id.
    async fn connect(&self) -> String {
        let (login, q) = self.start(None).await;
        self.callback(&q, &get(&q, "state")).await;
        let status = self.login.wait_login(&login.login_id).await.unwrap();
        status.account.unwrap().id
    }

    fn file(&self) -> AuthFile {
        self.login.auth.read().unwrap()
    }

    fn expire(&self, id: &str) {
        let mut file = self.file();
        file.account(id).unwrap().expires_at = Utc::now() - chrono::Duration::seconds(1);
        self.login.auth.write(&file).unwrap();
    }

    fn refreshes(&self) -> usize {
        self.server.refreshes.load(Ordering::SeqCst)
    }
}

async fn workspace_of(auth: &dyn Authorize) -> String {
    let mut h = HeaderMap::new();
    auth.authorize(&mut h).await.unwrap();
    h["ChatGPT-Account-Id"].to_str().unwrap().to_owned()
}

#[tokio::test]
async fn browser_login() {
    let f = Fixture::new().await;
    let (login, q) = f.start(None).await;
    for (k, v) in [
        ("client_id", CLIENT_ID),
        ("scope", "openid profile email offline_access"),
        ("originator", "test-app"),
        ("codex_cli_simplified_flow", "true"),
        ("id_token_add_organizations", "true"),
    ] {
        assert_eq!(get(&q, k), v, "{k}");
    }
    let redirect = reqwest::Url::parse(&get(&q, "redirect_uri")).unwrap();
    assert_eq!(redirect.host_str(), Some("localhost"));
    assert_eq!(redirect.path(), "/auth/callback");
    assert!(
        f.login.start_login(None).await.is_err(),
        "two sign-ins at once"
    );
    assert_eq!(f.callback(&q, "wrong-state").await, 400);
    assert_eq!(f.server.exchanges.load(Ordering::SeqCst), 0);
    assert_eq!(f.callback(&q, &get(&q, "state")).await, 200);
    let status = f.login.wait_login(&login.login_id).await.unwrap();
    let account = status.account.clone().unwrap();
    assert_eq!(account.email, "person@example.com");
    assert_eq!(status.accounts, std::slice::from_ref(&account));
    let access = f.login.access(None).await.unwrap();
    assert_eq!(access.access_token, "access-one");
    assert_eq!(access.workspace_id, "workspace-one");
    let public = format!("{status:?} {access:?}");
    assert!(
        !public.contains("access-one") && !public.contains("refresh-one"),
        "{public}"
    );

    let restarted = ChatGptLogin::new(f.login.auth.cfg.clone());
    assert_eq!(restarted.access(None).await.unwrap(), access);

    let (login, again) = f.start(Some(&account.id)).await;
    assert_eq!(get(&again, "login_hint"), "person@example.com");
    assert_ne!(get(&again, "state"), get(&q, "state"));
    assert_ne!(get(&again, "code_challenge"), get(&q, "code_challenge"));
    f.login.cancel_login(&login.login_id).await;
    assert!(f.login.start_login(Some("unknown")).await.is_err());
}

/// The app signs in through the provider, as with any other harness.
#[tokio::test]
async fn the_compatible_provider_signs_in() {
    let f = Fixture::new().await;
    let p = CompatibleHarness::new(CompatibleConfig {
        provider: CompatibleProvider {
            id: "chatgpt".into(),
            base_url: "http://127.0.0.1:1".into(),
            models: vec![Default::default()],
            ..Default::default()
        },
        ..Default::default()
    });
    assert!(!p.caps().browser_login);
    assert_eq!(
        p.start_login().await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    let auth = Arc::clone(&f.login.auth);
    let p = p.with_chatgpt(Arc::new(ChatGptLogin { auth }));
    let p: &dyn Provider = &p;
    assert!(p.caps().browser_login);
    let st = p.status().await;
    assert_eq!(
        (st.authenticated, st.problem),
        (false, Some(Problem::NotSignedIn))
    );
    let l = p.start_login().await.unwrap();
    p.cancel_login(&l.login_id).await;
    assert!(p.wait_login(&l.login_id).await.is_err());
    let l = p.start_login().await.unwrap();
    let q = pairs(&l.auth_url);
    {
        let mut k = f.server.knobs.lock();
        k.challenge = get(&q, "code_challenge");
        k.redirect = get(&q, "redirect_uri");
    }
    f.callback(&q, &get(&q, "state")).await;
    let st = p.wait_login(&l.login_id).await.unwrap();
    assert!(st.authenticated && st.error.is_empty(), "{st:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn auth_file_is_private_and_keeps_its_format() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = Fixture::new().await;
    let id = f.connect().await;
    let path = &f.login.auth.cfg.auth_file;
    let mode = std::fs::metadata(path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(
        std::fs::read_dir(f.dir.path().join("data"))
            .unwrap()
            .count(),
        1,
        "left a temp file behind"
    );
    let mut v: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let a = v["accounts"][0].as_object_mut().unwrap();
    assert!(a.remove("expiresAt").unwrap().is_string());
    assert!(a.remove("idToken").unwrap().is_string());
    assert_eq!(
        v,
        json!({"active": id, "accounts": [{"id": id, "email": "person@example.com",
            "subject": "user-one", "clientId": CLIENT_ID, "chatgptAccountId": "workspace-one",
            "accessToken": "access-one", "refreshToken": "refresh-one"}]})
    );
}

#[tokio::test]
async fn a_busy_callback_port_falls_through_to_the_next() {
    let busy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = busy.local_addr().unwrap().port();
    let f = Fixture::with(|a| a.callback_ports = vec![port, 0]).await;
    let (_, q) = f.start(None).await;
    let redirect = reqwest::Url::parse(&get(&q, "redirect_uri")).unwrap();
    assert_ne!(redirect.port(), Some(port));
    f.login.shutdown().await;
}

#[tokio::test]
async fn device_login_needs_no_listener() {
    let f = Fixture::with(|a| a.callback_ports = Vec::new()).await;
    f.server.knobs.lock().pending_statuses = vec![403, 503, 404];
    let login = f.login.start_device_login(None).await.unwrap();
    assert_eq!(login.auth_url, f.login.auth.url("/codex/device"));
    assert_eq!(login.user_code, "ABCD-1234");
    assert!(!format!("{login:?}").contains("private-device-id"));
    let status = f.login.wait_login(&login.login_id).await.unwrap();
    assert!(status.account.is_some());
    assert_eq!(f.server.polls.load(Ordering::SeqCst), 4);
    assert_eq!(f.server.exchanges.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn login_validates_identity() {
    let f = Fixture::new().await;
    for fault in ["signature", "issuer", "audience", "expired", "account"] {
        f.server.knobs.lock().token_fault = fault;
        let (login, q) = f.start(None).await;
        f.callback(&q, &get(&q, "state")).await;
        let err = f.login.wait_login(&login.login_id).await.unwrap_err();
        assert_eq!(err.kind, ErrorKind::Auth, "{fault}");
        assert_eq!(
            f.login.status().unwrap(),
            ChatGptStatus::default(),
            "{fault}"
        );
    }
}

#[tokio::test]
async fn refresh_runs_once_and_is_saved() {
    let f = Fixture::new().await;
    let id = f.connect().await;
    f.expire(&id);
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let auth = Arc::clone(&f.login.auth);
        set.spawn(async move { auth.access(None, None).await });
    }
    while let Some(r) = set.join_next().await {
        assert_eq!(r.unwrap().unwrap().access_token, "access-two");
    }
    assert_eq!(f.refreshes(), 1);
    assert_eq!(f.file().account(&id).unwrap().refresh_token, "refresh-two");
}

#[tokio::test]
async fn a_rejected_token_is_refreshed_once() {
    let f = Fixture::new().await;
    f.connect().await;
    for _ in 0..2 {
        let a = f.login.access(Some("access-one")).await.unwrap();
        assert_eq!(a.access_token, "access-two");
    }
    assert_eq!(f.refreshes(), 1);
}

#[tokio::test]
async fn models_lists_what_the_account_may_pick() {
    let url = Auth::new(ChatGptConfig::new("unused")).models_url;
    assert!(url.starts_with("https://chatgpt.com/backend-api/codex/models?client_version="));
    let f = Fixture::new().await;
    assert_eq!(f.login.models().await.unwrap_err().kind, ErrorKind::Auth);
    f.connect().await;
    let models = f.login.models().await.unwrap();
    let models: Vec<_> = models.iter().map(|m| (&*m.id, &*m.label)).collect();
    assert_eq!(models, [("gpt-b", "GPT B"), ("gpt-a", "gpt-a")]);
    assert_eq!(f.refreshes(), 1, "the refused token is refreshed once");
}

/// OpenAI may refuse a token before it expires.
#[tokio::test]
async fn a_turn_refreshes_a_refused_token_once() {
    for accepted in ["Bearer access-two", "Bearer other"] {
        let f = Fixture::new().await;
        f.connect().await;
        let (base, seen) = serve(move |_, r| {
            if r.header("Authorization") != accepted {
                return (401, "text/plain", "refused".into());
            }
            let body = json!({"id": "r1", "status": "completed", "output": [{"type": "message",
                "role": "assistant", "content": [{"type": "output_text", "text": "done"}]}]});
            (200, "application/json", body.to_string())
        })
        .await;
        let auth = Arc::clone(&f.login.auth);
        let harness = CompatibleHarness::new(CompatibleConfig {
            provider: CompatibleProvider {
                id: "chatgpt".into(),
                base_url: base,
                ..Default::default()
            },
            ..Default::default()
        })
        .with_chatgpt(Arc::new(ChatGptLogin { auth }));
        let req = TurnRequest {
            model: "gpt-5".into(),
            prompt: "go".into(),
            ..Default::default()
        };
        let cx = TurnContext::new(CancellationToken::new(), Arc::new(|_| {}));
        let res = harness.run_turn(req, cx).await;
        match accepted {
            "Bearer access-two" => assert_eq!(res.unwrap().text, "done"),
            _ => assert_eq!(res.unwrap_err().kind, ErrorKind::Auth),
        }
        let seen = seen.lock();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].header("Authorization"), "Bearer access-one");
        assert_eq!(seen[1].header("Authorization"), "Bearer access-two");
        assert_eq!(seen[0].body, seen[1].body);
        assert_eq!(f.refreshes(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refresh_outlives_its_caller() {
    let f = Fixture::new().await;
    let id = f.connect().await;
    f.expire(&id);
    f.server.knobs.lock().refresh_delay = Duration::from_millis(300);
    tokio::select! {
        _ = f.login.access(None) => panic!("the refresh was not interrupted"),
        _ = async {
            while f.refreshes() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => {}
    }
    f.login.shutdown().await;
    assert_eq!(f.file().account(&id).unwrap().refresh_token, "refresh-two");
    assert!(
        f.login.access(None).await.is_err(),
        "gave a token after shutdown"
    );
}

#[tokio::test]
async fn refresh_checks_the_account() {
    for (subject, ok) in [("user-one", true), ("user-two", false)] {
        let f = Fixture::new().await;
        let id = f.connect().await;
        f.expire(&id);
        f.server.knobs.lock().refresh_subject = subject;
        assert_eq!(f.login.access(None).await.is_ok(), ok, "{subject}");
    }
}

#[tokio::test]
async fn a_turn_stays_on_its_account() {
    let f = Fixture::new().await;
    let one = f.connect().await;
    let turn = f.login.for_turn().unwrap();
    assert_eq!(workspace_of(&*turn).await, "workspace-one");
    f.server.knobs.lock().workspace = "workspace-two".into();
    let two = f.connect().await;
    assert_ne!(one, two);
    assert_eq!(f.login.status().unwrap().accounts.len(), 2);
    assert_eq!(workspace_of(&*turn).await, "workspace-one");
    assert_eq!(workspace_of(&f.login).await, "workspace-two");

    let mut file = f.file();
    file.active = one;
    f.login.auth.write(&file).unwrap();
    let auth = Arc::clone(&f.login.auth);
    let (base, seen) = serve(move |n, _| {
        let body = if n == 0 {
            let mut file = auth.read().unwrap();
            file.active.clone_from(&two);
            auth.write(&file).unwrap();
            json!({"id": "r1", "status": "completed", "output": [{"type": "function_call",
                "id": "fc_1", "call_id": "call_1", "name": "Read", "arguments": "{}"}]})
        } else {
            json!({"id": "r2", "status": "completed", "output": [{"type": "message",
                "role": "assistant", "content": [{"type": "output_text", "text": "done"}]}]})
        };
        (200, "application/json", body.to_string())
    })
    .await;
    let auth = Arc::clone(&f.login.auth);
    let harness = CompatibleHarness::new(CompatibleConfig {
        provider: CompatibleProvider {
            id: "chatgpt".into(),
            base_url: base,
            ..Default::default()
        },
        ..Default::default()
    })
    .with_chatgpt(Arc::new(ChatGptLogin { auth }));
    for _ in 0..2 {
        let req = TurnRequest {
            model: "gpt-5".into(),
            prompt: "go".into(),
            ..Default::default()
        };
        let cx = TurnContext::new(CancellationToken::new(), Arc::new(|_| {}));
        assert_eq!(harness.run_turn(req, cx).await.unwrap().text, "done");
    }
    let used: Vec<String> = seen
        .lock()
        .iter()
        .map(|s| s.header("ChatGPT-Account-Id"))
        .collect();
    assert_eq!(used, ["workspace-one", "workspace-one", "workspace-two"]);
    let first = seen.lock()[0].clone();
    assert_eq!(first.header("Authorization"), "Bearer access-one");
    assert_eq!(first.header("Originator"), "test-app");
}

#[cfg(feature = "remote-auth")]
#[tokio::test]
async fn a_sandbox_gets_a_stand_in_and_the_proxy_the_token() {
    let f = Fixture::new().await;
    let remote = f.login.remote_auth("app/chatgpt.json");
    let e = remote.stand_ins().await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Auth, "{e}");

    f.connect().await;
    let stand_ins = remote.stand_ins().await.unwrap();
    let file = &stand_ins.files[0];
    assert_eq!(file.path, "app/chatgpt.json");
    let text = std::str::from_utf8(&file.content).unwrap();
    for real in ["access-one", "refresh-one", "person@", "user-one"] {
        assert!(!text.contains(real), "{real} in {text}");
    }

    let sandbox = tempfile::tempdir().unwrap();
    let auth_file = sandbox.path().join("chatgpt.json");
    std::fs::write(&auth_file, &file.content).unwrap();
    let inside = ChatGptLogin::new(ChatGptConfig::new(auth_file));
    let sent = inside.access(None).await.unwrap();
    let route = &remote.routes()[0];
    let old = remote.credential(route, None).await.unwrap();
    assert_eq!(sent.access_token, old.stand_in);
    assert_eq!(sent.workspace_id, "workspace-one");
    assert_eq!(old.headers[0].1, "Bearer access-one");
    // Offline: a stand-in has nothing to refresh with.
    let e = inside.access(Some(&old.stand_in)).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Auth, "{e}");

    f.server.knobs.lock().workspace = "workspace-two".into();
    f.connect().await;
    for _ in 0..2 {
        let new = remote.credential(route, Some(&old)).await.unwrap();
        assert_eq!(new.headers[0].1, "Bearer access-two");
        assert_eq!(new.headers[1].1, "workspace-one");
        assert_eq!(new.stand_in, old.stand_in);
    }
    assert_eq!(f.refreshes(), 1);
}

#[tokio::test]
async fn logout_keeps_the_account_without_tokens() {
    let f = Fixture::new().await;
    let id = f.connect().await;
    let (login, _) = f.start(None).await;
    f.login.logout().await.unwrap();
    assert!(f.login.wait_login(&login.login_id).await.is_err());
    let status = f.login.status().unwrap();
    assert!(status.account.is_none());
    assert_eq!(status.accounts[0].id, id);
    assert_eq!(
        f.login.access(None).await.unwrap_err().kind,
        ErrorKind::Auth
    );
    let raw = std::fs::read_to_string(&f.login.auth.cfg.auth_file).unwrap();
    assert!(!raw.contains("access-one") && !raw.contains("refresh-one"));
}

#[tokio::test]
async fn failed_logins_keep_the_signed_in_account() {
    let f = Fixture::new().await;
    let id = f.connect().await;

    let (login, q) = f.start(None).await;
    f.login.cancel_login("older-attempt").await;
    f.login.cancel_login(&login.login_id).await;
    assert!(f.login.wait_login(&login.login_id).await.is_err());
    assert!(
        reqwest::get(get(&q, "redirect_uri")).await.is_err(),
        "the canceled listener still accepts callbacks"
    );

    let (login, q) = f.start(Some(&id)).await;
    f.server.knobs.lock().subject = "a-different-user".into();
    f.callback(&q, &get(&q, "state")).await;
    assert!(f.login.wait_login(&login.login_id).await.is_err());

    f.server.knobs.lock().pending_statuses = vec![403];
    let login = f.login.start_device_login(None).await.unwrap();
    f.login.cancel_login(&login.login_id).await;
    assert!(f.login.wait_login(&login.login_id).await.is_err());

    f.server.knobs.lock().device_failure = 400;
    let login = f.login.start_device_login(None).await.unwrap();
    assert!(f.login.wait_login(&login.login_id).await.is_err());

    let access = f.login.access(None).await.unwrap();
    assert_eq!(
        (access.account.id, access.access_token.as_str()),
        (id, "access-one")
    );
}

#[tokio::test]
async fn other_clients_credentials_are_ignored() {
    let f = Fixture::new().await;
    let account = Credentials {
        account: ChatGptAccount {
            id: "old".into(),
            ..Default::default()
        },
        client_id: "another-client".into(),
        workspace_id: "workspace-one".into(),
        access_token: "other-token".into(),
        ..Default::default()
    };
    f.login
        .auth
        .write(&AuthFile {
            active: "old".into(),
            accounts: vec![account],
        })
        .unwrap();
    assert_eq!(f.login.status().unwrap(), ChatGptStatus::default());
    assert!(f.login.access(None).await.is_err());
}

#[tokio::test]
async fn errors_do_not_quote_secrets() {
    let (issuer, _) = serve(|_, _| (401, "text/plain", "secret-token-body".into())).await;
    let f = Fixture::with(|a| a.cfg.issuer = issuer).await;
    let err = f.login.auth.exchange(&[]).await.map(drop).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Auth);
    assert!(!err.message.contains("secret"), "{err}");
    std::fs::create_dir(f.dir.path().join("data")).unwrap();
    std::fs::write(
        &f.login.auth.cfg.auth_file,
        r#"{"active":"a","accounts":"secret"}"#,
    )
    .unwrap();
    let err = f.login.status().unwrap_err();
    assert!(!err.message.contains("secret"), "{err}");
}
