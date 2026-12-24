//! Sign-in, session and key tests against a local fake of Cursor's auth API.

use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

use super::*;
use crate::cursor::testserver::{TestServer, serve};

#[derive(Clone, Debug)]
struct Seen {
    path: String,
    query: String,
    auth: String,
    body: String,
}

type Log = Arc<Mutex<Vec<Seen>>>;

/// A fake answering `(status, body)` per request; the log keeps them all.
async fn fake(
    answer: impl Fn(&Seen) -> (u16, String) + Send + Sync + 'static,
) -> (TestServer, Log) {
    let log: Log = Arc::default();
    let (seen, answer) = (log.clone(), Arc::new(answer));
    let srv = serve(move |req, resp| {
        let (seen, answer) = (seen.clone(), answer.clone());
        async move {
            let (path, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
            let s = Seen {
                path: path.to_owned(),
                query: query.to_owned(),
                auth: req.header("authorization").to_owned(),
                body: String::from_utf8_lossy(&req.body).into_owned(),
            };
            seen.lock().push(s.clone());
            let (status, body) = answer(&s);
            resp.status(status, &body).await;
        }
    })
    .await;
    (srv, log)
}

fn ok(body: &str) -> (u16, String) {
    (200, body.to_owned())
}

fn endpoints(base: &str) -> AuthEndpoints {
    AuthEndpoints {
        poll: format!("{base}/poll"),
        refresh: format!("{base}/refresh"),
        mint_key: format!("{base}/mint"),
        list_keys: format!("{base}/list"),
        revoke_key: format!("{base}/revoke"),
        get_me: format!("{base}/me"),
        ..Default::default()
    }
}

fn events() -> broadcast::Sender<CursorKeyEvent> {
    broadcast::Sender::new(16)
}

fn auth(base: &str, dir: &tempfile::TempDir) -> Arc<Auth> {
    Arc::new(Auth::new(
        dir.path().join("cursor-usage-auth.json"),
        endpoints(base),
        "",
        events(),
    ))
}

fn jwt(claims: &str) -> String {
    format!("x.{}.y", URL_SAFE_NO_PAD.encode(claims))
}

fn query(url: &str, key: &str) -> String {
    reqwest::Url::parse(url)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

const DAY_MS: i64 = 24 * 3600 * 1000;

#[test]
fn pkce_shape() {
    let a = Auth::new(PathBuf::new(), AuthEndpoints::default(), "", events());
    let (p, q) = (a.pkce().unwrap(), a.pkce().unwrap());
    assert!(
        p.url
            .starts_with("https://cursor.com/loginDeepControl?challenge="),
        "{}",
        p.url
    );
    assert!(
        p.url.contains("&mode=login&redirectTarget=sdk&uuid="),
        "{}",
        p.url
    );
    assert_eq!(query(&p.url, "uuid"), p.uuid);
    let verifier = query(p.poll_url.as_str(), "verifier");
    assert_eq!(verifier.len(), 43, "32 bytes, base64url");
    assert_eq!(
        query(&p.url, "challenge"),
        URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
    );
    assert_eq!(query(p.poll_url.as_str(), "uuid"), p.uuid);
    assert!(
        p.poll_url
            .as_str()
            .starts_with("https://api2.cursor.sh/auth/poll?")
    );
    assert!(p.uuid != q.uuid && p.url != q.url);
}

#[test]
fn poll_parsing() {
    let s =
        parse_poll(br#"{"accessToken":" sess ","refreshToken":"r","email":"me@x.io"}"#).unwrap();
    assert_eq!(
        (s.access.as_str(), s.refresh.as_str(), s.email.as_str()),
        ("sess", "r", "me@x.io")
    );
    let s = parse_poll(br#"{"access_token":"sess","refresh_token":"r"}"#).unwrap();
    assert_eq!((s.access.as_str(), s.refresh.as_str()), ("sess", "r"));
    let token = jwt(r#"{"sub":"user_1","email":"jwt@x.io"}"#);
    let s = parse_poll(format!(r#"{{"accessToken":"{token}"}}"#).as_bytes()).unwrap();
    assert_eq!(s.email, "jwt@x.io");
    for pending in [&b"{}"[..], b"null", br#"{"accessToken":""}"#] {
        assert!(parse_poll(pending).is_err());
    }
    assert!(parse_poll(b"not json").is_err());
    assert_eq!(email_from_jwt(&jwt(r#"{"sub":"user_1"}"#)), "");
    assert_eq!(email_from_jwt("opaque"), "");
}

#[test]
fn refresh_windows() {
    let now = 1_787_313_600_000;
    let exp = |ms: i64| jwt(&format!(r#"{{"exp":{}}}"#, ms / 1000));
    assert!(!session_needs_refresh("opaque", now));
    assert!(!session_needs_refresh(&exp(now + 8 * DAY_MS), now));
    assert!(session_needs_refresh(&exp(now + 6 * DAY_MS), now));
    assert!(session_needs_refresh(&exp(1000), now));

    let k = |exp: i64| CursorSession {
        api_key: "crsr_x".into(),
        api_key_expires_at_ms: exp,
        ..Default::default()
    };
    assert!(key_needs_refresh(&CursorSession::default(), now));
    assert!(!key_needs_refresh(&k(0), now), "no expiry recorded");
    assert!(key_needs_refresh(&k(now + 6 * DAY_MS), now));
    assert!(!key_needs_refresh(&k(now + 8 * DAY_MS), now));
}

#[test]
fn masked_keys() {
    assert!(matches_masked_key("crsr_abcdefe5f6", "crsr_...e5f6"));
    assert!(!matches_masked_key("crsr_abcdefe5f6", "crsr_...zzzz"));
    assert!(matches_masked_key("crsr_x", "crsr_x"));
    assert!(!matches_masked_key("crsr_x", "crsr_..."));
    assert!(!matches_masked_key("", "crsr_...e5f6"));
}

/// The file reads and writes byte for byte in the format existing token
/// files use.
#[test]
fn auth_file_round_trip() {
    let existing = r#"{
  "accessToken": "sess",
  "refreshToken": "r",
  "email": "a@b.c",
  "apiKey": "crsr_x",
  "apiKeyExpiresAtMs": 1787313600000,
  "apiKeyId": 7
}"#;
    let s = parse_session(existing.as_bytes()).unwrap();
    assert_eq!(
        s,
        CursorSession {
            access: "sess".into(),
            refresh: "r".into(),
            email: "a@b.c".into(),
            api_key: "crsr_x".into(),
            api_key_expires_at_ms: 1_787_313_600_000,
            api_key_id: 7,
        }
    );
    assert!(parse_session(b"{}").is_err());
    assert!(parse_session(b"null").is_err());

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sub/cursor-usage-auth.json");
    assert_eq!(read_session(&path), None);
    write_session(&path, &s).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), existing);
    assert_eq!(read_session(&path), Some(s));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let bare = CursorSession {
        access: "sess".into(),
        ..Default::default()
    };
    write_session(&path, &bare).unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{\n  \"accessToken\": \"sess\",\n  \"refreshToken\": \"\",\n  \"email\": \"\"\n}"
    );
    remove_session(&path).unwrap();
    remove_session(&path).unwrap();
    assert_eq!(read_session(&path), None);
}

#[tokio::test]
async fn refresh_exchanges_the_refresh_token() {
    let (srv, seen) = fake(|_| ok(r#"{"accessToken":"next"}"#)).await;
    let dir = tempfile::tempdir().unwrap();
    let a = auth(&srv.url, &dir);
    let s = a.refresh("r1").await.unwrap();
    assert_eq!((s.access.as_str(), s.refresh.as_str()), ("next", "r1"));
    let req = seen.lock()[0].clone();
    assert_eq!(
        (req.path.as_str(), req.auth.as_str()),
        ("/refresh", "Bearer r1")
    );
    assert!(a.refresh("").await.is_err());

    let (srv, _) = fake(|_| (401, "nope".into())).await;
    let err = auth(&srv.url, &dir).refresh("r1").await.unwrap_err();
    assert_eq!(err, "HTTP 401: nope");
}

#[tokio::test]
async fn mint_body_and_expiry() {
    let (srv, seen) = fake(|_| ok(r#"{"apiKey":"crsr_minted"}"#)).await;
    let dir = tempfile::tempdir().unwrap();
    let before = now_ms();
    let (key, exp) = auth(&srv.url, &dir).mint("sess").await.unwrap();
    assert_eq!(key, "crsr_minted");
    assert!((before + KEY_TTL_MS..=now_ms() + KEY_TTL_MS).contains(&exp));
    let req = seen.lock()[0].clone();
    assert_eq!(req.auth, "Bearer sess");
    let body: Value = serde_json::from_str(&req.body).unwrap();
    assert_eq!(body["name"], DEFAULT_KEY_NAME);
    assert_eq!(body["expiresAtMs"], exp);

    let named = Auth::new(dir.path().join("f"), endpoints(&srv.url), "Desk", events());
    named.mint("sess").await.unwrap();
    assert!(seen.lock()[1].body.contains(r#""name":"Desk""#));
}

#[tokio::test]
async fn ensure_key_mints_once() {
    let mints = Arc::new(AtomicUsize::new(0));
    let m = mints.clone();
    let (srv, _) = fake(move |r| match r.path.as_str() {
        "/mint" => {
            m.fetch_add(1, Ordering::SeqCst);
            ok(r#"{"apiKey":"crsr_once"}"#)
        }
        _ => ok(r#"{"apiKeys":[]}"#),
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let a = auth(&srv.url, &dir);
    let s = a
        .ensure_key(CursorSession {
            access: "sess".into(),
            ..Default::default()
        })
        .await;
    assert_eq!(s.api_key, "crsr_once");
    assert_eq!(read_session(&a.path).unwrap().api_key, "crsr_once");
    a.ensure_key(s).await;
    assert_eq!(mints.load(Ordering::SeqCst), 1);
}

/// A key near expiry is replaced, saved, and the old one revoked by its
/// recorded id; the new key's id comes from the dashboard list.
#[tokio::test]
async fn rotation_revokes_the_old_key() {
    let (minted, revoked) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (m, r) = (minted.clone(), revoked.clone());
    let (srv, seen) = fake(move |req| match req.path.as_str() {
        "/mint" => {
            m.fetch_add(1, Ordering::SeqCst);
            ok(r#"{"apiKey":"crsr_newkeyXXXX"}"#)
        }
        "/list" => ok(
            r#"{"apiKeys":[{"id":"11","name":"saddler","maskedKey":"crsr_...old1","createdAt":"1"},{"id":"22","name":"saddler","maskedKey":"crsr_...XXXX","createdAt":"2"},{"id":"33","name":"other","maskedKey":"crsr_...XXXX","createdAt":"3"}]}"#,
        ),
        "/revoke" => {
            r.fetch_add(1, Ordering::SeqCst);
            ok("{}")
        }
        _ => (404, String::new()),
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let a = auth(&srv.url, &dir);
    let got = a
        .ensure_key(CursorSession {
            access: "sess".into(),
            api_key: "crsr_oldkeyold1".into(),
            api_key_id: 11,
            api_key_expires_at_ms: now_ms() + 3600 * 1000,
            ..Default::default()
        })
        .await;
    assert_eq!(got.api_key, "crsr_newkeyXXXX");
    assert_eq!(got.api_key_id, 22, "the newest of our name");
    assert_eq!(
        (
            minted.load(Ordering::SeqCst),
            revoked.load(Ordering::SeqCst)
        ),
        (1, 1)
    );
    let revoke = seen
        .lock()
        .iter()
        .find(|s| s.path == "/revoke")
        .cloned()
        .unwrap();
    assert_eq!(revoke.body, r#"{"id":11}"#);
    assert_eq!(read_session(&a.path), Some(got.clone()));
    a.ensure_key(got).await;
    assert_eq!(minted.load(Ordering::SeqCst), 1);
}

/// A failed rotation keeps the old key working.
#[tokio::test]
async fn failed_rotation_keeps_the_key() {
    let (srv, _) = fake(|_| (500, "down".into())).await;
    let dir = tempfile::tempdir().unwrap();
    let old = CursorSession {
        access: "sess".into(),
        api_key: "crsr_old".into(),
        api_key_expires_at_ms: now_ms() + 3600 * 1000,
        ..Default::default()
    };
    assert_eq!(auth(&srv.url, &dir).ensure_key(old.clone()).await, old);
}

/// `current` refreshes a session JWT near expiry and keeps the key.
#[tokio::test]
async fn current_refreshes_the_session() {
    let fresh = jwt(&format!(r#"{{"exp":{}}}"#, now_ms() / 1000 + 30 * 86400));
    let body = format!(r#"{{"accessToken":"{fresh}"}}"#);
    let (srv, seen) = fake(move |_| ok(&body)).await;
    let dir = tempfile::tempdir().unwrap();
    let a = auth(&srv.url, &dir);
    assert_eq!(a.current().await, None);
    let old = CursorSession {
        access: jwt(&format!(r#"{{"exp":{}}}"#, now_ms() / 1000 + 3600)),
        refresh: "r".into(),
        email: "me@x.io".into(),
        api_key: "crsr_k".into(),
        api_key_expires_at_ms: now_ms() + 30 * DAY_MS,
        api_key_id: 5,
    };
    write_session(&a.path, &old).unwrap();
    let s = a.current().await.unwrap();
    assert_eq!(
        s,
        CursorSession {
            access: fresh,
            ..old
        }
    );
    assert_eq!(read_session(&a.path), Some(s.clone()));
    assert_eq!(seen.lock().len(), 1);
    a.current().await.unwrap();
    assert_eq!(seen.lock().len(), 1, "a fresh session is not refreshed");
}

#[tokio::test]
async fn login_polls_until_tokens_then_saves_them() {
    let polls = Arc::new(AtomicUsize::new(0));
    let p = polls.clone();
    let (srv, seen) = fake(move |r| match r.path.as_str() {
        "/poll" => match p.fetch_add(1, Ordering::SeqCst) {
            0 => (404, String::new()),
            1 => (202, String::new()),
            _ => ok(r#"{"accessToken":"sess","refreshToken":"r","email":"me@x.io"}"#),
        },
        "/mint" => ok(r#"{"apiKey":"crsr_new"}"#),
        _ => ok(r#"{"apiKeys":[]}"#),
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let a = auth(&srv.url, &dir);
    let logins = Logins::default();
    let login = logins.start(a.clone(), LOGIN_TIMEOUT).await.unwrap();
    assert!(
        login
            .auth_url
            .starts_with("https://cursor.com/loginDeepControl?challenge="),
        "{login:?}"
    );
    let again = logins.start(a.clone(), LOGIN_TIMEOUT).await.unwrap();
    assert_eq!(again, login, "a second start joins the first");
    let s = tokio::time::timeout(Duration::from_secs(15), logins.wait(&login.login_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (s.access.as_str(), s.email.as_str(), s.api_key.as_str()),
        ("sess", "me@x.io", "crsr_new")
    );
    assert_eq!(read_session(&a.path), Some(s));
    let poll = seen.lock()[0].clone();
    assert_eq!(poll.path, "/poll");
    assert!(
        poll.query
            .starts_with(&format!("uuid={}&verifier=", login.login_id)),
        "{}",
        poll.query
    );
    assert!(logins.wait(&login.login_id).await.is_err(), "already taken");
}

/// A saved session without an email gets the dashboard's, which is asked
/// again only after a while, or for another session.
#[tokio::test]
async fn current_fills_a_missing_email() {
    let me = Arc::new(Mutex::new((500, "down")));
    let answer = me.clone();
    let (srv, seen) = fake(move |_| {
        let (status, body) = *answer.lock();
        (status, body.to_owned())
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let a = auth(&srv.url, &dir);
    let saved = |access: &str| CursorSession {
        access: access.into(),
        api_key: "crsr_k".into(),
        ..Default::default()
    };
    let asked = || {
        let seen = seen.lock();
        assert!(seen.iter().all(|r| r.path == "/me"), "{seen:?}");
        seen.iter().map(|r| r.auth.clone()).collect::<Vec<_>>()
    };
    write_session(&a.path, &saved("one")).unwrap();
    for _ in 0..2 {
        assert_eq!(a.current().await, Some(saved("one")));
    }
    assert_eq!(asked(), ["Bearer one"], "a failure is not retried at once");

    *me.lock() = (200, "{}");
    a.email_asked.lock().as_mut().unwrap().1 -= EMAIL_RETRY_MS;
    for _ in 0..2 {
        assert_eq!(a.current().await, Some(saved("one")));
    }
    assert_eq!(asked().len(), 2, "nor is an account without an email");

    *me.lock() = (200, r#"{"email":" me@x.io "}"#);
    write_session(&a.path, &saved("two")).unwrap();
    let named = CursorSession {
        email: "me@x.io".into(),
        ..saved("two")
    };
    for _ in 0..2 {
        assert_eq!(a.current().await.as_ref(), Some(&named));
        assert_eq!(read_session(&a.path).as_ref(), Some(&named));
    }
    assert_eq!(asked(), ["Bearer one", "Bearer one", "Bearer two"]);
}

/// A sign-in is saved without waiting for its email.
#[tokio::test]
async fn complete_does_not_ask_for_the_email() {
    let (srv, seen) = fake(|_| (500, String::new())).await;
    let dir = tempfile::tempdir().unwrap();
    let a = auth(&srv.url, &dir);
    let polled = CursorSession {
        access: "sess".into(),
        ..Default::default()
    };
    let s = a.complete(polled).await.unwrap();
    assert_eq!(read_session(&a.path), Some(s));
    assert!(seen.lock().iter().all(|r| r.path != "/me"));
}

/// A finished sign-in is saved only once a running session read is over, so
/// neither writes over the other.
#[tokio::test]
async fn login_waits_for_the_auth_lock() {
    let (srv, seen) = fake(|r| match r.path.as_str() {
        "/poll" => ok(r#"{"accessToken":"new"}"#),
        "/mint" => ok(r#"{"apiKey":"crsr_new"}"#),
        _ => ok("{}"),
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let a = auth(&srv.url, &dir);
    let logins = Logins::default();
    let held = logins.auth_lock.lock().await;
    let login = logins.start(a.clone(), LOGIN_TIMEOUT).await.unwrap();
    let wait = |secs| tokio::time::timeout(Duration::from_secs(secs), logins.wait(&login.login_id));
    assert!(wait(3).await.is_err(), "finished under a held lock");
    assert_eq!(seen.lock().len(), 1, "polled, nothing minted yet");
    assert_eq!(read_session(&a.path), None);
    drop(held);
    let s = wait(15).await.unwrap().unwrap();
    assert_eq!((s.access.as_str(), s.api_key.as_str()), ("new", "crsr_new"));
    assert_eq!(read_session(&a.path), Some(s));
}

#[tokio::test]
async fn login_expires() {
    let (srv, _) = fake(|_| (202, String::new())).await;
    let dir = tempfile::tempdir().unwrap();
    let a = auth(&srv.url, &dir);
    let logins = Logins::default();
    let login = logins
        .start(a.clone(), Duration::from_secs(2))
        .await
        .unwrap();
    let err = tokio::time::timeout(Duration::from_secs(10), logins.wait(&login.login_id))
        .await
        .unwrap()
        .unwrap_err();
    assert!(err.contains("timed out"), "{err}");
    assert_eq!(read_session(&a.path), None);
}

#[tokio::test]
async fn cancel_and_shutdown() {
    let (srv, _) = fake(|_| (404, String::new())).await;
    let dir = tempfile::tempdir().unwrap();
    let a = auth(&srv.url, &dir);
    let logins = Arc::new(Logins::default());
    let login = logins.start(a.clone(), LOGIN_TIMEOUT).await.unwrap();
    let waiter = {
        let (logins, id) = (logins.clone(), login.login_id.clone());
        tokio::spawn(async move { logins.wait(&id).await })
    };
    tokio::task::yield_now().await;
    logins.cancel(Some("older-attempt")).await;
    logins.cancel(Some(&login.login_id)).await;
    let err = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(
        err.contains("canceled") || err.contains("no longer pending"),
        "{err}"
    );
    let next = logins.start(a.clone(), LOGIN_TIMEOUT).await.unwrap();
    assert_ne!(
        next.login_id, login.login_id,
        "a canceled sign-in is not reused"
    );
    logins.shutdown().await;
    assert!(logins.start(a, LOGIN_TIMEOUT).await.is_err());
}

#[tokio::test]
async fn logout_revokes_and_removes_tokens() {
    let (srv, seen) = fake(|r| match r.path.as_str() {
        "/revoke" => ok("{}"),
        _ => (404, String::new()),
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let a = auth(&srv.url, &dir);
    write_session(
        &a.path,
        &CursorSession {
            access: "sess".into(),
            api_key: "crsr_k".into(),
            api_key_id: 7,
            ..Default::default()
        },
    )
    .unwrap();
    let mut events = a.events.subscribe();
    a.logout().await.unwrap();
    assert_eq!(events.try_recv(), Ok(CursorKeyEvent::Revoked));
    assert_eq!(read_session(&a.path), None);
    let req = seen.lock()[0].clone();
    assert_eq!(
        (req.path.as_str(), req.auth.as_str(), req.body.as_str()),
        ("/revoke", "Bearer sess", r#"{"id":7}"#)
    );
    a.logout().await.unwrap();
    assert!(events.try_recv().is_err(), "no key was left to revoke");
}

/// Opt-in: `SADDLER_LIVE=1 cargo test -p saddler-providers live_start_login
/// -- --nocapture` prints a real sign-in URL. Nothing is polled or minted.
#[tokio::test]
async fn live_start_login() {
    if std::env::var("SADDLER_LIVE").as_deref() != Ok("1") {
        eprintln!("skipped: set SADDLER_LIVE=1");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let p = crate::cursor::CursorProvider::new(crate::cursor::CursorConfig {
        auth_file: Some(dir.path().join("cursor-auth.json")),
        ..Default::default()
    });
    let login = p.start_login().await.unwrap();
    println!("open {}", login.auth_url);
    p.cancel_login(&login.login_id).await;
}
