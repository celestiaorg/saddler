//! Browser (PKCE) and device-code sign-in, at most one at a time.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::CONTENT_TYPE;
use saddler_core::ProviderError;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::auth::{Auth, CLIENT_ID, Credentials, Tokens, auth_error, workspace};
use super::{ChatGptAccount, ChatGptSignIn};
use crate::jwt;
use crate::oauth::{pkce, random_secret};

const BROWSER_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const DEVICE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Clone)]
pub(super) struct Pending {
    id: String,
    cancel: CancellationToken,
    /// `Some` once the sign-in ended and its listener is closed.
    done: watch::Receiver<Option<Result<(), ProviderError>>>,
}

impl Auth {
    pub async fn start_browser(
        self: &Arc<Self>,
        account_id: Option<&str>,
    ) -> Result<ChatGptSignIn, ProviderError> {
        let mut pending = self.pending.lock().await;
        let saved = self.ready(pending.as_ref(), account_id)?;
        let (listener, redirect) = self.listen().await?;
        let state = random_secret().map_err(ProviderError::failed)?;
        let (verifier, challenge) = pkce().map_err(ProviderError::failed)?;
        let mut url = reqwest::Url::parse_with_params(
            &self.url("/oauth/authorize"),
            [
                ("response_type", "code"),
                ("client_id", CLIENT_ID),
                ("redirect_uri", &redirect),
                ("scope", "openid profile email offline_access"),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("id_token_add_organizations", "true"),
                ("codex_cli_simplified_flow", "true"),
                ("state", &state),
                ("originator", &self.cfg.originator),
            ],
        )
        .map_err(|e| ProviderError::failed(format!("ChatGPT sign-in URL: {e}")))?;
        if let Some(a) = saved.as_ref().filter(|a| !a.email.is_empty()) {
            url.query_pairs_mut().append_pair("login_hint", &a.email);
        }
        let me = Arc::clone(self);
        let tokens = async move {
            let code = callback(listener, &state).await?;
            me.redeem(&code, &redirect, &verifier).await
        };
        let login_id = self.run(&mut pending, saved, BROWSER_TIMEOUT, tokens)?;
        Ok(ChatGptSignIn {
            login_id,
            auth_url: url.into(),
            user_code: String::new(),
        })
    }

    pub async fn start_device(
        self: &Arc<Self>,
        account_id: Option<&str>,
    ) -> Result<ChatGptSignIn, ProviderError> {
        let mut pending = self.pending.lock().await;
        let saved = self.ready(pending.as_ref(), account_id)?;
        let req = self.post(
            "/api/accounts/deviceauth/usercode",
            &json!({"client_id": CLIENT_ID}),
        );
        let v = tokio::select! {
            _ = self.closed.cancelled() => return Err(ProviderError::failed("shutting down")),
            v = self.request(req) => v?,
        };
        let text = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        let (Some(device), Some(user_code)) = (
            text("device_auth_id"),
            text("user_code").or_else(|| text("usercode")),
        ) else {
            return Err(ProviderError::failed("OpenAI returned no device code"));
        };
        let interval = device_interval(&v["interval"]) + self.poll_margin;
        let me = Arc::clone(self);
        let code = user_code.clone();
        let tokens = async move { me.poll_device(&device, &code, interval).await };
        let login_id = self.run(&mut pending, saved, DEVICE_TIMEOUT, tokens)?;
        Ok(ChatGptSignIn {
            login_id,
            auth_url: self.url("/codex/device"),
            user_code,
        })
    }

    /// Checks that a sign-in may start; returns the saved account it is for.
    fn ready(
        &self,
        pending: Option<&Pending>,
        account_id: Option<&str>,
    ) -> Result<Option<ChatGptAccount>, ProviderError> {
        if self.closed.is_cancelled() {
            return Err(ProviderError::failed("shutting down"));
        }
        if pending.is_some_and(|p| p.done.borrow().is_none()) {
            return Err(ProviderError::failed(
                "ChatGPT sign-in is already in progress",
            ));
        }
        let mut file = self.read()?;
        account_id
            .map(|id| match file.account(id) {
                Some(a) => Ok(a.account.clone()),
                None => Err(ProviderError::failed("Unknown saved ChatGPT account")),
            })
            .transpose()
    }

    /// Finishes the sign-in in the background once `tokens` arrive; returns
    /// its id.
    fn run(
        self: &Arc<Self>,
        pending: &mut Option<Pending>,
        saved: Option<ChatGptAccount>,
        timeout: Duration,
        tokens: impl Future<Output = Result<Tokens, ProviderError>> + Send + 'static,
    ) -> Result<String, ProviderError> {
        let id = random_secret().map_err(ProviderError::failed)?;
        let cancel = self.closed.child_token();
        let (tx, done) = watch::channel(None);
        *pending = Some(Pending {
            id: id.clone(),
            cancel: cancel.clone(),
            done,
        });
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let work = async { me.identify(tokens.await?, saved).await };
            let signed_in = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(canceled()),
                r = tokio::time::timeout(timeout, work) => {
                    r.unwrap_or_else(|_| Err(auth_error("ChatGPT sign-in timed out. Try again")))
                }
            };
            let res = match signed_in {
                Ok(c) => me.save(c, &cancel).await,
                Err(e) => Err(e),
            };
            let _ = tx.send(Some(res));
        });
        Ok(id)
    }

    /// The verified account behind `tokens`, which must be `saved` if given.
    async fn identify(
        &self,
        tokens: Tokens,
        saved: Option<ChatGptAccount>,
    ) -> Result<Credentials, ProviderError> {
        let claims = self.verify_id_token(&tokens.id).await?;
        let text = |k: &str| claims[k].as_str().unwrap_or_default().to_owned();
        let mut workspace_id = workspace(&claims);
        if workspace_id.is_empty() {
            workspace_id = jwt::claims(&tokens.access).map_or_else(String::new, |c| workspace(&c));
        }
        if workspace_id.is_empty() || tokens.refresh.is_empty() {
            return Err(auth_error(
                "ChatGPT did not return a renewable account session",
            ));
        }
        let subject = text("sub");
        let id = credential_id(&subject, &workspace_id);
        if saved.is_some_and(|a| a.id != id) {
            return Err(auth_error("ChatGPT signed in to a different account"));
        }
        Ok(Credentials {
            account: ChatGptAccount {
                id,
                email: text("email"),
            },
            subject,
            client_id: CLIENT_ID.into(),
            workspace_id,
            access_token: tokens.access,
            refresh_token: tokens.refresh,
            id_token: tokens.id,
            scope: tokens.scope,
            expires_at: tokens.expires_at,
        })
    }

    /// Stores the account and makes it the signed-in one.
    async fn save(&self, c: Credentials, cancel: &CancellationToken) -> Result<(), ProviderError> {
        let _one = self.store.lock().await;
        if cancel.is_cancelled() {
            return Err(canceled());
        }
        let mut file = self.read()?;
        file.active.clone_from(&c.account.id);
        match file.account(&c.account.id) {
            Some(a) => *a = c,
            None => file.accounts.push(c),
        }
        self.write(&file)
    }

    pub async fn wait_login(&self, login_id: &str) -> Result<(), ProviderError> {
        let pending = self.pending.lock().await.clone();
        let Some(mut p) = pending.filter(|p| p.id == login_id) else {
            return Err(auth_error("ChatGPT sign-in is no longer pending"));
        };
        let res = match p.done.wait_for(Option::is_some).await {
            Ok(r) => r.clone(),
            Err(_) => None,
        };
        self.pending.lock().await.take_if(|p| p.id == login_id);
        res.unwrap_or_else(|| Err(canceled()))
    }

    /// Cancels the given sign-in (`None` = any) and waits for it to stop.
    pub async fn cancel_login(&self, login_id: Option<&str>) {
        let mut pending = self.pending.lock().await;
        if let Some(mut p) = pending.take_if(|p| login_id.is_none_or(|id| p.id == id)) {
            p.cancel.cancel();
            let _ = p.done.wait_for(Option::is_some).await;
        }
    }

    /// The first free callback port and its redirect URI. IPv4 only: the
    /// same port on `::1` may belong to another application.
    async fn listen(&self) -> Result<(TcpListener, String), ProviderError> {
        for &port in &self.callback_ports {
            if let Ok(l) = TcpListener::bind(("127.0.0.1", port)).await
                && let Ok(addr) = l.local_addr()
            {
                let redirect = format!("http://localhost:{}/auth/callback", addr.port());
                return Ok((l, redirect));
            }
        }
        Err(ProviderError::failed(
            "ChatGPT browser sign-in needs localhost port 1455 or 1457. Close the application using them or sign in with a device code",
        ))
    }

    /// Exchanges an authorization code.
    async fn redeem(
        &self,
        code: &str,
        redirect: &str,
        verifier: &str,
    ) -> Result<Tokens, ProviderError> {
        self.exchange(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect),
            ("client_id", CLIENT_ID),
            ("code_verifier", verifier),
        ])
        .await
    }

    fn post(&self, path: &str, body: &Value) -> reqwest::RequestBuilder {
        self.http
            .post(self.url(path))
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
    }

    /// Polls until the user entered the code, through outages. Bounded by the
    /// caller.
    async fn poll_device(
        &self,
        device: &str,
        user_code: &str,
        mut interval: Duration,
    ) -> Result<Tokens, ProviderError> {
        let body = json!({"device_auth_id": device, "user_code": user_code});
        loop {
            let req = self.post("/api/accounts/deviceauth/token", &body);
            match self.send(req).await {
                Ok((200..300, raw)) => {
                    let v: Value = serde_json::from_slice(&raw).unwrap_or_default();
                    let (Some(code), Some(verifier)) = (
                        v["authorization_code"].as_str(),
                        v["code_verifier"].as_str(),
                    ) else {
                        return Err(ProviderError::failed(
                            "OpenAI returned no authorization code",
                        ));
                    };
                    let redirect = self.url("/deviceauth/callback");
                    return self.redeem(code, &redirect, verifier).await;
                }
                // Not entered yet, or a passing failure.
                Ok((403 | 404 | 500.., _)) | Err(_) => {}
                // The back-off RFC 8628 asks for.
                Ok((429, _)) => interval += Duration::from_secs(5),
                Ok((status, _)) => {
                    return Err(auth_error(format!(
                        "ChatGPT device sign-in failed (HTTP {status}). Try again"
                    )));
                }
            }
            tokio::time::sleep(interval).await;
        }
    }
}

fn canceled() -> ProviderError {
    auth_error("ChatGPT sign-in was canceled")
}

/// Seconds as a string or number: 5 when absent, at least 1.
fn device_interval(raw: &Value) -> Duration {
    let seconds = raw
        .as_u64()
        .or_else(|| raw.as_str()?.parse().ok())
        .unwrap_or(5);
    Duration::from_secs(seconds.max(1))
}

fn credential_id(subject: &str, workspace: &str) -> String {
    let sum = Sha256::digest(format!("{subject}\0{workspace}"));
    sum[..16].iter().fold(String::new(), |mut id, b| {
        let _ = write!(id, "{b:02x}");
        id
    })
}

/// Serves the callback until one carries `state`; returns its code.
async fn callback(listener: TcpListener, state: &str) -> Result<String, ProviderError> {
    loop {
        let (sock, _) = listener
            .accept()
            .await
            .map_err(|e| ProviderError::failed(format!("ChatGPT sign-in callback: {e}")))?;
        let answer = tokio::time::timeout(Duration::from_secs(5), answer(sock, state));
        if let Ok(Some(url)) = answer.await {
            return url
                .query_pairs()
                .find(|(k, v)| k == "code" && !v.is_empty())
                .map(|(_, code)| code.into_owned())
                .ok_or_else(|| auth_error("ChatGPT sign-in was declined or failed. Try again"));
        }
    }
}

/// Answers one request; its URL when it is a callback with `state`.
async fn answer(mut sock: TcpStream, state: &str) -> Option<reqwest::Url> {
    let mut buf = Vec::new();
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16 << 10 {
        if sock.read_buf(&mut buf).await.ok()? == 0 {
            return None;
        }
    }
    let head = String::from_utf8_lossy(&buf);
    let target = head.strip_prefix("GET ").and_then(|l| l.split(' ').next());
    let url = target
        .and_then(|t| reqwest::Url::parse(&format!("http://localhost{t}")).ok())
        .filter(|u| u.path() == "/auth/callback");
    let (status, body, url) = match url {
        None => ("404 Not Found", "Not found", None),
        Some(u) if u.query_pairs().any(|(k, v)| k == "state" && v == state) => (
            "200 OK",
            "You can close this page and return to the app, which confirms whether the sign-in completed.",
            Some(u),
        ),
        Some(_) => (
            "400 Bad Request",
            "Invalid sign-in state. Return to the app and try again.",
            None,
        ),
    };
    let resp = format!(
        "HTTP/1.1 {status}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = sock.write_all(resp.as_bytes()).await;
    let _ = sock.shutdown().await;
    url
}
