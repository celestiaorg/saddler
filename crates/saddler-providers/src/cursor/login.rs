//! Cursor browser sign-in: a PKCE login at cursor.com polled until the
//! session arrives, then a user API key minted from that session for the
//! bridge. The session and key share one token file; the key is rotated a
//! week before it expires (the old one revoked), and sign-out revokes it.
//!
//! The token file is two-space indented JSON, mode 0600:
//! `accessToken`, `refreshToken`, `email`, and once minted `apiKey`,
//! `apiKeyExpiresAtMs`, `apiKeyId`.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::jwt;
use crate::oauth::pkce;

/// How long a browser sign-in may take.
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(3 * 60);
/// The minted key's lifetime.
pub const KEY_TTL_MS: i64 = 90 * 24 * 3600 * 1000;
/// The default name of the minted key on the Cursor dashboard.
pub const DEFAULT_KEY_NAME: &str = "saddler";
const POLL_INTERVAL: Duration = Duration::from_millis(1500);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the optional account email may hold up a session.
const EMAIL_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the dashboard is asked again for an email it did not give.
const EMAIL_RETRY_MS: i64 = 3600 * 1000;
/// Sessions and keys are renewed this long before they expire.
const REFRESH_LEEWAY_MS: i64 = 7 * 24 * 3600 * 1000;

/// Cursor's sign-in and key endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthEndpoints {
    /// The browser sign-in page.
    pub login: String,
    /// Polled until the sign-in completes.
    pub poll: String,
    /// Exchanges the refresh token for a new session.
    pub refresh: String,
    /// Mints an API key from the session.
    pub mint_key: String,
    /// Lists the account's API keys.
    pub list_keys: String,
    /// Revokes a minted key.
    pub revoke_key: String,
    /// Names the account when the sign-in does not.
    pub get_me: String,
}

impl Default for AuthEndpoints {
    fn default() -> Self {
        let dash = "https://api2.cursor.sh/aiserver.v1.DashboardService";
        Self {
            login: "https://cursor.com/loginDeepControl".into(),
            poll: "https://api2.cursor.sh/auth/poll".into(),
            refresh: "https://api2.cursor.sh/auth/exchange_user_api_key".into(),
            mint_key: format!("{dash}/CreateUserApiKey"),
            list_keys: format!("{dash}/ListUserApiKeys"),
            revoke_key: format!("{dash}/RevokeUserApiKey"),
            get_me: format!("{dash}/GetMe"),
        }
    }
}

/// The signed-in session and the API key minted from it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CursorSession {
    /// The session access token.
    #[serde(rename = "accessToken")]
    pub access: String,
    /// The session refresh token.
    #[serde(rename = "refreshToken")]
    pub refresh: String,
    /// The signed-in email; empty when Cursor does not name one.
    pub email: String,
    /// The API key minted from the session; bridges run on it.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    /// When the minted key expires (unix ms); it is rotated a week before.
    #[serde(skip_serializing_if = "is_zero")]
    pub api_key_expires_at_ms: i64,
    /// The minted key's id, for revoking it.
    #[serde(skip_serializing_if = "is_zero")]
    pub api_key_id: i64,
}

/// What happened to the API key minted from the browser sign-in
/// ([`CursorProvider::key_events`](super::CursorProvider::key_events)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorKeyEvent {
    /// The first key of a sign-in.
    Minted,
    /// A new key replaced one near its expiry.
    Rotated,
    /// Sign-out ended the key and deleted the session.
    Revoked,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// A pending sign-in and the URL to open in the browser.
pub type CursorLogin = saddler_core::PendingLogin;

pub(crate) fn parse_session(raw: &[u8]) -> Result<CursorSession, String> {
    let mut s: CursorSession =
        serde_json::from_slice(raw).map_err(|e| format!("cursor auth file: {e}"))?;
    for f in [&mut s.access, &mut s.refresh, &mut s.email, &mut s.api_key] {
        *f = f.trim().to_owned();
    }
    if s.access.is_empty() {
        return Err("cursor auth file is empty".into());
    }
    Ok(s)
}

/// The session in `path`; `None` when missing or unreadable.
pub(crate) fn read_session(path: &Path) -> Option<CursorSession> {
    parse_session(&std::fs::read(path).ok()?).ok()
}

pub(crate) fn write_session(path: &Path, s: &CursorSession) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let body = serde_json::to_vec_pretty(s)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(path)?.write_all(&body)
}

pub(crate) fn remove_session(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn looks_like_email(s: &str) -> bool {
    s.find('@')
        .is_some_and(|at| at > 0 && at < s.len() - 1 && !s.contains([' ', '\t']))
}

pub(crate) fn email_from_jwt(tok: &str) -> String {
    let Some(m) = jwt::claims(tok) else {
        return String::new();
    };
    [
        "email",
        "email_address",
        "emailAddress",
        "preferred_username",
        "upn",
        "sub",
    ]
    .iter()
    .filter_map(|k| m.get(*k)?.as_str())
    .map(str::trim)
    .find(|s| looks_like_email(s))
    .unwrap_or_default()
    .to_owned()
}

/// Whether the session JWT expires within the leeway. Opaque tokens never do.
pub(crate) fn session_needs_refresh(access: &str, now_ms: i64) -> bool {
    let exp = jwt::claims(access)
        .and_then(|m| m.get("exp").and_then(Value::as_f64))
        .unwrap_or(0.0);
    exp > 0.0 && now_ms + REFRESH_LEEWAY_MS >= (exp * 1000.0) as i64
}

/// Whether the key is missing or expires within the leeway.
pub(crate) fn key_needs_refresh(s: &CursorSession, now_ms: i64) -> bool {
    s.api_key.is_empty()
        || (s.api_key_expires_at_ms > 0 && now_ms + REFRESH_LEEWAY_MS >= s.api_key_expires_at_ms)
}

/// Whether `masked` (`crsr_...e5f6`) shows the tail of `full`.
pub(crate) fn matches_masked_key(full: &str, masked: &str) -> bool {
    let (full, masked) = (full.trim(), masked.trim());
    if full.is_empty() || masked.is_empty() {
        return false;
    }
    match masked.rfind("...") {
        None => full == masked,
        Some(i) => {
            let suffix = &masked[i + 3..];
            !suffix.is_empty() && full.ends_with(suffix)
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PollBody {
    #[serde(rename = "accessToken")]
    access_token_camel: Option<String>,
    #[serde(rename = "refreshToken")]
    refresh_token_camel: Option<String>,
    access_token: Option<String>,
    refresh_token: Option<String>,
    email: Option<String>,
}

/// A poll or refresh answer; the email falls back to the JWT's.
pub(crate) fn parse_poll(raw: &[u8]) -> Result<CursorSession, String> {
    let b = serde_json::from_slice::<Option<PollBody>>(raw)
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let first = |a: Option<String>, b: Option<String>| {
        [a, b]
            .into_iter()
            .flatten()
            .map(|s| s.trim().to_owned())
            .find(|s| !s.is_empty())
            .unwrap_or_default()
    };
    let mut s = CursorSession {
        access: first(b.access_token_camel, b.access_token),
        refresh: first(b.refresh_token_camel, b.refresh_token),
        email: b.email.unwrap_or_default().trim().to_owned(),
        ..Default::default()
    };
    if s.access.is_empty() {
        return Err("poll returned no access token".into());
    }
    if s.email.is_empty() {
        s.email = email_from_jwt(&s.access);
    }
    Ok(s)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn str_field(m: &Map<String, Value>, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|k| m.get(*k)?.as_str())
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// Connect JSON sends int64 as strings.
fn num_field(m: &Map<String, Value>, keys: &[&str]) -> f64 {
    keys.iter()
        .find_map(|k| match m.get(*k)? {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        })
        .unwrap_or(0.0)
}

fn http_err(status: u16, raw: &[u8]) -> String {
    let body = String::from_utf8_lossy(raw);
    let body: String = body.trim().chars().take(200).collect();
    format!("HTTP {status}: {body}")
}

pub(crate) struct Pkce {
    pub uuid: String,
    pub url: String,
    pub poll_url: reqwest::Url,
}

struct KeyRow {
    id: i64,
    name: String,
    masked: String,
    created: f64,
}

/// The token file and the endpoints behind it.
pub(crate) struct Auth {
    http: reqwest::Client,
    pub(crate) endpoints: AuthEndpoints,
    pub(crate) path: PathBuf,
    key_name: String,
    events: broadcast::Sender<CursorKeyEvent>,
    /// The access token last used to ask for the email, and when (unix ms).
    email_asked: Mutex<Option<(String, i64)>>,
}

impl Auth {
    pub(crate) fn new(
        path: PathBuf,
        endpoints: AuthEndpoints,
        key_name: &str,
        events: broadcast::Sender<CursorKeyEvent>,
    ) -> Self {
        let key_name = match key_name.trim() {
            "" => DEFAULT_KEY_NAME,
            n => n,
        };
        Self {
            http: crate::http::client(|b| b.timeout(REQUEST_TIMEOUT)),
            endpoints,
            path,
            key_name: key_name.to_owned(),
            events,
            email_asked: Mutex::new(None),
        }
    }

    pub(crate) fn pkce(&self) -> Result<Pkce, String> {
        let (verifier, challenge) = pkce()?;
        let uuid = uuid::Uuid::now_v7().to_string();
        // `redirectTarget=sdk` only picks the portal's wording ("Sign in to
        // an app using the Cursor SDK").
        let url = reqwest::Url::parse_with_params(
            &self.endpoints.login,
            [
                ("challenge", challenge.as_str()),
                ("mode", "login"),
                ("redirectTarget", "sdk"),
                ("uuid", uuid.as_str()),
            ],
        )
        .map_err(|e| format!("cursor login url: {e}"))?;
        let poll_url = reqwest::Url::parse_with_params(
            &self.endpoints.poll,
            [("uuid", uuid.as_str()), ("verifier", verifier.as_str())],
        )
        .map_err(|e| format!("cursor poll url: {e}"))?;
        Ok(Pkce {
            uuid,
            url: url.into(),
            poll_url,
        })
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<(u16, Vec<u8>), String> {
        let resp = req
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let body = resp.bytes().await.map_err(|e| e.to_string())?;
        Ok((status, body.to_vec()))
    }

    /// A DashboardService (Connect JSON) call.
    async fn dashboard(&self, url: &str, access: &str, body: String) -> Result<Vec<u8>, String> {
        let (status, raw) = self
            .send(
                self.http
                    .post(url)
                    .bearer_auth(access)
                    .header("Content-Type", "application/json")
                    .header("Connect-Protocol-Version", "1")
                    .header("Origin", "https://cursor.com")
                    .body(body),
            )
            .await?;
        if status >= 300 {
            return Err(http_err(status, &raw));
        }
        Ok(raw)
    }

    /// Polls until the browser login completes; pending answers and
    /// transport errors keep polling. Bounded by the caller.
    async fn poll(&self, p: &Pkce) -> CursorSession {
        let mut tick =
            tokio::time::interval_at(tokio::time::Instant::now() + POLL_INTERVAL, POLL_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let Ok((status, raw)) = self.send(self.http.get(p.poll_url.clone())).await else {
                continue;
            };
            if status >= 300 || matches!(status, 202 | 204) {
                continue;
            }
            if let Ok(s) = parse_poll(&raw) {
                return s;
            }
        }
    }

    pub(crate) async fn refresh(&self, refresh: &str) -> Result<CursorSession, String> {
        if refresh.is_empty() {
            return Err("no refresh token".into());
        }
        let (status, raw) = self
            .send(
                self.http
                    .post(&self.endpoints.refresh)
                    .bearer_auth(refresh)
                    .header("Content-Type", "application/json")
                    .body("{}"),
            )
            .await?;
        if status >= 300 {
            return Err(http_err(status, &raw));
        }
        let mut s = parse_poll(&raw)?;
        if s.refresh.is_empty() {
            s.refresh = refresh.to_owned();
        }
        Ok(s)
    }

    /// Mints a key; returns it and its expiry.
    pub(crate) async fn mint(&self, access: &str) -> Result<(String, i64), String> {
        if access.is_empty() {
            return Err("no session token".into());
        }
        let exp = now_ms() + KEY_TTL_MS;
        let body = serde_json::json!({ "expiresAtMs": exp, "name": self.key_name }).to_string();
        let raw = self
            .dashboard(&self.endpoints.mint_key, access, body)
            .await?;
        let m: Map<String, Value> = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        let key = str_field(&m, &["apiKey", "api_key"]);
        if key.is_empty() {
            return Err("mint returned no api key".into());
        }
        Ok((key, exp))
    }

    async fn list_keys(&self, access: &str) -> Vec<KeyRow> {
        let Ok(raw) = self
            .dashboard(&self.endpoints.list_keys, access, "{}".into())
            .await
        else {
            return Vec::new();
        };
        let Ok(m) = serde_json::from_slice::<Map<String, Value>>(&raw) else {
            return Vec::new();
        };
        let rows = m
            .get("apiKeys")
            .or_else(|| m.get("api_keys"))
            .and_then(Value::as_array);
        rows.into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .filter_map(|r| {
                let id = num_field(r, &["id"]) as i64;
                (id != 0).then(|| KeyRow {
                    id,
                    name: str_field(r, &["name"]),
                    masked: str_field(r, &["maskedKey", "masked_key"]),
                    created: num_field(r, &["createdAt", "created_at"]),
                })
            })
            .collect()
    }

    /// The newest dashboard key under our name whose mask matches `full`.
    async fn lookup_key_id(&self, access: &str, full: &str) -> i64 {
        self.list_keys(access)
            .await
            .into_iter()
            .filter(|k| k.name.is_empty() || k.name == self.key_name)
            .filter(|k| matches_masked_key(full, &k.masked))
            .max_by(|a, b| a.created.total_cmp(&b.created))
            .map_or(0, |k| k.id)
    }

    pub(crate) async fn revoke(&self, access: &str, full: &str, mut id: i64) -> Result<(), String> {
        if access.is_empty() {
            return Err("no session token".into());
        }
        if id == 0 {
            id = self.lookup_key_id(access, full).await;
        }
        if id == 0 {
            return Err("cursor api key id not found".into());
        }
        self.dashboard(
            &self.endpoints.revoke_key,
            access,
            format!("{{\"id\":{id}}}"),
        )
        .await
        .map(drop)
    }

    /// Mints the key, or rotates it before expiry: the new key is saved
    /// before the old one is revoked. A failed mint keeps what there was.
    pub(crate) async fn ensure_key(&self, mut s: CursorSession) -> CursorSession {
        if s.access.is_empty() || !key_needs_refresh(&s, now_ms()) {
            return s;
        }
        let (prev, prev_id) = (std::mem::take(&mut s.api_key), s.api_key_id);
        let (key, exp) = match self.mint(&s.access).await {
            Ok(k) => k,
            Err(e) => {
                tracing::warn!("mint cursor api key: {e}");
                s.api_key = prev;
                return s;
            }
        };
        s.api_key.clone_from(&key);
        s.api_key_expires_at_ms = exp;
        s.api_key_id = 0;
        self.save(&s);
        let _ = self.events.send(if prev.is_empty() {
            CursorKeyEvent::Minted
        } else {
            CursorKeyEvent::Rotated
        });
        if !prev.is_empty()
            && let Err(e) = self.revoke(&s.access, &prev, prev_id).await
        {
            tracing::warn!("revoke rotated cursor api key: {e}");
        }
        s.api_key_id = self.lookup_key_id(&s.access, &key).await;
        if s.api_key_id != 0 {
            self.save(&s);
        }
        s
    }

    fn save(&self, s: &CursorSession) {
        if let Err(e) = write_session(&self.path, s) {
            tracing::warn!("write {}: {e}", self.path.display());
        }
    }

    /// The saved session, refreshed when its JWT nears expiry, with a current
    /// key and, when Cursor names one, an email.
    pub(crate) async fn current(&self) -> Option<CursorSession> {
        let mut s = read_session(&self.path)?;
        if !s.refresh.is_empty() && session_needs_refresh(&s.access, now_ms()) {
            match self.refresh(&s.refresh).await {
                Ok(mut next) => {
                    if next.email.is_empty() {
                        next.email = std::mem::take(&mut s.email);
                    }
                    next.api_key = std::mem::take(&mut s.api_key);
                    next.api_key_expires_at_ms = s.api_key_expires_at_ms;
                    next.api_key_id = s.api_key_id;
                    self.save(&next);
                    s = next;
                }
                Err(e) => tracing::warn!("refresh cursor session: {e}"),
            }
        }
        let mut s = self.ensure_key(s).await;
        self.ensure_email(&mut s).await;
        Some(s)
    }

    /// Fills and saves a missing email from the dashboard, asking at most
    /// once per [`EMAIL_RETRY_MS`] for a session.
    async fn ensure_email(&self, s: &mut CursorSession) {
        if !s.email.is_empty() {
            return;
        }
        let now = now_ms();
        {
            let mut asked = self.email_asked.lock();
            if matches!(&*asked, Some((access, at)) if *access == s.access && now < at + EMAIL_RETRY_MS)
            {
                return;
            }
            *asked = Some((s.access.clone(), now));
        }
        match tokio::time::timeout(EMAIL_TIMEOUT, self.fetch_email(&s.access)).await {
            Ok(Ok(email)) if !email.is_empty() => {
                s.email = email;
                self.save(s);
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::warn!("read cursor account email: {e}"),
            Err(_) => tracing::warn!("read cursor account email: timed out"),
        }
    }

    /// The account's email from the dashboard; empty when it names none.
    async fn fetch_email(&self, access: &str) -> Result<String, String> {
        let raw = self
            .dashboard(&self.endpoints.get_me, access, "{}".into())
            .await?;
        let m: Map<String, Value> = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        Ok(str_field(&m, &["email", "userEmail", "user_email"]))
    }

    /// Saves the polled session and mints its key.
    async fn complete(&self, mut s: CursorSession) -> Result<CursorSession, String> {
        if s.email.is_empty() {
            s.email = email_from_jwt(&s.access);
        }
        write_session(&self.path, &s).map_err(|e| format!("write {}: {e}", self.path.display()))?;
        Ok(self.ensure_key(s).await)
    }

    /// Revokes the minted key (best effort) and deletes the token file.
    pub(crate) async fn logout(&self) -> Result<(), String> {
        let had_key = read_session(&self.path).filter(|s| !s.api_key.is_empty());
        if let Some(s) = &had_key
            && let Err(e) = self.revoke(&s.access, &s.api_key, s.api_key_id).await
        {
            tracing::warn!("revoke cursor api key: {e}");
        }
        remove_session(&self.path).map_err(|e| format!("remove {}: {e}", self.path.display()))?;
        if had_key.is_some() {
            let _ = self.events.send(CursorKeyEvent::Revoked);
        }
        Ok(())
    }
}

struct Pending {
    login: CursorLogin,
    cancel: CancellationToken,
    done: CancellationToken,
    /// Written before `done` fires.
    result: Mutex<Option<Result<CursorSession, String>>>,
}

#[derive(Default)]
struct State {
    cur: Option<Arc<Pending>>,
    closed: bool,
}

/// At most one sign-in at a time.
#[derive(Default)]
pub(crate) struct Logins {
    state: tokio::sync::Mutex<State>,
    /// Serializes everything that writes the token file: session refresh, key
    /// rotation, the email, sign-in and sign-out.
    pub(crate) auth_lock: Arc<tokio::sync::Mutex<()>>,
}

impl Logins {
    /// Starts a sign-in, or returns the one in flight.
    pub(crate) async fn start(
        &self,
        auth: Arc<Auth>,
        timeout: Duration,
    ) -> Result<CursorLogin, String> {
        let mut st = self.state.lock().await;
        if st.closed {
            return Err("shutting down".into());
        }
        if let Some(p) = st.cur.as_ref().filter(|p| !p.done.is_cancelled()) {
            return Ok(p.login.clone());
        }
        let pkce = auth.pkce()?;
        let p = Arc::new(Pending {
            login: CursorLogin {
                login_id: pkce.uuid.clone(),
                auth_url: pkce.url.clone(),
            },
            cancel: CancellationToken::new(),
            done: CancellationToken::new(),
            result: Mutex::new(None),
        });
        st.cur = Some(p.clone());
        let login = p.login.clone();
        let auth_lock = self.auth_lock.clone();
        tokio::spawn(async move {
            let polled = tokio::select! {
                _ = p.cancel.cancelled() => Err("Cursor sign-in was canceled".to_owned()),
                _ = tokio::time::sleep(timeout) => Err("Cursor sign-in timed out. Try again".to_owned()),
                s = auth.poll(&pkce) => Ok(s),
            };
            let res = match polled {
                Ok(s) => {
                    let _g = auth_lock.lock().await;
                    auth.complete(s).await
                }
                Err(e) => Err(e),
            };
            *p.result.lock() = Some(res);
            p.done.cancel();
        });
        Ok(login)
    }

    /// Waits for the sign-in to finish.
    pub(crate) async fn wait(&self, login_id: &str) -> Result<CursorSession, String> {
        let pending = self.state.lock().await.cur.clone();
        let Some(p) = pending.filter(|p| p.login.login_id == login_id) else {
            return Err("Cursor sign-in is no longer pending".into());
        };
        p.done.cancelled().await;
        let mut st = self.state.lock().await;
        if st.cur.as_ref().is_some_and(|c| Arc::ptr_eq(c, &p)) {
            st.cur = None;
        }
        p.result
            .lock()
            .clone()
            .unwrap_or_else(|| Err("Cursor sign-in was canceled".into()))
    }

    /// Cancels the given attempt (`None` = any) and waits for it to stop.
    pub(crate) async fn cancel(&self, login_id: Option<&str>) {
        let mut st = self.state.lock().await;
        if let Some(p) = st
            .cur
            .take_if(|p| login_id.is_none_or(|id| p.login.login_id == id))
        {
            p.cancel.cancel();
            p.done.cancelled().await;
        }
    }

    /// Cancels any attempt and refuses new ones.
    pub(crate) async fn shutdown(&self) {
        self.state.lock().await.closed = true;
        self.cancel(None).await;
    }
}

#[cfg(test)]
mod tests;
