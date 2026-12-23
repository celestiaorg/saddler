//! The endpoint client: streamed `POST {api_root}/responses` or
//! `/chat/completions` turns with a JSON fallback, the status ping, and
//! `GET {api_root}/models`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use saddler_core::{ErrorKind, ProviderError};
use tokio_util::sync::CancellationToken;

use super::catalog::parse_models;
use super::chat::{ChatStream, decode_chat_completion};
use super::chatgpt::chatgpt_body;
use super::config::{CompatibleApi, CompatibleModel, CompatibleProvider};
use super::sse::{SseParser, decode_event, decode_response};
use super::types::{Event, Request, user_text};

const MAX_ERROR_BODY: usize = 1 << 20;
const MAX_JSON_BODY: usize = 32 << 20;
const PING_TIMEOUT: Duration = Duration::from_secs(30);

/// A failed request. `Canceled` means the turn's token fired.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ClientError {
    /// The turn's cancellation token fired.
    #[error("context canceled")]
    Canceled,
    /// The request failed; the message says why (HTTP status and body,
    /// transport error).
    #[error("{0}")]
    Failed(String),
    /// The endpoint refused the request itself (an HTTP error other than bad
    /// credentials, rate limits and gateway failures); the message holds the
    /// status and body.
    #[error("{0}")]
    Refused(String),
    /// The endpoint refused the credentials (HTTP 401 or 403); the message
    /// holds the status and body.
    #[error("{0}")]
    Unauthorized(String),
    /// The authorizer could not reach its sign-in service; trying again may
    /// work.
    #[error("{0}")]
    Transient(String),
}

impl From<ClientError> for ProviderError {
    fn from(e: ClientError) -> Self {
        match e {
            ClientError::Canceled => Self::canceled(),
            ClientError::Failed(msg) | ClientError::Refused(msg) => Self::failed(msg),
            ClientError::Unauthorized(msg) => Self::new(ErrorKind::Auth, msg),
            ClientError::Transient(msg) => Self::new(ErrorKind::Transient, msg),
        }
    }
}

impl From<String> for ClientError {
    fn from(e: String) -> Self {
        Self::Failed(e)
    }
}

impl From<&str> for ClientError {
    fn from(e: &str) -> Self {
        Self::Failed(e.into())
    }
}

fn authorize_error(e: ProviderError) -> ClientError {
    match e.kind {
        ErrorKind::Auth => ClientError::Unauthorized(e.message),
        ErrorKind::Transient => ClientError::Transient(e.message),
        _ => ClientError::Failed(e.message),
    }
}

fn status_error(status: reqwest::StatusCode, msg: String) -> ClientError {
    match status.as_u16() {
        401 | 403 => ClientError::Unauthorized(msg),
        429 | 502..=504 => ClientError::Failed(msg),
        _ => ClientError::Refused(msg),
    }
}

/// Adds credentials to every request, so rotating OAuth tokens are read per
/// request instead of frozen into a turn.
#[async_trait::async_trait]
pub trait Authorize: Send + Sync {
    /// Sets the request's auth headers. Runs after the API key and extra
    /// headers, so it may override them.
    ///
    /// # Errors
    ///
    /// Fails the request with the error's message: `Auth` when the user must
    /// sign in again, `Transient` when a token refresh could not reach the
    /// service.
    async fn authorize(&self, headers: &mut HeaderMap) -> Result<(), ProviderError>;

    /// Replaces the auth headers in `headers`, which the endpoint refused with
    /// HTTP 401. `true` sends the request once more; `false` (the default)
    /// leaves the refusal as the request's error.
    ///
    /// # Errors
    ///
    /// Like [`Authorize::authorize`].
    async fn reauthorize(&self, _headers: &mut HeaderMap) -> Result<bool, ProviderError> {
        Ok(false)
    }

    /// The authorizer for one turn (or probe, or model list), when that
    /// turn's requests must share something, like the account. `None` (the
    /// default) keeps using this one.
    fn for_turn(&self) -> Option<Arc<dyn Authorize>> {
        None
    }

    /// The login behind [`saddler_core::Provider::start_login`] on a
    /// [`super::CompatibleHarness`]. `None` (the default): the app signs in
    /// itself.
    #[cfg(feature = "chatgpt")]
    fn login(&self) -> Option<&crate::chatgpt::ChatGptLogin> {
        None
    }
}

/// A reqwest client that never panics: platforms without a CA store fall
/// back to an empty root store, so plain HTTP (local servers) still works
/// and HTTPS fails with a certificate error.
pub fn default_http() -> reqwest::Client {
    crate::http::client(|b| b)
}

/// Talks to one OpenAI-compatible endpoint.
///
/// The stream client has no overall timeout: the turn's cancellation is the
/// ceiling, because a fixed one killed local models
/// that generate slower than it. Responses are never requested compressed: a
/// gzipped event stream only surfaces tokens when the compressor flushes, so
/// the chat would look frozen while the model is still generating.
#[derive(Clone)]
pub struct Client {
    /// The server root or the full API root; see
    /// [`CompatibleProvider::base_url`].
    pub base_url: String,
    /// Sent as `Authorization: Bearer`; empty sends none.
    pub api_key: String,
    /// Extra headers on every request.
    pub extra_headers: BTreeMap<String, String>,
    /// The wire API turns use.
    pub api: CompatibleApi,
    http: reqwest::Client,
    /// The ChatGPT Codex route: `{base_url}/responses`, the stateless
    /// streaming body, and `authorize` on every request.
    pub(crate) chatgpt: bool,
    authorize: Option<Arc<dyn Authorize>>,
}

impl Client {
    /// A client for `p` with its own HTTP client.
    pub fn new(p: &CompatibleProvider) -> Self {
        Self {
            base_url: p.base_url.clone(),
            api_key: p.api_key.clone(),
            extra_headers: p.extra_headers.clone(),
            api: p.api,
            http: default_http(),
            chatgpt: false,
            authorize: None,
        }
    }

    /// Speaks the ChatGPT Codex route (Responses only), authorizing each
    /// request with `auth`.
    #[must_use]
    pub(crate) fn with_chatgpt(mut self, auth: Arc<dyn Authorize>) -> Self {
        self.chatgpt = true;
        self.api = CompatibleApi::Responses;
        self.authorize = Some(auth);
        self
    }

    /// Uses `http` for every request (tests, shared pools).
    #[must_use]
    pub fn with_http(mut self, http: reqwest::Client) -> Self {
        self.http = http;
        self
    }

    /// The turn URL of the selected API; `{base_url}/responses` on the
    /// ChatGPT route.
    pub fn endpoint(&self) -> String {
        if self.chatgpt {
            return format!("{}/responses", self.base_url.trim().trim_end_matches('/'));
        }
        self.url(self.api.path())
    }

    /// `base_url` when it has a path, else `{base_url}/v1`.
    pub fn api_root(&self) -> String {
        let base = self.base_url.trim().trim_end_matches('/');
        if reqwest::Url::parse(base).is_ok_and(|u| u.path() != "/") {
            base.to_owned()
        } else {
            format!("{base}/v1")
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.api_root())
    }

    /// POSTs a Responses `req` with `stream: true` and calls `emit` for each
    /// parsed event. A JSON (non-SSE) answer is decoded into the same events.
    /// Chat Completions bodies go through [`Client::stream_json`].
    #[cfg(test)]
    pub(crate) async fn stream(
        &self,
        cancel: &CancellationToken,
        mut req: Request,
        emit: &mut (dyn FnMut(Event) + Send),
    ) -> Result<(), ClientError> {
        req.stream = true;
        req.store = false;
        let body = serde_json::to_string(&req)
            .map_err(|e| ClientError::Failed(format!("responses encode: {e}")))?;
        self.stream_json(cancel, body, emit).await
    }

    /// POSTs a pre-built JSON body (after flag wiring) to the selected API
    /// and calls `emit` with Responses-shaped events.
    pub(crate) async fn stream_json(
        &self,
        cancel: &CancellationToken,
        body: String,
        emit: &mut (dyn FnMut(Event) + Send),
    ) -> Result<(), ClientError> {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(ClientError::Canceled),
            r = self.post_stream(body, emit) => r,
        }
    }

    async fn post_stream(
        &self,
        body: String,
        emit: &mut (dyn FnMut(Event) + Send),
    ) -> Result<(), ClientError> {
        let body = if self.chatgpt {
            chatgpt_body(&body)?
        } else {
            body
        };
        let url = self.endpoint();
        let label = self.api.label();
        let mut headers = self.headers().await?;
        headers.insert(
            reqwest::header::ACCEPT,
            HeaderValue::from_static("text/event-stream"),
        );
        let mut resp = self
            .send(self.http.post(&url).body(body), headers, |e| {
                format!("{label} POST: {}", url_error("Post", &url, e))
            })
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let raw = read_limited(&mut resp, MAX_ERROR_BODY)
                .await
                .unwrap_or_default();
            let msg = String::from_utf8_lossy(&raw).trim().to_owned();
            let msg = if msg.is_empty() {
                status_text(status)
            } else {
                msg
            };
            return Err(status_error(
                status,
                format!("{label} {}: {}", status_text(status), clip(&msg, 800)),
            ));
        }
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let mut parser = SseParser::default();
        let mut chat = ChatStream::default();
        let api = self.api;
        let mut on_payload = |p: &str, emit: &mut (dyn FnMut(Event) + Send)| match api {
            CompatibleApi::Responses => decode_event(p).into_iter().for_each(&mut *emit),
            CompatibleApi::ChatCompletions => chat.push(p, emit),
        };
        if ct.contains("text/event-stream") {
            loop {
                match resp.chunk().await {
                    Ok(Some(chunk)) => parser.push_data(&chunk, &mut |p| on_payload(p, emit)),
                    Ok(None) => break,
                    Err(e) => return Err(err_chain(&e).into()),
                }
            }
            parser.finish_data(&mut |p| on_payload(p, emit));
            chat.finish(emit);
            return Ok(());
        }
        let raw = read_limited(&mut resp, MAX_JSON_BODY)
            .await
            .map_err(|e| format!("{label} read: {e}"))?;
        if looks_like_sse(&raw) {
            parser.push_data(&raw, &mut |p| on_payload(p, emit));
            parser.finish_data(&mut |p| on_payload(p, emit));
            chat.finish(emit);
            return Ok(());
        }
        let evs = match api {
            CompatibleApi::Responses => decode_response(&raw),
            CompatibleApi::ChatCompletions => decode_chat_completion(&raw),
        }
        .map_err(|e| format!("{label} decode: {e}"))?;
        for ev in evs {
            emit(ev);
        }
        Ok(())
    }

    /// Sends a tiny non-tool request to verify the endpoint speaks the
    /// selected API. A token-capped probe that comes back incomplete still
    /// passes.
    ///
    /// # Errors
    ///
    /// [`ClientError::Failed`] with the reason: a blank model, a transport
    /// error, the HTTP status and body, or a body that is not the selected
    /// API's. Refused credentials and an offline authorizer fail like
    /// [`Client::list_models`].
    pub async fn ping(&self, model: &str) -> Result<(), ClientError> {
        let model = model.trim();
        if model.is_empty() {
            return Err("model is required".into());
        }
        let body = match self.api {
            CompatibleApi::Responses => serde_json::to_string(&Request {
                model: model.into(),
                input: vec![user_text("ping")],
                max_output_tokens: 16,
                ..Default::default()
            })
            .map_err(|e| e.to_string())?,
            CompatibleApi::ChatCompletions => serde_json::json!({
                "model": model,
                "messages": [{"role": "user", "content": "ping"}],
                "max_completion_tokens": 16,
            })
            .to_string(),
        };
        let url = self.endpoint();
        let req = self.http.post(&url).timeout(PING_TIMEOUT).body(body);
        let mut resp = self
            .send(req, self.headers().await?, |e| url_error("Post", &url, e))
            .await?;
        let status = resp.status();
        let raw = read_limited(&mut resp, MAX_ERROR_BODY)
            .await
            .unwrap_or_default();
        let text = String::from_utf8_lossy(&raw).into_owned();
        if !status.is_success() {
            let msg = text.trim();
            let msg = if msg.is_empty() {
                status_text(status)
            } else {
                msg.to_owned()
            };
            return Err(status_error(
                status,
                format!("{}: {}", status_text(status), clip(&msg, 800)),
            ));
        }
        if self.api == CompatibleApi::ChatCompletions {
            let evs = decode_chat_completion(&raw)
                .map_err(|_| format!("not a Chat Completions body: {}", clip(&text, 800)))?;
            return match evs.iter().find(|e| !e.error_message.is_empty()) {
                Some(e) => Err(e.error_message.clone().into()),
                None => Ok(()),
            };
        }
        let evs = decode_response(&raw)
            .map_err(|_| format!("not a Responses body: {}", clip(&text, 800)))?;
        let mut terminal = false;
        for ev in &evs {
            if !ev.error_message.is_empty() {
                return Err(ev.error_message.clone().into());
            }
            if ev.r#type == "error" || ev.r#type == "response.failed" {
                return Err("provider failed".into());
            }
            if matches!(ev.status.as_str(), "failed" | "cancelled" | "canceled") {
                return Err(format!("responses status {}", ev.status).into());
            }
            if matches!(
                ev.r#type.as_str(),
                "response.completed" | "response.incomplete"
            ) || matches!(ev.status.as_str(), "completed" | "incomplete")
            {
                terminal = true;
            }
        }
        if !terminal {
            return Err(format!("not a Responses body: {}", clip(&text, 800)).into());
        }
        Ok(())
    }

    /// `GET {api_root}/models`, sorted by id. Errors read like
    /// [`Client::ping`]'s.
    ///
    /// # Errors
    ///
    /// [`ClientError::Unauthorized`] on HTTP 401 or 403,
    /// [`ClientError::Transient`] when the authorizer is offline, else
    /// [`ClientError::Failed`] with the transport error, the HTTP status
    /// and body, or the decode error.
    pub async fn list_models(&self) -> Result<Vec<CompatibleModel>, ClientError> {
        let url = self.url("/models");
        let req = self.http.get(&url).timeout(PING_TIMEOUT);
        let mut resp = self
            .send(req, self.headers().await?, |e| url_error("Get", &url, e))
            .await?;
        let status = resp.status();
        let raw = read_limited(&mut resp, MAX_JSON_BODY)
            .await
            .map_err(|e| format!("models read: {e}"))?;
        if !status.is_success() {
            let text = String::from_utf8_lossy(&raw);
            let msg = match text.trim() {
                "" => status_text(status),
                t => t.to_owned(),
            };
            return Err(status_error(
                status,
                format!("{}: {}", status_text(status), clip(&msg, 800)),
            ));
        }
        Ok(parse_models(&raw)?)
    }

    /// Sends `req` with `headers`, once more on a 401 when the authorizer has
    /// other credentials. `failed` words a transport error.
    async fn send(
        &self,
        req: reqwest::RequestBuilder,
        mut headers: HeaderMap,
        failed: impl Fn(&reqwest::Error) -> String,
    ) -> Result<reqwest::Response, ClientError> {
        let again = req.try_clone();
        let resp = req.headers(headers.clone()).send().await;
        let resp = resp.map_err(|e| failed(&e))?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED
            && let (Some(auth), Some(again)) = (&self.authorize, again)
            && auth
                .reauthorize(&mut headers)
                .await
                .map_err(authorize_error)?
        {
            let resp = again.headers(headers).send().await;
            return Ok(resp.map_err(|e| failed(&e))?);
        }
        Ok(resp)
    }

    /// Content type, bearer key, extra headers (which may override), then
    /// the authorizer.
    pub(super) async fn headers(&self) -> Result<HeaderMap, ClientError> {
        let mut h = HeaderMap::new();
        h.insert(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        let key = self.api_key.trim();
        if !key.is_empty() {
            let v = HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| "net/http: invalid header field value for \"Authorization\"")?;
            h.insert(reqwest::header::AUTHORIZATION, v);
        }
        for (k, v) in &self.extra_headers {
            if k.is_empty() {
                continue;
            }
            let name = HeaderName::from_bytes(k.as_bytes())
                .map_err(|_| format!("net/http: invalid header field name {k:?}"))?;
            let value = HeaderValue::from_str(v)
                .map_err(|_| format!("net/http: invalid header field value for {k:?}"))?;
            h.insert(name, value);
        }
        if let Some(auth) = &self.authorize {
            auth.authorize(&mut h).await.map_err(authorize_error)?;
        }
        Ok(h)
    }
}

fn looks_like_sse(raw: &[u8]) -> bool {
    let s = String::from_utf8_lossy(raw);
    let s = s.trim();
    s.starts_with("event:") || s.starts_with("data:")
}

/// The status line text ("401 Unauthorized").
fn status_text(s: reqwest::StatusCode) -> String {
    match s.canonical_reason() {
        Some(r) => format!("{} {r}", s.as_u16()),
        None => s.as_u16().to_string(),
    }
}

/// Reads at most `limit` bytes of the body.
async fn read_limited(resp: &mut reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    while out.len() < limit {
        match resp.chunk().await {
            Ok(Some(c)) => {
                let take = (limit - out.len()).min(c.len());
                out.extend_from_slice(&c[..take]);
            }
            Ok(None) => break,
            Err(e) => return Err(err_chain(&e)),
        }
    }
    Ok(out)
}

/// A transport error as `Post "url": cause`.
pub(crate) fn url_error(method: &str, url: &str, e: &reqwest::Error) -> String {
    let cause = if e.is_timeout() {
        "context deadline exceeded (Client.Timeout exceeded while awaiting headers)".to_owned()
    } else {
        err_chain(e)
    };
    format!("{method} {url:?}: {cause}")
}

/// The innermost causes of an error joined with `: `, so markers like
/// "connection refused" stay visible to failure classification.
pub(crate) fn err_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut cur: Option<&(dyn std::error::Error + 'static)> = e.source();
    while let Some(err) = cur {
        let s = err.to_string();
        if !parts.iter().any(|p| p.contains(&s)) {
            parts.push(s);
        }
        cur = err.source();
    }
    if parts.is_empty() {
        return e.to_string();
    }
    parts.join(": ")
}

/// `s` cut to at most `n` bytes on a char boundary, with `…` when cut.
fn clip(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_owned();
    }
    format!("{}…", &s[..s.floor_char_boundary(n)])
}

#[cfg(test)]
mod client_config_tests {
    use super::*;

    #[test]
    fn stream_http_has_no_hard_timeout() {
        let c = Client::new(&CompatibleProvider {
            base_url: "http://127.0.0.1:1".into(),
            ..Default::default()
        });
        let config = format!("{:?}", c.http).to_lowercase();
        assert!(!config.contains("timeout"), "{config}");
    }
}
