//! The MCP HTTP server: hand-rolled JSON-RPC 2.0 over the MCP "streamable
//! HTTP" transport (`POST /<token>/mcp`), request/response only. A tool call
//! still running after 15 s is answered as an event stream with keepalives
//! when the client accepts one, so it does not give up on a slow tool.
//!
//! Each turn registers under a random token in the URL, so a call is bound to
//! its turn's tool host, allowlist and permission asker by the server, never
//! by ids in the request body. Dropping the [`Registration`] revokes the
//! token (404).

use std::collections::{BTreeSet, HashMap};
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::header::{ACCEPT, ALLOW, CONTENT_TYPE, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use parking_lot::{Mutex, RwLock};
use saddler_core::permission::{PROMPT_TOOL_NAME, server_tools, summary_labeled};
use saddler_core::{
    HostMcp, PermissionAbandoned, PermissionAsker, PermissionDecision, PermissionRequest,
    ToolCallMeta, ToolHost, ToolSpec,
};
use serde::Serialize;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::json::{Shape, Ty, compact, field, unmarshal, unmarshal_ignoring_errors};
use crate::protocol::*;

/// Caps one request body (a runaway client); sized for base64 images. Longer
/// bodies are cut off.
const MAX_BODY: usize = 32 << 20;
const READ_HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
/// A tool call that takes longer is answered as an event stream, with a
/// keepalive this often. MCP SDK clients give up after 60 s without headers
/// or progress.
const KEEPALIVE: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(15)
};

const PROMPT_TOOL_DESCRIPTION: &str = "Permission broker. Claude Code calls this itself via \
--permission-prompt-tool when a tool needs approval; do not call it directly.";

const PROMPT_TOOL_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "tool_name": {"type": "string", "description": "The tool awaiting permission"},
    "input": {"type": "object", "description": "The arguments that tool was called with"},
    "tool_use_id": {"type": "string", "description": "Correlates with the assistant's tool_use block"}
  },
  "required": ["tool_name"]
}"#;

/// Server start/stop failures.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ServerError {
    /// The listen address could not be bound.
    #[error("mcp listen: bind {addr}: {source}")]
    Bind {
        /// The address [`Server::start`] tried.
        addr: String,
        /// Why binding failed.
        #[source]
        source: std::io::Error,
    },
    /// In-flight requests were still running when [`Server::close`] gave
    /// up waiting.
    #[error("mcp close: timed out waiting for in-flight requests")]
    CloseTimeout,
}

/// One registered turn.
pub(crate) struct Turn {
    /// The server name, URL and tool titles the harness gets.
    pub mcp: HostMcp,
    pub host: Arc<dyn ToolHost>,
    /// The turn's allowlist as given, passed to [`ToolHost::tools`].
    pub allowed_tools: Option<Vec<String>>,
    /// The bare tool names `allowed_tools` grants on this server.
    pub allowed: Option<BTreeSet<String>>,
    pub asker: Option<Arc<dyn PermissionAsker>>,
    /// See [`Registration::halted`].
    pub halted: CancellationToken,
}

impl Turn {
    pub fn allows(&self, bare: &str) -> bool {
        self.allowed.as_ref().is_none_or(|a| a.contains(bare))
    }

    /// `name` without this server's `mcp__<name>__` prefix.
    fn bare<'a>(&self, name: &'a str) -> &'a str {
        name.strip_prefix(&format!("mcp__{}__", self.mcp.name))
            .unwrap_or(name)
    }
}

#[derive(Default)]
pub(crate) struct Inner {
    port: AtomicU16,
    turns: RwLock<HashMap<String, Arc<Turn>>>,
    /// [`Server::register_keyed`] key → its token.
    keys: Mutex<HashMap<String, String>>,
}

struct Running {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

/// An in-process MCP server on 127.0.0.1 that serves each registered turn's
/// [`ToolHost`]. One per app; providers embed each turn's [`HostMcp`] URL in
/// the harness's MCP config.
pub struct Server {
    inner: Arc<Inner>,
    addr: Option<String>,
    running: Mutex<Option<Running>>,
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}

/// Keeps a turn registered; dropping it revokes the turn's URL.
#[must_use = "dropping the registration revokes the turn's MCP URL"]
pub struct Registration {
    inner: Weak<Inner>,
    token: String,
    turn: Weak<Turn>,
    halted: CancellationToken,
}

impl Registration {
    /// Fires once a tool call on this turn returns
    /// [`saddler_core::ToolOutcome::halt`] (and not `is_error`) and its
    /// response has gone out to the harness.
    ///
    /// The turn does not stop by itself: the app cancels `cx.cancel`, and
    /// `run_turn` returns `Err` with [`saddler_core::ErrorKind::Canceled`].
    /// Treat that error as a clean halt when this token has fired, taking
    /// `*e.partial` as the turn's result. Cancel on the first
    /// [`saddler_core::AgentEvent::ToolResult`] after the token fires so the
    /// harness has reported the tool's result first (a recorder stores it);
    /// cancelling as soon as it fires can kill a harness before it does.
    ///
    /// ```
    /// use std::sync::Arc;
    ///
    /// use saddler_core::{
    ///     AgentEvent, ErrorKind, EventSink, Provider, ProviderError, TurnContext, TurnRequest,
    ///     TurnResult,
    /// };
    /// use tokio_util::sync::CancellationToken;
    ///
    /// async fn run(
    ///     provider: &dyn Provider,
    ///     req: TurnRequest,
    ///     registration: &saddler_mcp::Registration,
    ///     sink: Arc<dyn EventSink>,
    /// ) -> Result<TurnResult, ProviderError> {
    ///     let (cancel, halted) = (CancellationToken::new(), registration.halted());
    ///     let (stop, fired) = (cancel.clone(), halted.clone());
    ///     let sink = move |ev: AgentEvent| {
    ///         let result = matches!(ev, AgentEvent::ToolResult(_));
    ///         sink.emit(ev);
    ///         if result && fired.is_cancelled() {
    ///             stop.cancel();
    ///         }
    ///     };
    ///     match provider.run_turn(req, TurnContext::new(cancel, Arc::new(sink))).await {
    ///         Err(e) if e.kind == ErrorKind::Canceled && halted.is_cancelled() => Ok(*e.partial),
    ///         r => r,
    ///     }
    /// }
    /// ```
    pub fn halted(&self) -> CancellationToken {
        self.halted.clone()
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            let mut turns = inner.turns.write();
            // A later turn on the same key keeps the URL.
            if turns
                .get(&self.token)
                .is_some_and(|t| std::ptr::eq(Arc::as_ptr(t), self.turn.as_ptr()))
            {
                turns.remove(&self.token);
            }
        }
    }
}

impl Server {
    /// A server on `127.0.0.1` with a free port; call [`Server::start`].
    pub fn new() -> Server {
        Server {
            inner: Arc::default(),
            addr: None,
            running: Mutex::new(None),
        }
    }

    /// Overrides the listen address (default `127.0.0.1:0`, a free port).
    #[must_use]
    pub fn with_addr(mut self, addr: impl Into<String>) -> Server {
        self.addr = Some(addr.into());
        self
    }

    /// Binds and serves until [`Server::close`]. Returns once listening, so
    /// [`Server::port`] and registered URLs work immediately.
    ///
    /// # Errors
    ///
    /// [`ServerError::Bind`] when the address cannot be bound.
    pub async fn start(&self) -> Result<(), ServerError> {
        let addr = self.addr.clone().unwrap_or_else(|| "127.0.0.1:0".into());
        let listener = match TcpListener::bind(&addr).await {
            Ok(l) => l,
            Err(source) => return Err(ServerError::Bind { addr, source }),
        };
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
        self.inner.port.store(port, Ordering::SeqCst);
        let stop = CancellationToken::new();
        let task = tokio::spawn(serve(listener, self.inner.clone(), stop.clone()));
        *self.running.lock() = Some(Running { stop, task });
        Ok(())
    }

    /// Stops accepting, closes idle connections and waits up to 3 s for
    /// in-flight requests. A timeout leaves those connections running.
    ///
    /// # Errors
    ///
    /// [`ServerError::CloseTimeout`] when requests outlive the wait.
    pub async fn close(&self) -> Result<(), ServerError> {
        let Some(run) = self.running.lock().take() else {
            return Ok(());
        };
        run.stop.cancel();
        match tokio::time::timeout(CLOSE_TIMEOUT, run.task).await {
            Ok(_) => Ok(()),
            Err(_) => Err(ServerError::CloseTimeout),
        }
    }

    /// The bound port (0 before start).
    pub fn port(&self) -> u16 {
        self.inner.port.load(Ordering::SeqCst)
    }

    /// Serves `host` to one turn under the MCP server name `name` (tools
    /// reach the model as `mcp__<name>__<tool>`). `allowed_tools` means what
    /// [`saddler_core::TurnRequest::allowed_tools`] means: `None` serves every
    /// tool, `Some` only the `mcp__<name>__<tool>` entries it lists. With an
    /// `asker`, the permission prompt tool
    /// ([`saddler_core::permission::prompt_tool`]) is served too, whatever
    /// the allowlist says.
    pub fn register(
        &self,
        name: &str,
        host: Arc<dyn ToolHost>,
        allowed_tools: Option<Vec<String>>,
        asker: Option<Arc<dyn PermissionAsker>>,
    ) -> (HostMcp, Registration) {
        self.register_at(new_token(), name, host, allowed_tools, asker)
    }

    /// [`Server::register`] at a URL that stays the same for every turn
    /// registered under `key` (a chat's id) while this server runs, for
    /// harnesses that keep a session's MCP servers from its first turn. The
    /// URL answers 404 between turns; registering a key again while a turn
    /// holds it hands the URL to the new turn.
    ///
    /// Anything still holding the URL from an earlier turn on `key` reaches
    /// the current turn's tools, so do not share a key between chats.
    pub fn register_keyed(
        &self,
        key: &str,
        name: &str,
        host: Arc<dyn ToolHost>,
        allowed_tools: Option<Vec<String>>,
        asker: Option<Arc<dyn PermissionAsker>>,
    ) -> (HostMcp, Registration) {
        let token = self
            .inner
            .keys
            .lock()
            .entry(key.to_owned())
            .or_insert_with(new_token)
            .clone();
        self.register_at(token, name, host, allowed_tools, asker)
    }

    fn register_at(
        &self,
        token: String,
        name: &str,
        host: Arc<dyn ToolHost>,
        allowed_tools: Option<Vec<String>>,
        asker: Option<Arc<dyn PermissionAsker>>,
    ) -> (HostMcp, Registration) {
        let halted = CancellationToken::new();
        let prefix = format!("mcp__{name}__");
        let mcp = HostMcp {
            name: name.into(),
            url: format!("http://127.0.0.1:{}/{token}/mcp", self.port()),
            titles: host
                .tools(None)
                .into_iter()
                .filter(|t| !t.title.is_empty())
                .map(|t| {
                    let bare = t.name.strip_prefix(&prefix).unwrap_or(&t.name);
                    (bare.to_owned(), t.title)
                })
                .collect(),
        };
        let turn = Arc::new(Turn {
            mcp: mcp.clone(),
            host,
            allowed: server_tools(name, allowed_tools.as_deref()),
            allowed_tools,
            asker,
            halted: halted.clone(),
        });
        let reg = Registration {
            inner: Arc::downgrade(&self.inner),
            token: token.clone(),
            turn: Arc::downgrade(&turn),
            halted,
        };
        self.inner.turns.write().insert(token, turn);
        (mcp, reg)
    }

    #[cfg(test)]
    pub(crate) fn lookup(&self, url: &str) -> Option<Arc<Turn>> {
        let token = token_from_path(url.rsplit_once("127.0.0.1:")?.1.split_once('/')?.1)?;
        self.inner.turns.read().get(token).cloned()
    }
}

/// 16 random bytes as 32 hex characters: the per-turn URL token.
fn new_token() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("getrandom failed for MCP token");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

async fn serve(listener: TcpListener, inner: Arc<Inner>, stop: CancellationToken) {
    let graceful = GracefulShutdown::new();
    let mut backoff = Duration::ZERO;
    loop {
        let accepted = tokio::select! {
            _ = stop.cancelled() => break,
            accepted = listener.accept() => accepted,
        };
        let stream = match accepted {
            Ok((stream, _)) => {
                backoff = Duration::ZERO;
                stream
            }
            Err(_) => {
                // Back off 5 ms doubling to 1 s (e.g. out of fds).
                backoff = (backoff * 2).clamp(Duration::from_millis(5), Duration::from_secs(1));
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tokio::time::sleep(backoff) => continue,
                }
            }
        };
        let inner = inner.clone();
        let svc = hyper::service::service_fn(move |req| {
            let inner = inner.clone();
            async move { Ok::<_, Infallible>(inner.handle(req).await) }
        });
        let conn = hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(READ_HEADER_TIMEOUT)
            .serve_connection(TokioIo::new(stream), svc);
        let conn = graceful.watch(conn);
        tokio::spawn(async move {
            let _ = conn.await;
        });
    }
    drop(listener);
    graceful.shutdown().await;
}

/// A response body that cancels `halt` once hyper is done with it: written
/// out, or dropped with the connection.
pub(crate) struct ResponseBody {
    data: Data,
    halt: Option<DropGuard>,
}

enum Data {
    Full(Full<Bytes>),
    /// A call's event stream; the result frame carries the halt guard when
    /// the call halts.
    Events(mpsc::Receiver<(Bytes, Option<DropGuard>)>),
}

impl ResponseBody {
    fn new(data: impl Into<Bytes>) -> Self {
        Self {
            data: Data::Full(Full::new(data.into())),
            halt: None,
        }
    }
}

impl Body for ResponseBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let this = self.get_mut();
        match &mut this.data {
            Data::Full(f) => Pin::new(f).poll_frame(cx),
            Data::Events(rx) => rx.poll_recv(cx).map(|e| {
                e.map(|(b, halt)| {
                    if halt.is_some() {
                        this.halt = halt;
                    }
                    Ok(Frame::data(b))
                })
            }),
        }
    }

    fn is_end_stream(&self) -> bool {
        match &self.data {
            Data::Full(f) => f.is_end_stream(),
            Data::Events(_) => false,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match &self.data {
            Data::Full(f) => f.size_hint(),
            Data::Events(_) => SizeHint::default(),
        }
    }
}

fn text_response(status: StatusCode, body: &str) -> Response<ResponseBody> {
    let mut r = Response::new(ResponseBody::new(format!("{body}\n")));
    *r.status_mut() = status;
    let h = r.headers_mut();
    h.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    r
}

fn json_response(resp: &RpcResponse) -> Response<ResponseBody> {
    let mut r = Response::new(ResponseBody::new(resp.encode() + "\n"));
    r.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    r
}

fn sse(json: &str) -> Bytes {
    format!("event: message\ndata: {json}\n\n").into()
}

/// A progress notification when the client sent a progress token, else an
/// SSE comment.
fn keepalive(token: Option<&serde_json::Value>, beats: u64) -> Bytes {
    let Some(token) = token else {
        return Bytes::from_static(b": keepalive\n\n");
    };
    sse(&serde_json::json!({
        "jsonrpc": JSONRPC_VERSION,
        "method": "notifications/progress",
        "params": {"progressToken": token, "progress": beats + 1},
    })
    .to_string())
}

/// Answers a call still running after [`KEEPALIVE`] as an event stream: a
/// keepalive every [`KEEPALIVE`], then the result as a `message` event.
/// Dropping the stream drops `guard`, which cancels the call.
fn event_stream<F>(
    mut call: Pin<Box<F>>,
    guard: DropGuard,
    halted: CancellationToken,
    progress: Option<serde_json::Value>,
) -> Response<ResponseBody>
where
    F: Future<Output = Option<RpcResponse>> + Send + 'static,
{
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        let _guard = guard;
        let mut beat = tokio::time::interval(KEEPALIVE);
        let mut beats = 0u64;
        loop {
            let frame = tokio::select! {
                () = tx.closed() => return,
                resp = &mut call => {
                    if let Some(resp) = resp {
                        let halt = resp.halt.then(|| halted.drop_guard());
                        let _ = tx.send((sse(&resp.encode()), halt)).await;
                    }
                    return;
                }
                _ = beat.tick() => keepalive(progress.as_ref(), beats),
            };
            beats += 1;
            let _ = tx.send((frame, None)).await;
        }
    });
    let mut r = Response::new(ResponseBody {
        data: Data::Events(rx),
        halt: None,
    });
    r.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    r
}

/// The `<token>` of `/<token>/mcp` (surrounding slashes ignored).
fn token_from_path(p: &str) -> Option<&str> {
    let parts: Vec<&str> = p.trim_matches('/').split('/').collect();
    match parts.as_slice() {
        [token, "mcp"] if !token.is_empty() => Some(token),
        _ => None,
    }
}

impl Inner {
    async fn handle(&self, req: Request<Incoming>) -> Response<ResponseBody> {
        let Some(token) = token_from_path(req.uri().path()) else {
            return text_response(StatusCode::NOT_FOUND, "404 page not found");
        };
        let Some(turn) = self.turns.read().get(token).cloned() else {
            return text_response(StatusCode::NOT_FOUND, "unknown mcp token");
        };
        if req.method() != Method::POST {
            // No server-initiated stream or session teardown: tools are
            // request/response only and clients fall back to plain POST.
            let mut r = text_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
            r.headers_mut()
                .insert(ALLOW, HeaderValue::from_static("POST"));
            return r;
        }
        let streams = req
            .headers()
            .get(ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("text/event-stream"));
        let body = match read_body(req.into_body()).await {
            Ok(b) => b,
            Err(e) => return json_response(&new_error("", CODE_PARSE, format!("read body: {e}"))),
        };
        let Ok(rpc) = RpcRequest::parse(&body) else {
            return json_response(&new_error("", CODE_PARSE, "parse error"));
        };
        if rpc.jsonrpc != JSONRPC_VERSION {
            return json_response(&new_error(
                &rpc.id,
                CODE_INVALID_REQUEST,
                "jsonrpc must be \"2.0\"",
            ));
        }
        let streams = streams && rpc.method == "tools/call";
        let progress = streams
            .then(|| serde_json::from_str::<serde_json::Value>(&rpc.params).ok())
            .flatten()
            .and_then(|p| p.get("_meta")?.get("progressToken").cloned());
        let halted = turn.halted.clone();
        // The request's lifetime: hyper drops this future (or the event
        // stream) when the client goes away, which cancels a pending tool
        // call or permission wait.
        let cancel = CancellationToken::new();
        let guard = cancel.clone().drop_guard();
        let mut call = Box::pin(async move { dispatch(&cancel, &rpc, &turn).await });
        let done = if streams {
            match tokio::time::timeout(KEEPALIVE, &mut call).await {
                Ok(done) => done,
                Err(_) => return event_stream(call, guard, halted, progress),
            }
        } else {
            (&mut call).await
        };
        drop(guard);
        match done {
            Some(resp) => {
                let mut r = json_response(&resp);
                if resp.halt {
                    r.body_mut().halt = Some(halted.drop_guard());
                }
                r
            }
            None => {
                // JSON-RPC notifications get no body.
                let mut r = Response::new(ResponseBody::new(Bytes::new()));
                *r.status_mut() = StatusCode::ACCEPTED;
                r
            }
        }
    }
}

static INITIALIZE_PARAMS: Shape = Shape::anon(&[field("protocolVersion", Ty::Str)]);

static CALL_TOOL_PARAMS: Shape = Shape::anon(&[
    field("name", Ty::Str),
    field("arguments", Ty::Raw),
    field("_meta", Ty::Raw),
]);

// The provider's tool_use id, under either key clients send it as.
static CALL_META: Shape = Shape::anon(&[
    field("claudecode/toolUseId", Ty::Str),
    field("toolUseId", Ty::Str),
]);

/// Routes one JSON-RPC method. `None` = notification (no response).
async fn dispatch(cancel: &CancellationToken, req: &RpcRequest, t: &Turn) -> Option<RpcResponse> {
    match req.method.as_str() {
        "initialize" => Some(on_initialize(req, t)),
        "notifications/initialized" | "initialized" => None,
        "tools/list" => Some(on_list_tools(req, t)),
        "tools/call" => Some(on_call_tool(cancel, req, t).await),
        "ping" => Some(new_result(&req.id, RpcResult::Empty)),
        _ if req.is_notification() => None,
        m => Some(new_error(
            &req.id,
            CODE_METHOD_NOT_FOUND,
            format!("method not found: {m}"),
        )),
    }
}

fn on_initialize(req: &RpcRequest, t: &Turn) -> RpcResponse {
    // Missing or malformed params are tolerated.
    let p = unmarshal_ignoring_errors(&req.params, &INITIALIZE_PARAMS);
    let version = match p.str("protocolVersion") {
        "" => PROTOCOL_VERSION,
        v => v,
    };
    new_result(
        &req.id,
        RpcResult::Initialize(InitializeResult {
            protocol_version: version.into(),
            capabilities: ServerCapabilities {
                tools: Some(ToolsCapability {
                    list_changed: false,
                }),
            },
            server_info: Implementation {
                name: t.mcp.name.clone(),
                version: SERVER_VERSION.into(),
            },
            instructions: t.host.instructions().filter(|s| !s.trim().is_empty()),
        }),
    )
}

fn entry(name: &str, spec: &ToolSpec) -> ToolEntry {
    let input_schema = match &spec.schema {
        s @ serde_json::Value::Object(_) => s.to_string(),
        _ => r#"{"type":"object"}"#.into(),
    };
    ToolEntry {
        name: name.into(),
        title: spec.title.clone(),
        description: spec.description.clone(),
        input_schema,
        read_only: spec.read_only,
    }
}

fn on_list_tools(req: &RpcRequest, t: &Turn) -> RpcResponse {
    let mut tools: Vec<ToolEntry> = t
        .host
        .tools(t.allowed_tools.as_deref())
        .iter()
        .filter_map(|s| {
            let bare = t.bare(&s.name);
            (bare != PROMPT_TOOL_NAME && t.allows(bare)).then(|| entry(bare, s))
        })
        .collect();
    if t.asker.is_some() {
        tools.push(ToolEntry {
            name: PROMPT_TOOL_NAME.into(),
            title: String::new(),
            description: PROMPT_TOOL_DESCRIPTION.into(),
            input_schema: compact(PROMPT_TOOL_SCHEMA).unwrap_or_default(),
            read_only: false,
        });
    }
    new_result(&req.id, RpcResult::ListTools(tools))
}

async fn on_call_tool(cancel: &CancellationToken, req: &RpcRequest, t: &Turn) -> RpcResponse {
    let Ok(p) = unmarshal(&req.params, &CALL_TOOL_PARAMS) else {
        return new_error(&req.id, CODE_INVALID_PARAMS, "invalid tools/call params");
    };
    let name = p.str("name");
    let args = p.str("arguments");
    if name == PROMPT_TOOL_NAME
        && let Some(asker) = &t.asker
    {
        let out = request_permission(cancel, asker.as_ref(), &t.mcp, args).await;
        return new_result(&req.id, RpcResult::CallTool(out));
    }
    let Some(spec) = t
        .host
        .tools(None)
        .into_iter()
        .find(|s| name != PROMPT_TOOL_NAME && t.bare(&s.name) == name)
    else {
        // An unknown tool is a protocol error, not a tool result.
        return new_error(
            &req.id,
            CODE_METHOD_NOT_FOUND,
            format!("unknown tool: {name}"),
        );
    };
    if !t.allows(name) {
        return new_result(
            &req.id,
            RpcResult::CallTool(tool_error(format!("tool not allowed on this turn: {name}"))),
        );
    }
    let meta = unmarshal_ignoring_errors(p.str("_meta"), &CALL_META);
    let call_id = match meta.str("claudecode/toolUseId") {
        "" => meta.str("toolUseId"),
        id => id,
    };
    let outcome = t
        .host
        .call(
            &spec.name,
            if args.is_empty() { "{}" } else { args },
            ToolCallMeta {
                call_id: call_id.into(),
                cancel: cancel.clone(),
            },
        )
        .await;
    let halt = !outcome.is_error && outcome.halt;
    let mut out = if outcome.is_error {
        tool_error(outcome.text)
    } else {
        tool_text(outcome.text)
    };
    out.content
        .extend(outcome.images.into_iter().map(|i| Content::Image {
            data: i.data,
            mime_type: i.mime,
        }));
    RpcResponse {
        halt,
        ..new_result(&req.id, RpcResult::CallTool(out))
    }
}

static PERMISSION_REQUEST_IN: Shape = Shape::anon(&[
    field("tool_name", Ty::Str),
    field("input", Ty::Raw),
    field("tool_use_id", Ty::Str),
]);

/// Answers Claude Code's `--permission-prompt-tool` call. A refusal is a
/// successful result; only a failure to reach a decision is a tool error.
async fn request_permission(
    cancel: &CancellationToken,
    asker: &dyn PermissionAsker,
    mcp: &HostMcp,
    args: &str,
) -> CallToolResult {
    // Not strict: the payload comes from the CLI, not the model, so a field
    // added by a future Claude Code must not break every request.
    let a = match unmarshal(args, &PERMISSION_REQUEST_IN) {
        Ok(a) => a,
        Err(e) => return tool_error(format!("{PROMPT_TOOL_NAME}: {e}")),
    };
    let tool = a.str("tool_name").trim();
    if tool.is_empty() {
        return tool_error(format!("{PROMPT_TOOL_NAME}: tool_name is required"));
    }
    let input = match a.str("input") {
        "" | "null" => "{}",
        s => s,
    };
    let ask = asker.ask(PermissionRequest {
        id: a.str("tool_use_id").into(),
        tool: tool.into(),
        input: input.into(),
        summary: summary_labeled(&mcp.tool_label(tool), input),
    });
    let decision = tokio::select! {
        d = ask => d,
        _ = cancel.cancelled() => Err(PermissionAbandoned),
    };
    match decision {
        Ok(d) => tool_text(marshal_decision(&d, input)),
        Err(e) => tool_error(format!("{PROMPT_TOOL_NAME}: {e}")),
    }
}

#[derive(Serialize)]
struct Deny<'a> {
    behavior: &'a str,
    message: &'a str,
}

/// The permission JSON document Claude Code reads from
/// `--permission-prompt-tool`: allow echoes the input untouched
/// (`updatedInput` is required on allow); deny carries the reason.
fn marshal_decision(d: &PermissionDecision, input: &str) -> String {
    let mut reason = d.reason.as_str();
    if d.allow {
        match compact(input) {
            Ok(input) => return format!(r#"{{"behavior":"allow","updatedInput":{input}}}"#),
            // An un-encodable input cannot be echoed back, and allow without
            // updatedInput is rejected by the CLI, so fail closed.
            Err(_) => reason = "could not encode the approved input",
        }
    }
    let mut reason = reason.trim();
    if reason.is_empty() {
        reason = "the human denied this tool call";
    }
    serde_json::to_string(&Deny {
        behavior: "deny",
        message: reason,
    })
    .unwrap_or_default()
}

/// Reads up to `MAX_BODY` bytes; the rest is left unread.
async fn read_body(mut body: Incoming) -> Result<String, String> {
    let mut buf: Vec<u8> = Vec::new();
    while buf.len() < MAX_BODY {
        match body.frame().await {
            None => break,
            Some(Err(e)) => return Err(e.to_string()),
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    let room = MAX_BODY - buf.len();
                    buf.extend_from_slice(&data[..data.len().min(room)]);
                }
            }
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
