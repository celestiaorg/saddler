//! One ACP turn over a per-turn agent process.
//!
//! | TurnRequest | ACP |
//! |---|---|
//! | `cwd` | process cwd + session `cwd` |
//! | `resume_session` (`<agent id>:<sid>`) | `session/resume`, else `session/load`, else a new session that gets `resume_fallback_prompt` |
//! | `host_mcp`, `mcp_servers` | session `mcpServers` (nothing written to `cwd`) |
//! | `model`, flag `effort` | config options `model` / `thought_level` (else `session/set_model`) |
//! | `allowed_tools` | pre-approved permission requests (`mcp__<server>__*`: every tool of that server); a read-only list rejects edit/delete/move. Scoped rules (`Bash(git diff:*)`) are not read: the command is refused, or asked about under `Ask` |
//! | `read_only` | rejects edit/delete/move, and commands no human approves |
//! | tools the turn always refuses | also switched off at launch ([`super::AcpToolBlock`]): some agents write without asking, others end the turn on a refusal |
//! | flags `mode` | the agent mode (`plan`, ...) when it offers one; never picked from the allowlist |
//! | `allowed_tools` on the host server | host tools it grants are approved without asking, the rest rejected in every mode (the host server refuses them too) |
//! | `permission_mode` | the rest: `Deny` rejects, `Bypass` approves, `Ask` goes to `cx.permissions` and rejects without it |
//! | `system_prompt`, `append_system_prompt` | `<role-instructions>` prefix on a fresh session or a remount |
//! | `turn_append_prompt` | user-text suffix every turn |
//! | `images` | `image` content blocks, markers kept in the text |
//! | `ephemeral` | the session the turn opened is deleted ([`super::AcpEphemeral`]) |
//! | `cx.steer` | [`super::AcpAgent::steer_method`], else a second `session/prompt` in the running turn; one the agent refuses is sent again when that turn ends |
//! | cancel | `session/cancel`, then process-group kill |
//! | `AcpConfig::idle_timeout` | `session/cancel` and a failed turn when the agent goes quiet |

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;
use std::time::Duration;

use parking_lot::Mutex;
use saddler_core::attach::images_in_marker_order;
use saddler_core::event::{COMPACT_DONE, COMPACT_STARTED};
use saddler_core::permission::{allows_server, server_tools, summary_labeled};
use saddler_core::{
    AgentEvent, ContextUsageTracker, ErrorKind, EventSink, HostMcp, McpServerStatus,
    PermissionAsker, PermissionMode, PermissionRequest, ProviderError, Steer, SteerInbox,
    TokenUsage, ToolDisplay, ToolResultEvent, ToolStep, TurnContext, TurnRequest, TurnResult,
    UserImage, standing_in_user_prompt,
};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::agent::{Agent, SessionInfo, select_options, session_error, with_tail};
use super::launch::{Launch, class};
use super::rpc::{AUTH_REQUIRED, BoxFuture, Conn, METHOD_NOT_FOUND, RpcError};
use super::{AcpAgent, AcpToolBlock};

/// How long a cancelled prompt may wind down before the group is killed.
const CANCEL_GRACE: Duration = Duration::from_secs(1);

pub async fn run(
    def: &AcpAgent,
    launch: &Launch,
    policy: Policy,
    idle: Option<Duration>,
    req: TurnRequest,
    cx: TurnContext,
) -> Result<TurnResult, ProviderError> {
    if req.cwd.as_os_str().is_empty() {
        return Err(ProviderError::failed(format!(
            "{}: cwd is required",
            def.label
        )));
    }
    let a = tokio::select! {
        a = Agent::start(launch, &req.cwd) => a
            .map_err(|e| fail(&cx.cancel, format!("{}: {e}", def.label)))?,
        () = cx.cancel.cancelled() => return Err(ProviderError::canceled()),
    };
    let mut opened = None;
    let res = drive(
        def,
        &a,
        &req,
        launch,
        policy,
        idle,
        cx.cancel,
        cx.sink,
        cx.permissions,
        cx.steer,
        &mut opened,
    )
    .await;
    let forget = opened.as_deref().filter(|_| req.ephemeral);
    a.finish(def, launch, &req.cwd, forget).await;
    res
}

/// The ACP session id in the turn's resume handle (`<agent id>:<sid>`).
pub fn resume_id<'r>(def: &AcpAgent, req: &'r TurnRequest) -> Option<&'r str> {
    req.resume_session
        .trim()
        .strip_prefix(def.id.as_str())
        .and_then(|r| r.strip_prefix(':'))
        .filter(|s| !s.is_empty())
}

/// When the agent last showed it is working: updates and permission
/// requests poke it; a permission waiting on the user holds the clock.
#[derive(Default)]
struct Activity {
    poke: Notify,
    asking: AtomicUsize,
}

impl Activity {
    fn poke(&self) {
        self.poke.notify_one();
    }

    /// Returns once `limit` passes with no poke and no open permission
    /// request; never without a limit.
    async fn idle(&self, limit: Option<Duration>) {
        let Some(limit) = limit else {
            return std::future::pending().await;
        };
        loop {
            if tokio::time::timeout(limit, self.poke.notified())
                .await
                .is_err()
                && self.asking.load(Ordering::SeqCst) == 0
            {
                return;
            }
        }
    }
}

fn fail(cancel: &CancellationToken, msg: String) -> ProviderError {
    let kind = if cancel.is_cancelled() {
        ErrorKind::Canceled
    } else {
        ErrorKind::Failed
    };
    ProviderError::new(kind, msg)
}

/// What a call in flight carries.
enum Sent {
    /// The turn's prompt, or a steer the agent took no other way.
    Prompt,
    /// A steer sent as a second prompt, kept in case the agent refuses it.
    Joined(Value),
    /// A steer sent with [`AcpAgent::steer_method`], and its prompt blocks.
    Steer(Steer, Value),
}

/// The calls the agent still has to answer, oldest first.
struct Calls {
    conn: Conn,
    sid: String,
    open: Vec<(Sent, BoxFuture<Result<Value, RpcError>>)>,
}

impl Calls {
    fn send(&mut self, sent: Sent, method: &str, params: Value) {
        let (conn, method) = (self.conn.clone(), method.to_owned());
        let call = Box::pin(async move { conn.call(&method, params).await });
        self.open.push((sent, call));
    }

    fn prompt(&mut self, sent: Sent, blocks: Value) {
        let params = json!({"sessionId": self.sid, "prompt": blocks});
        self.send(sent, "session/prompt", params);
    }

    /// Whether the agent is working on a prompt.
    fn prompting(&self) -> bool {
        self.open.iter().any(|(s, _)| !matches!(s, Sent::Steer(..)))
    }

    /// The next answer, a steer's before a prompt's: the last prompt's ends
    /// the turn. Pending without open calls.
    async fn next(&mut self) -> (Sent, Result<Value, RpcError>) {
        std::future::poll_fn(|cx| {
            for steers in [true, false] {
                for i in 0..self.open.len() {
                    if matches!(self.open[i].0, Sent::Steer(..)) == steers
                        && let Poll::Ready(r) = self.open[i].1.as_mut().poll(cx)
                    {
                        return Poll::Ready((self.open.remove(i).0, r));
                    }
                }
            }
            Poll::Pending
        })
        .await
    }

    /// Stops the turn and waits [`CANCEL_GRACE`] for the open answers.
    async fn cancel(&mut self) {
        let _ = self
            .conn
            .notify("session/cancel", json!({"sessionId": self.sid}))
            .await;
        let _ = tokio::time::timeout(CANCEL_GRACE, async {
            while !self.open.is_empty() {
                let _ = self.next().await;
            }
        })
        .await;
    }
}

/// The next steer; pending once the app drops its sender.
async fn next_steer(inbox: &mut Option<SteerInbox>) -> Steer {
    if let Some(i) = inbox
        && let Some(s) = i.recv().await
    {
        return s;
    }
    *inbox = None;
    std::future::pending().await
}

/// A setup call that gives up on cancel or process exit.
async fn call(
    a: &Agent,
    cancel: &CancellationToken,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    let gone = |m: &str| RpcError {
        code: 0,
        message: m.into(),
    };
    tokio::select! {
        r = a.conn.call(method, params) => r,
        () = cancel.cancelled() => Err(gone("context canceled")),
        () = a.exited() => Err(gone("the agent exited")),
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive(
    def: &AcpAgent,
    a: &Agent,
    req: &TurnRequest,
    launch: &Launch,
    policy: Policy,
    idle: Option<Duration>,
    cancel: CancellationToken,
    sink: Arc<dyn EventSink>,
    permissions: Option<Arc<dyn PermissionAsker>>,
    mut steer: Option<SteerInbox>,
    opened_new: &mut Option<String>,
) -> Result<TurnResult, ProviderError> {
    let servers = mcp_servers(req);
    let session_params = |sid: Option<&str>| {
        let mut p = json!({"cwd": req.cwd, "mcpServers": servers});
        if let Some(s) = sid {
            p["sessionId"] = s.into();
        }
        p
    };
    let setup_err = |what: &str, e: RpcError| {
        fail(
            &cancel,
            with_tail(format!("{} {what}: {e}", def.label), &a.stderr_tail()),
        )
    };

    let old = resume_id(def, req);
    let mut opened = None;
    if let Some(old) = old {
        let method = if a.cap(&["sessionCapabilities", "resume"]) {
            Some("session/resume")
        } else if a.cap(&["loadSession"]) {
            // No update handler is installed yet, so the replay is dropped.
            Some("session/load")
        } else {
            None
        };
        if let Some(m) = method {
            match call(a, &cancel, m, session_params(Some(old))).await {
                Ok(v) => opened = Some((old.to_owned(), SessionInfo::from(&v))),
                Err(_) if cancel.is_cancelled() => return Err(ProviderError::canceled()),
                Err(e) => tracing::warn!(
                    "{} {m} {old:?} failed ({e}): starting a new session",
                    def.label
                ),
            }
        }
    }
    let resumed = opened.is_some();
    let (sid, info) = match opened {
        Some(o) => o,
        None => {
            let v = call(a, &cancel, "session/new", session_params(None))
                .await
                .map_err(|e| {
                    if e.code == AUTH_REQUIRED {
                        ProviderError::new(ErrorKind::Auth, session_error(def, &e))
                    } else {
                        setup_err("session/new", e)
                    }
                })?;
            let Some(sid) = v["sessionId"].as_str().filter(|s| !s.is_empty()) else {
                return Err(ProviderError::failed(format!(
                    "{}: session/new returned no sessionId",
                    def.label
                )));
            };
            *opened_new = Some(sid.to_owned());
            (sid.to_owned(), SessionInfo::from(&v))
        }
    };

    for (method, params, required) in config_calls(&sid, &info, req) {
        if let Err(e) = call(a, &cancel, method, params).await {
            if required || cancel.is_cancelled() {
                return Err(setup_err(method, e));
            }
            tracing::warn!("{} {method} ignored: {e}", def.label);
        }
    }

    let handle = format!("{}:{sid}", def.id);
    let emitter = Arc::new(Emitter::new(sink));
    emitter.emit(AgentEvent::Init {
        session_id: handle.clone(),
        model: req.model.clone(),
        mcp_servers: servers
            .iter()
            .map(|s| McpServerStatus {
                name: s["name"].as_str().unwrap_or_default().to_owned(),
                status: "connected".into(),
            })
            .collect(),
    });

    let state = Arc::new(Mutex::new(State {
        servers: servers
            .iter()
            .filter_map(|s| s["name"].as_str().map(str::to_owned))
            .collect(),
        ..Default::default()
    }));
    let partials = req.include_partials;
    let activity = Arc::new(Activity::default());
    {
        let (state, emitter, sid) = (Arc::clone(&state), Arc::clone(&emitter), sid.clone());
        let activity = Arc::clone(&activity);
        a.conn
            .on_notification(Some(Arc::new(move |method: &str, p: &Value| {
                let xai = is_xai_notification(method);
                if !(xai || method == "session/update")
                    || p["sessionId"].as_str().is_some_and(|s| s != sid)
                {
                    return;
                }
                activity.poke();
                let mut st = state.lock();
                let evs = if xai {
                    st.on_xai_update(&p["update"])
                } else {
                    st.on_update(&p["update"], partials)
                };
                for ev in evs {
                    emitter.emit(ev);
                }
            })));
    }
    {
        let gate = Arc::new(Gate {
            state: Arc::clone(&state),
            emitter: Arc::clone(&emitter),
            asker: permissions,
            cancel: cancel.clone(),
            policy,
            tool_block: def.tool_block,
            host: req.host_mcp.as_ref().map(|h| {
                (
                    format!("mcp__{}__", h.name),
                    server_tools(&h.name, req.allowed_tools.as_deref()),
                )
            }),
            labels: req.host_mcp.clone().unwrap_or_default(),
            own_dir: launch
                .own_dir
                .as_ref()
                .and_then(|d| std::fs::canonicalize(d).ok()),
            cwd: std::fs::canonicalize(&req.cwd).ok(),
        });
        let activity = Arc::clone(&activity);
        a.conn
            .on_request(Some(Arc::new(move |method: String, params: Value| {
                let (gate, activity) = (Arc::clone(&gate), Arc::clone(&activity));
                Box::pin(async move {
                    if method != "session/request_permission" {
                        return Err(RpcError {
                            code: METHOD_NOT_FOUND,
                            message: format!("method not found: {method}"),
                        });
                    }
                    activity.asking.fetch_add(1, Ordering::SeqCst);
                    let answer = gate.permission(&params).await;
                    activity.asking.fetch_sub(1, Ordering::SeqCst);
                    activity.poke();
                    Ok(answer)
                }) as BoxFuture<_>
            })));
    }

    let images = a.cap(&["promptCapabilities", "image"]);
    let blocks = prompt_blocks(
        prompt_text(req, resumed),
        &images_in_marker_order(&req.prompt, &req.images),
        images,
    );
    let started = Instant::now();
    let tail_result = |text: String| TurnResult {
        session_id: handle.clone(),
        subtype: "error_during_execution".into(),
        is_error: true,
        text,
        stderr: a.stderr_tail(),
        duration_ms: elapsed_ms(started),
        ..Default::default()
    };
    let mut calls = Calls {
        conn: a.conn.clone(),
        sid: sid.clone(),
        open: Vec::new(),
    };
    calls.prompt(Sent::Prompt, blocks.into());
    let exited = |msg: String| {
        emitter.detach();
        let msg = with_tail(msg, &a.stderr_tail());
        ProviderError::failed(msg.clone()).with_partial(tail_result(msg))
    };
    // An agent answers a steered turn's prompts together, or ends one and goes
    // on under the next: the turn is over when none is open.
    let mut refused: VecDeque<Value> = VecDeque::new();
    let mut reply = Value::Null;
    let out = loop {
        let (sent, r) = tokio::select! {
            biased;
            r = calls.next() => r,
            () = cancel.cancelled() => {
                // No TurnEnd: cancel settlement owns the footer.
                emitter.detach();
                calls.cancel().await;
                return Err(ProviderError::canceled().with_partial(tail_result("context canceled".into())));
            }
            () = a.exited() => match tokio::time::timeout(Duration::from_millis(500), calls.next()).await {
                Ok((sent, Ok(v))) => (sent, Ok(v)),
                _ => return Err(exited(format!("{} exited before the turn completed", def.label))),
            },
            s = next_steer(&mut steer) => {
                let text = s.stdin_text();
                if text.is_empty() {
                    s.ack(false);
                    continue;
                }
                let pics = images_in_marker_order(&text, &s.images);
                let blocks = Value::from(prompt_blocks(text.clone(), &pics, images));
                if def.steer_method.is_empty() {
                    calls.prompt(Sent::Joined(blocks.clone()), blocks);
                    delivered(&state, &emitter, s);
                } else {
                    let params = json!({"sessionId": sid, "text": text, "content": blocks.clone()});
                    calls.send(Sent::Steer(s, blocks), &def.steer_method, params);
                }
                continue;
            }
            () = activity.idle(idle) => {
                emitter.detach();
                calls.cancel().await;
                let secs = idle.unwrap_or_default().as_secs_f64();
                return Err(exited(format!(
                    "{} stopped responding: nothing from the agent for {secs}s (idle timeout)",
                    def.label
                )));
            }
        };
        match (sent, r) {
            (Sent::Steer(s, _), Ok(_)) => delivered(&state, &emitter, s),
            (Sent::Steer(s, blocks), Err(e)) => {
                tracing::warn!("{} {}: {e}", def.label, def.steer_method);
                calls.prompt(Sent::Joined(blocks.clone()), blocks);
                delivered(&state, &emitter, s);
            }
            (Sent::Joined(blocks), Err(e)) if e.code != 0 && e.code != AUTH_REQUIRED => {
                refused.push_back(blocks);
            }
            (_, Ok(v)) => {
                for ev in state.lock().flush() {
                    emitter.emit(ev);
                }
                reply = v;
            }
            (_, Err(e)) => break Err(e),
        }
        if !calls.prompting() {
            // A steer still unanswered came too late: dropping it says so.
            let Some(blocks) = refused.pop_front() else {
                break Ok(reply);
            };
            calls.prompt(Sent::Prompt, blocks);
        }
    };
    let v = match out {
        Ok(v) => v,
        Err(e) if e.code == AUTH_REQUIRED => {
            emitter.detach();
            return Err(ProviderError::new(ErrorKind::Auth, session_error(def, &e)));
        }
        Err(e) if e.code == 0 => {
            return Err(exited(format!(
                "{} exited before the turn completed",
                def.label
            )));
        }
        Err(e) => return Err(exited(format!("{} session/prompt: {e}", def.label))),
    };
    a.conn.on_notification(None);

    let st = state.lock();
    let (res, frame) = settle(
        &st,
        &v,
        TurnResult {
            session_id: handle,
            stderr: a.stderr_tail(),
            duration_ms: elapsed_ms(started),
            ..Default::default()
        },
    );
    drop(st);
    emitter.finish(AgentEvent::TurnEnd(frame));
    Ok(res)
}

/// Shows a delivered steer, after what the agent wrote before it, and answers
/// the app.
fn delivered(state: &Mutex<State>, emitter: &Emitter, s: Steer) {
    let mut st = state.lock();
    for ev in st.flush().into_iter().chain(s.user_event(true)) {
        emitter.emit(ev);
    }
    drop(st);
    s.ack(true);
}

/// The turn's result from the `session/prompt` reply `v`, and its TurnEnd
/// frame. A failed stop's frame has no duration: not a real turn end.
fn settle(st: &State, v: &Value, base: TurnResult) -> (TurnResult, TurnResult) {
    let mut res = TurnResult {
        subtype: "success".into(),
        text: st.last_text.clone(),
        usage: TokenUsage {
            context_window: st.context_window,
            ..prompt_usage(v)
        },
        ..base
    };
    let failure = match v["stopReason"].as_str().unwrap_or("end_turn") {
        "end_turn" => None,
        "max_tokens" => Some(("error_max_turns", "the model hit its output token limit")),
        "max_turn_requests" => Some(("error_max_turns", "the agent hit its request limit")),
        "refusal" => Some(("error_during_execution", "the model refused to continue")),
        "cancelled" => Some(("error_during_execution", "the agent cancelled the turn")),
        _ => Some(("error_during_execution", "the agent stopped unexpectedly")),
    };
    let Some((subtype, text)) = failure else {
        return (res.clone(), res);
    };
    res.is_error = true;
    res.subtype = subtype.into();
    res.text = text.into();
    let frame = TurnResult {
        duration_ms: 0,
        ..res.clone()
    };
    (res, frame)
}

/// Replays a recorded agent stdout without a process: `session/update`s for
/// Grok's session extension notification (ACP sends extensions with a
/// leading `_`).
fn is_xai_notification(method: &str) -> bool {
    method.trim_start_matches('_') == "x.ai/session_notification"
}

/// `sid` and permission requests go through the turn state and the
/// `session/prompt` reply settles the turn. Returns the events as the turn
/// emits them, before the context tracker, the TurnEnd (session
/// `<agent>:<sid>`) last.
#[cfg(any(test, feature = "testing"))]
#[doc(hidden)]
pub fn replay(fixture: &str, agent: &str, sid: &str, servers: &[&str]) -> Vec<AgentEvent> {
    let mut st = State {
        servers: servers.iter().map(|s| (*s).to_owned()).collect(),
        ..Default::default()
    };
    let mut evs = Vec::new();
    let mut reply = Value::Null;
    for line in fixture.lines() {
        let v: Value = serde_json::from_str(line).unwrap_or_default();
        let p = &v["params"];
        match v["method"].as_str() {
            Some("session/update") if p["sessionId"] == sid => {
                evs.extend(st.on_update(&p["update"], false));
            }
            Some(m) if is_xai_notification(m) && p["sessionId"] == sid => {
                evs.extend(st.on_xai_update(&p["update"]));
            }
            Some("session/request_permission") => {
                let tc = &p["toolCall"];
                let id = tc["toolCallId"].as_str().unwrap_or_default();
                evs.extend(st.tool_events(id, tc, true));
            }
            Some(_) => {}
            None => reply = v["result"].clone(),
        }
    }
    evs.extend(st.flush());
    let base = TurnResult {
        session_id: format!("{agent}:{sid}"),
        ..Default::default()
    };
    evs.push(AgentEvent::TurnEnd(settle(&st, &reply, base).1));
    evs
}

/// The `session/prompt` result's usage (Grok reports it only under `_meta`),
/// with `input_tokens` excluding cached input. Agents disagree on what the
/// fields count: Grok's `inputTokens` includes cached input and Antigravity's
/// does not, OpenCode leaves thinking out of `outputTokens`, and cache writes
/// come as `cachedWriteTokens` or `cacheCreationTokens`. `totalTokens` tells them apart; without
/// it, `inputTokens` is taken to include the cache.
fn prompt_usage(v: &Value) -> TokenUsage {
    let u = if v["usage"].is_object() {
        &v["usage"]
    } else {
        &v["_meta"]["usage"]
    };
    let n = |k: &str| u[k].as_i64().unwrap_or_default();
    let read = n("cachedReadTokens");
    let write = n("cachedWriteTokens").max(n("cacheCreationTokens"));
    let (input, output, total) = (n("inputTokens"), n("outputTokens"), n("totalTokens"));
    let rest = total - input - read - write;
    let (input_tokens, output_tokens) = if total > 0 && rest >= output {
        (input, rest)
    } else if total > 0 {
        ((input - read - write).max(0), (total - input).max(output))
    } else {
        ((input - read - write).max(0), output)
    };
    TokenUsage {
        input_tokens,
        output_tokens,
        cache_read_tokens: read,
        cache_creation_tokens: write,
        context_window: 0,
    }
}

/// `(method, params, required)` to apply the turn's model, effort and mode.
/// A model that cannot be set fails the turn; effort and mode are best effort.
fn config_calls(
    sid: &str,
    info: &SessionInfo,
    req: &TurnRequest,
) -> Vec<(&'static str, Value, bool)> {
    let mut out = Vec::new();
    let set_option =
        |o: &Value, value: &str| json!({"sessionId": sid, "configId": o["id"], "value": value});
    let model = req.model.trim();
    if !model.is_empty() {
        if let Some(o) = info.option("model") {
            if o["currentValue"].as_str() != Some(model) {
                out.push(("session/set_config_option", set_option(o, model), true));
            }
        } else if info.models.is_object() && info.models["currentModelId"].as_str() != Some(model) {
            out.push((
                "session/set_model",
                json!({"sessionId": sid, "modelId": model}),
                true,
            ));
        }
    }
    let effort = req.flags.get("effort").map_or("", |s| s.trim());
    if let Some(o) = info.option("thought_level")
        && !effort.is_empty()
        && o["currentValue"].as_str() != Some(effort)
    {
        out.push(("session/set_config_option", set_option(o, effort), false));
    }
    let want = req.flags.get("mode").map_or("", |s| s.trim());
    if let Some(o) = info.option("mode") {
        let ids: Vec<String> = select_options(o).into_iter().map(|(v, _)| v).collect();
        if let Some(m) = pick_mode(want, o["currentValue"].as_str().unwrap_or_default(), &ids) {
            out.push(("session/set_config_option", set_option(o, &m), false));
        }
    } else if let Some(modes) = info.modes["availableModes"].as_array() {
        let ids: Vec<String> = modes
            .iter()
            .filter_map(|m| m["id"].as_str().map(str::to_owned))
            .collect();
        let cur = info.modes["currentModeId"].as_str().unwrap_or_default();
        if let Some(m) = pick_mode(want, cur, &ids) {
            out.push((
                "session/set_mode",
                json!({"sessionId": sid, "modeId": m}),
                false,
            ));
        }
    }
    out
}

/// The agent mode the app asked for (`flags["mode"]`, e.g. `plan`) when the
/// agent offers it and is not already in it. Modes mean different things per
/// agent (Antigravity `plan` writes a plan and waits for approval), so a
/// read-only allowlist does not pick one: the permission gate enforces it.
fn pick_mode(want: &str, current: &str, ids: &[String]) -> Option<String> {
    (!want.is_empty() && want != current && ids.iter().any(|i| i == want)).then(|| want.into())
}

/// Same rule as Codex's read-only sandbox: [`TurnRequest::read_only`] or a
/// non-empty allowlist without edit tools.
pub fn read_only(req: &TurnRequest) -> bool {
    let allowed = req.allowed_tools.as_deref().unwrap_or_default();
    req.read_only
        || !allowed.is_empty()
            && !allowed
                .iter()
                .any(|t| matches!(t.as_str(), "Edit" | "Write" | "NotebookEdit"))
}

/// What a turn does with a call of one of the agent's own tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    /// A human decides.
    Ask,
    Refuse,
}

/// The turn's rules for the agent's own tools: the gate answers permission
/// requests by them, and the launch switches off what they always refuse.
#[derive(Debug, Clone, Default)]
pub struct Policy {
    read_only: bool,
    /// [`TurnRequest::read_only`]: a command runs only when a human approves
    /// it.
    no_shell: bool,
    pub mode: PermissionMode,
    /// `Ask` with somebody to ask.
    asks: bool,
    /// Pre-approved tools, raw or display name.
    allowed: Vec<String>,
}

impl Policy {
    pub fn new(req: &TurnRequest, can_ask: bool) -> Self {
        Self {
            read_only: read_only(req),
            no_shell: req.read_only,
            mode: req.permission_mode,
            asks: can_ask && req.permission_mode == PermissionMode::Ask,
            allowed: req.allowed_tools.clone().unwrap_or_default(),
        }
    }

    /// Every tool runs unasked, so the agent needs no gate.
    pub fn unrestricted(&self) -> bool {
        self.mode == PermissionMode::Bypass && !self.read_only
    }

    /// The verdict on a tool the allowlist may name as any of `names`, of ACP
    /// `kind`.
    pub fn verdict(&self, names: &[&str], kind: &str) -> Verdict {
        let unlisted = if self.asks {
            Verdict::Ask
        } else {
            Verdict::Refuse
        };
        if self.read_only && matches!(kind, "edit" | "delete" | "move") {
            return Verdict::Refuse;
        }
        if self.no_shell && kind == "execute" {
            return unlisted;
        }
        if self.mode == PermissionMode::Bypass || self.allowed.iter().any(|t| names.contains(&&**t))
        {
            return Verdict::Allow;
        }
        unlisted
    }
}

/// The host MCP server and the turn's extra servers in ACP shape.
pub fn mcp_servers(req: &TurnRequest) -> Vec<Value> {
    let pairs = |m: &BTreeMap<String, String>| {
        m.iter()
            .map(|(k, v)| json!({"name": k, "value": v}))
            .collect::<Vec<_>>()
    };
    let mut out = Vec::new();
    if let Some(h) = req.host_mcp.as_ref().filter(|h| !h.url.is_empty()) {
        out.push(json!({"type": "http", "name": h.name, "url": h.url, "headers": []}));
    }
    for u in &req.mcp_servers {
        let name = u.name.trim();
        if name.is_empty() {
            continue;
        }
        if !u.url.is_empty() {
            out.push(
                json!({"type": "http", "name": name, "url": u.url, "headers": pairs(&u.headers)}),
            );
        } else if !u.command.is_empty() {
            out.push(
                json!({"name": name, "command": u.command, "args": u.args, "env": pairs(&u.env)}),
            );
        }
    }
    out
}

/// The user text. ACP has no system prompt, so role and append notes ride
/// in-band on a fresh (or remounted) session, fenced like Cursor's. A
/// failed resume sends [`TurnRequest::resume_fallback_prompt`].
pub fn prompt_text(req: &TurnRequest, resumed: bool) -> String {
    let body = join(req.prompt_for(resumed), &req.turn_append_prompt);
    if !standing_in_user_prompt(req, resumed) {
        return body;
    }
    let role = join(&req.system_prompt, &req.append_system_prompt);
    if role.is_empty() {
        return body;
    }
    format!("<role-instructions>\n{role}\n</role-instructions>\n\n{body}")
}

/// The text block (attachment markers kept, so ids stay visible) and the
/// images, when the agent `accepts` them.
fn prompt_blocks(text: String, images: &[UserImage], accepts: bool) -> Vec<Value> {
    let mut out = vec![json!({"type": "text", "text": text})];
    if accepts {
        out.extend(
            images
                .iter()
                .map(|i| json!({"type": "image", "mimeType": i.mime, "data": i.data})),
        );
    } else if !images.is_empty() {
        tracing::warn!("acp agent does not accept images; {} dropped", images.len());
    }
    out
}

fn join(a: &str, b: &str) -> String {
    match (a.trim(), b.trim()) {
        ("", b) => b.to_owned(),
        (a, "") => a.to_owned(),
        (a, b) => format!("{a}\n\n{b}"),
    }
}

/// Wall time floored at 1 ms: 0 means "no real turn end".
fn elapsed_ms(started: Instant) -> i64 {
    i64::try_from(started.elapsed().as_millis())
        .unwrap_or(i64::MAX)
        .max(1)
}

/// Serializes emits and closes the stream at the result (or on detach).
struct Emitter {
    sink: Arc<dyn EventSink>,
    gate: Mutex<(bool, ContextUsageTracker)>,
}

impl Emitter {
    fn new(sink: Arc<dyn EventSink>) -> Self {
        Self {
            sink,
            gate: Mutex::new((false, ContextUsageTracker::default())),
        }
    }

    fn emit(&self, mut ev: AgentEvent) {
        let mut g = self.gate.lock();
        if g.0 {
            return;
        }
        g.1.observe(&mut ev);
        self.sink.emit(ev);
    }

    fn detach(&self) {
        self.gate.lock().0 = true;
    }

    fn finish(&self, ev: AgentEvent) {
        self.emit(ev);
        self.detach();
    }
}

#[derive(Default)]
struct Tool {
    /// The agent's own tool name (nonstandard `name`, Antigravity).
    tool: String,
    /// Grok's wire name (`_meta["x.ai/tool"].name`), used for a subagent and
    /// when the kind says nothing: its titles are for display ("Search tools:
    /// \"…\"").
    wire: String,
    kind: String,
    title: String,
    input: String,
    content: Value,
    raw_output: Value,
    status: String,
    stepped: bool,
    done: bool,
}

impl Tool {
    fn merge(&mut self, u: &Value) {
        if !self.stepped {
            if let Some(n) = u["name"].as_str() {
                self.tool = n.into();
            }
            // `use_tool` is Grok's MCP wrapper, named by its title.
            if let Some(n) = u["_meta"]["x.ai/tool"]["name"]
                .as_str()
                .filter(|n| *n != "use_tool")
            {
                self.wire = n.into();
            }
            if let Some(k) = u["kind"].as_str() {
                self.kind = k.into();
            }
            if let Some(t) = u["title"].as_str() {
                self.title = t.into();
            }
        }
        match &u["rawInput"] {
            Value::Null => {}
            Value::Object(m) if m.is_empty() => {}
            v => self.input = v.to_string(),
        }
        if !u["content"].is_null() {
            self.content = u["content"].clone();
        }
        if !u["rawOutput"].is_null() {
            self.raw_output = u["rawOutput"].clone();
        }
        if let Some(s) = u["status"].as_str() {
            self.status = s.into();
        }
    }

    /// The raw step name: the agent's tool name when it sends one, else the
    /// ACP kind, or the title when the kind says nothing (`other`, MCP calls).
    /// MCP calls become `mcp__<server>__<tool>`.
    fn name(&self, servers: &[String]) -> String {
        let mut names = self.mcp_names(servers);
        if names.is_empty() {
            return self.raw_name();
        }
        names.swap_remove(0).1
    }

    /// The servers this may be a call to, each with the call's name there
    /// ([`mcp_names`]); empty for the agent's own tools.
    fn mcp_names(&self, servers: &[String]) -> Vec<(String, String)> {
        let raw = self.raw_name();
        if raw == "call_mcp_tool" {
            return generic_mcp_name(&self.input, servers).into_iter().collect();
        }
        mcp_names(&raw, servers)
    }

    /// Agents without a tool name (OpenCode) say grep and glob with one
    /// `search` kind: grep is titled with its pattern, glob with its directory.
    /// Web search is an `other` call titled "… Web Search: <query>", a subagent
    /// a `think` call. Grok's subagent call is known by its wire name.
    fn raw_name(&self) -> String {
        if !self.tool.is_empty() {
            return self.tool.clone();
        }
        if self.wire == "spawn_subagent" {
            return "task".into();
        }
        let input: Value = serde_json::from_str(&self.input).unwrap_or_default();
        if self.kind == "search" {
            let grep = input["pattern"].as_str().is_some_and(|p| p == self.title)
                || input.get("include").is_some();
            return if grep { "grep" } else { "glob" }.into();
        }
        if self.kind == "other"
            && input["query"].is_string()
            && self.title.to_lowercase().contains("web search")
        {
            return "websearch".into();
        }
        if self.kind == "think" && input["subagent_type"].is_string() {
            return "task".into();
        }
        match self.kind.as_str() {
            "" | "other" if !self.wire.is_empty() => self.wire.clone(),
            "" | "other" if !self.title.is_empty() => self.title.clone(),
            "" => "tool".into(),
            k => k.into(),
        }
    }

    fn step(&mut self, id: &str, servers: &[String]) -> AgentEvent {
        self.stepped = true;
        let name = self.name(servers);
        let input = match mcp_args(&self.input) {
            Some(args) if name.starts_with("mcp__") => args,
            _ if self.input.is_empty() && !self.title.is_empty() => {
                json!({"title": self.title}).to_string()
            }
            _ => self.input.clone(),
        };
        AgentEvent::Step(ToolStep {
            id: id.into(),
            name,
            summary: self.title.clone(),
            input,
            ..Default::default()
        })
    }

    fn result_text(&self) -> String {
        let mut parts = Vec::new();
        for c in self.content.as_array().into_iter().flatten() {
            match c["type"].as_str() {
                Some("content") => {
                    if let Some(t) = c["content"]["text"].as_str() {
                        parts.push(t.to_owned());
                    }
                }
                Some("diff") => {
                    let verb = if c["oldText"].is_null() {
                        "Created"
                    } else {
                        "Edited"
                    };
                    parts.push(format!("{verb} {}", c["path"].as_str().unwrap_or_default()));
                }
                _ => {}
            }
        }
        if !parts.is_empty() {
            return parts.join("\n");
        }
        match &self.raw_output {
            Value::Null => String::new(),
            Value::Object(m) if m.is_empty() => String::new(),
            Value::String(s) => s.clone(),
            v => v["output"]
                .as_str()
                .or_else(|| v["output"]["OkayOutput"].as_str())
                .map_or_else(|| v.to_string(), str::to_owned),
        }
    }
}

/// What one turn's `session/update`s have built up.
#[derive(Default)]
struct State {
    /// The open text (`false`) or thinking (`true`) block.
    open: Option<bool>,
    buf: String,
    last_text: String,
    tools: HashMap<String, Tool>,
    context_window: i64,
    /// This turn's MCP server names.
    servers: Vec<String>,
}

impl State {
    fn flush(&mut self) -> Vec<AgentEvent> {
        let text = std::mem::take(&mut self.buf);
        match self.open.take() {
            _ if text.is_empty() => Vec::new(),
            Some(true) => vec![AgentEvent::Thinking {
                text,
                signature: String::new(),
                uuid: String::new(),
                parent: String::new(),
            }],
            _ => {
                self.last_text.clone_from(&text);
                vec![AgentEvent::Text {
                    text,
                    uuid: String::new(),
                    parent: String::new(),
                }]
            }
        }
    }

    /// Grok's auto-compaction updates. `summary_preview` is only the first
    /// ~100 characters, so no summary is recorded.
    fn on_xai_update(&mut self, u: &Value) -> Vec<AgentEvent> {
        let (status, pre_tokens) = match u["sessionUpdate"].as_str() {
            Some("auto_compact_started") => (COMPACT_STARTED, &u["tokens_used"]),
            Some("auto_compact_completed") => (COMPACT_DONE, &u["tokens_before"]),
            _ => return Vec::new(),
        };
        let mut evs = self.flush();
        evs.push(AgentEvent::Compact {
            status: status.into(),
            trigger: "auto".into(),
            summary: String::new(),
            pre_tokens: pre_tokens.as_i64().unwrap_or_default(),
            uuid: String::new(),
            parent: String::new(),
        });
        evs
    }

    fn on_update(&mut self, u: &Value, partials: bool) -> Vec<AgentEvent> {
        let kind = u["sessionUpdate"].as_str().unwrap_or_default();
        match kind {
            "agent_message_chunk" | "agent_thought_chunk" => {
                let thinking = kind == "agent_thought_chunk";
                let Some(chunk) = u["content"]["text"].as_str().filter(|t| !t.is_empty()) else {
                    return Vec::new();
                };
                let mut out = if self.open == Some(thinking) {
                    Vec::new()
                } else {
                    self.flush()
                };
                self.open = Some(thinking);
                self.buf.push_str(chunk);
                if partials {
                    let (text, parent) = (chunk.to_owned(), String::new());
                    out.push(if thinking {
                        AgentEvent::ThinkingDelta { text, parent }
                    } else {
                        AgentEvent::TextDelta { text, parent }
                    });
                }
                out
            }
            "tool_call" | "tool_call_update" => {
                let Some(id) = u["toolCallId"].as_str().filter(|s| !s.is_empty()) else {
                    return Vec::new();
                };
                self.tool_events(id, u, false)
            }
            "usage_update" => {
                let n = |k: &str| u[k].as_i64().unwrap_or_default();
                self.context_window = n("size");
                vec![AgentEvent::Usage(TokenUsage {
                    input_tokens: n("used"),
                    context_window: n("size"),
                    ..Default::default()
                })]
            }
            _ => Vec::new(),
        }
    }

    /// Merges a tool call; the Step goes out once its input is known (status
    /// past pending, or a permission request), the result once on
    /// completed/failed.
    fn tool_events(&mut self, id: &str, u: &Value, asking: bool) -> Vec<AgentEvent> {
        let t = self.tools.entry(id.to_owned()).or_default();
        t.merge(u);
        let mut evs = Vec::new();
        if !t.stepped && (asking || !matches!(t.status.as_str(), "" | "pending")) {
            evs.push(t.step(id, &self.servers));
        }
        if !t.done && matches!(t.status.as_str(), "completed" | "failed") {
            t.done = true;
            evs.push(AgentEvent::ToolResult(ToolResultEvent {
                id: id.into(),
                name: t.name(&self.servers),
                text: t.result_text(),
                is_error: t.status == "failed"
                    || t.raw_output["exit_code"].as_i64().is_some_and(|c| c != 0),
                ..Default::default()
            }));
        }
        if evs.is_empty() {
            return evs;
        }
        let mut out = self.flush();
        out.extend(evs);
        out
    }
}

/// Answers `session/request_permission`.
struct Gate {
    state: Arc<Mutex<State>>,
    emitter: Arc<Emitter>,
    asker: Option<Arc<dyn PermissionAsker>>,
    cancel: CancellationToken,
    policy: Policy,
    tool_block: AcpToolBlock,
    /// `mcp__<host>__` and the bare host tools the allowlist grants (`None`
    /// = all): those never prompt, the rest are rejected.
    host: Option<(String, Option<BTreeSet<String>>)>,
    /// The host server's tool titles.
    labels: HostMcp,
    /// [`crate::acp::launch::Launch::own_dir`], canonical. Reads and writes
    /// inside it are approved: it is the agent's own state, not the user's
    /// workspace (Antigravity reads its cached MCP tool schemas there before
    /// calling a tool and keeps its plans and task lists there).
    own_dir: Option<PathBuf>,
    /// The working directory, canonical. An agent with an `own_dir` is made to
    /// ask about every read; those in here are approved.
    cwd: Option<PathBuf>,
}

impl Gate {
    async fn permission(&self, params: &Value) -> Value {
        let tc = &params["toolCall"];
        let id = tc["toolCallId"].as_str().unwrap_or_default();
        let (name, kind, input, mcp_call, mcp) = {
            let mut st = self.state.lock();
            for ev in st.tool_events(id, tc, true) {
                self.emitter.emit(ev);
            }
            let t = &st.tools[id];
            let mcp_call = t.raw_name() == "call_mcp_tool";
            let mcp = t.mcp_names(&st.servers);
            let name = t.name(&st.servers);
            (name, t.kind.clone(), t.input.clone(), mcp_call, mcp)
        };
        let opts = &params["options"];
        // The host's own tools never prompt (Codex auto-approves them too):
        // allowed ones run, the rest are refused like the host server would.
        // A shell, edit or fetch named like one is not one and is never
        // pre-approved. Antigravity's `call_mcp_tool` is a real MCP call
        // (server and tool named in its input) though it says `execute`.
        let risky = !mcp_call
            && matches!(
                kind.as_str(),
                "execute" | "edit" | "delete" | "move" | "fetch"
            );
        let on_host = |server: &str| self.host.is_some() && server == self.labels.name;
        let granted = |(server, name): &(String, String)| match &self.host {
            Some((prefix, tools)) if on_host(server) => tools.as_ref().is_none_or(|t| {
                name.strip_prefix(prefix.as_str())
                    .is_some_and(|bare| t.contains(bare))
            }),
            _ => allows_server(&self.policy.allowed, server) || self.policy.allowed.contains(name),
        };
        // A name that fits several servers is approved only when all of them
        // grant it.
        let host_only = !mcp.is_empty() && mcp.iter().all(|(s, _)| on_host(s));
        if !risky && !mcp.is_empty() {
            let ok = mcp.iter().all(granted);
            if ok || host_only {
                return pick(opts, ok, false);
            }
        }
        let d = display(&name, &input);
        let within = |dir: &Option<PathBuf>| dir.as_deref().is_some_and(|p| in_dir(p, &d.input));
        if self.own_dir.is_some()
            && match d.name.as_str() {
                "Read" => within(&self.own_dir) || within(&self.cwd),
                "Write" | "Edit" => within(&self.own_dir),
                _ => false,
            }
        {
            return pick(opts, true, false);
        }
        let names = [name.as_str(), d.name.as_str()];
        let kind = if mcp_call { "other" } else { kind.as_str() };
        let (names, kind) = class(self.tool_block, &name).unwrap_or((&names, kind));
        let names = if host_only || mcp.len() > 1 {
            &[]
        } else {
            names
        };
        let asker = match self.policy.verdict(names, kind) {
            Verdict::Allow => return pick(opts, true, self.policy.mode == PermissionMode::Bypass),
            Verdict::Refuse => return pick(opts, false, false),
            Verdict::Ask => self.asker.as_ref(),
        };
        let Some(asker) = asker else {
            return pick(opts, false, false);
        };
        let ask = asker.ask(PermissionRequest {
            id: id.to_owned(),
            tool: d.name.clone(),
            summary: summary_labeled(&self.labels.tool_label(&d.name), &d.input),
            input,
        });
        tokio::select! {
            d = ask => match d {
                Ok(d) => pick(opts, d.allow, d.remember),
                Err(_) => cancelled(),
            },
            () = self.cancel.cancelled() => cancelled(),
        }
    }
}

/// The input's `file_path` resolves inside `own` (canonical). A new file is
/// resolved through its nearest existing ancestor; relative paths and `..`
/// are refused.
fn in_dir(own: &Path, input: &str) -> bool {
    let Some(path) = serde_json::from_str::<Value>(input)
        .ok()
        .and_then(|v| v["file_path"].as_str().map(PathBuf::from))
    else {
        return false;
    };
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    path.ancestors()
        .find_map(|a| std::fs::canonicalize(a).ok())
        .is_some_and(|p| p.starts_with(own))
}

/// `mcp__<server>__<tool>` for Antigravity's generic `call_mcp_tool`
/// (`{"ServerName":…,"ToolName":…,"Arguments":…}`) on a known server, after
/// that server.
fn generic_mcp_name(input: &str, servers: &[String]) -> Option<(String, String)> {
    let v: Value = serde_json::from_str(input).ok()?;
    let server = v["ServerName"].as_str()?;
    let tool = v["ToolName"].as_str().filter(|t| !t.is_empty())?;
    servers
        .iter()
        .any(|s| s == server)
        .then(|| (server.to_owned(), format!("mcp__{server}__{tool}")))
}

/// The tool's own arguments inside an agent's MCP-call wrapper: Antigravity
/// `call_mcp_tool` (`{"ServerName":…,"Arguments":…}`), Grok `use_tool`
/// (`{"tool_name":…,"tool_input":…}`). A call without arguments is `{}`.
fn mcp_args(input: &str) -> Option<String> {
    let v: Value = serde_json::from_str(input).ok()?;
    let args = if v["ServerName"].is_string() {
        &v["Arguments"]
    } else if v["tool_name"].is_string() {
        &v["tool_input"]
    } else {
        return None;
    };
    match args {
        Value::Null => Some("{}".into()),
        Value::Object(_) => Some(args.to_string()),
        Value::String(s) => serde_json::from_str::<Value>(s)
            .ok()
            .filter(Value::is_object)
            .map(|v| v.to_string()),
        _ => None,
    }
}

/// The servers an MCP call may belong to, each with its
/// `mcp__<server>__<tool>` name, for an agent that names calls its own way:
/// Antigravity `mcp_<server>_<tool>`, Grok `<server>__<tool>`, OpenCode
/// `<server>_<tool>`. One server's name may extend another's, so several can
/// fit; the longest, likeliest one comes first.
fn mcp_names(raw: &str, servers: &[String]) -> Vec<(String, String)> {
    let mut named: Vec<_> = servers
        .iter()
        .filter_map(|s| {
            let tool = [s.clone(), wire_server(s)].iter().find_map(|s| {
                raw.strip_prefix(&format!("mcp__{s}__"))
                    .or_else(|| raw.strip_prefix(&format!("mcp_{s}_")))
                    .or_else(|| raw.strip_prefix(&format!("{s}__")))
                    .or_else(|| raw.strip_prefix(&format!("{s}_")))
                    .filter(|t| !t.is_empty())
            })?;
            Some((s.clone(), format!("mcp__{s}__{tool}")))
        })
        .collect();
    named.sort_by_key(|(s, _)| std::cmp::Reverse(s.len()));
    named
}

/// A server name as OpenCode spells it in tool names: every UTF-16 unit
/// outside `[a-zA-Z0-9_-]` is a `_`.
fn wire_server(name: &str) -> String {
    name.encode_utf16()
        .map(|u| match u8::try_from(u) {
            Ok(b) if b.is_ascii_alphanumeric() || b == b'-' => b.into(),
            _ => '_',
        })
        .collect()
}

fn cancelled() -> Value {
    json!({"outcome": {"outcome": "cancelled"}})
}

/// The option of the wanted kind, falling back within allow or reject.
fn pick(options: &Value, allow: bool, remember: bool) -> Value {
    let want: &[&str] = match (allow, remember) {
        (false, _) => &["reject_once", "reject_always"],
        (true, true) => &["allow_always", "allow_once"],
        (true, false) => &["allow_once", "allow_always"],
    };
    let opts = options.as_array().map(Vec::as_slice).unwrap_or_default();
    for w in want {
        if let Some(id) = opts
            .iter()
            .find(|o| o["kind"].as_str() == Some(w))
            .and_then(|o| o["optionId"].as_str())
        {
            return json!({"outcome": {"outcome": "selected", "optionId": id}});
        }
    }
    cancelled()
}

/// An ACP tool call in the common vocabulary.
pub fn display(name: &str, input: &str) -> ToolDisplay {
    let args = match serde_json::from_str::<Value>(input) {
        Ok(Value::Object(m)) => m,
        _ => Default::default(),
    };
    let s = |keys: &[&str]| {
        keys.iter().find_map(|k| {
            args.get(*k)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
        })
    };
    let path = s(&["file_path", "filePath", "path", "Path"]);
    let canon = match name {
        "execute" | "bash" | "shell" | "run_command" => "Bash",
        "read" | "read_file" => "Read",
        "edit_file" => "Edit",
        "edit" if s(&["content"]).is_some() && s(&["old_string", "oldString"]).is_none() => "Write",
        "edit" | "move" => "Edit",
        "write" | "write_file" => "Write",
        "delete" => "Delete",
        "search" | "grep" => "Grep",
        "glob" => "Glob",
        "fetch" => "WebFetch",
        "search_web" | "websearch" => "WebSearch",
        "invoke_subagent" | "task" => "Task",
        _ => {
            return ToolDisplay {
                name: name.into(),
                input: input.into(),
            };
        }
    };
    let fields: &[(&str, Option<&str>)] = match canon {
        "Bash" => &[
            ("command", s(&["CommandLine", "command", "cmd", "title"])),
            ("description", s(&["toolSummary", "description"])),
        ],
        "Read" | "Delete" => &[("file_path", path)],
        "Edit" => &[
            ("file_path", path),
            (
                "old_string",
                s(&["old_string", "oldString", "oldText", "Target"]),
            ),
            (
                "new_string",
                s(&["new_string", "newString", "newText", "Replacement"]),
            ),
        ],
        "Write" => &[("file_path", path), ("content", s(&["content", "Content"]))],
        "Grep" => &[("pattern", s(&["pattern", "query"])), ("path", path)],
        "Glob" => &[("pattern", s(&["pattern"]))],
        "WebSearch" => &[("query", s(&["query", "Query"]))],
        "Task" => &[
            ("subagent_type", s(&["TypeName", "subagent_type"])),
            ("description", s(&["Role", "description"])),
            ("prompt", s(&["Prompt", "prompt"])),
        ],
        _ => &[("url", s(&["url"]))],
    };
    let mut out: BTreeMap<&str, Value> = fields
        .iter()
        .filter_map(|(k, v)| v.map(|v| (*k, Value::from(v))))
        .collect();
    let line = |k: &str| args.get(k).and_then(Value::as_i64).filter(|n| *n > 0);
    if canon == "Read"
        && let Some(start) = line("StartLine")
    {
        out.insert("offset", start.into());
        if let Some(end) = line("EndLine").filter(|e| *e >= start) {
            out.insert("limit", (end - start + 1).into());
        }
    }
    ToolDisplay {
        name: canon.into(),
        input: if out.is_empty() {
            input.into()
        } else {
            serde_json::to_string(&out).unwrap_or_else(|_| input.into())
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_usage_normalizes_agent_conventions() {
        let t =
            |input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens| TokenUsage {
                input_tokens,
                output_tokens,
                cache_creation_tokens,
                cache_read_tokens,
                context_window: 0,
            };
        let u = |usage: Value| prompt_usage(&json!({ "usage": usage }));
        assert_eq!(
            u(json!({"inputTokens": 50, "outputTokens": 3, "cachedReadTokens": 20})),
            t(30, 3, 0, 20)
        );
        assert_eq!(
            u(
                json!({"inputTokens": 17775, "outputTokens": 4, "totalTokens": 17791, "thoughtTokens": 12})
            ),
            t(17775, 16, 0, 0),
            "OpenCode"
        );
        assert_eq!(
            prompt_usage(
                &json!({"_meta": {"usage": {"inputTokens": 22486, "outputTokens": 27, "totalTokens": 22513, "cachedReadTokens": 2560, "cacheCreationTokens": 0, "reasoningTokens": 26}}})
            ),
            t(19926, 27, 0, 2560),
            "Grok"
        );
        assert_eq!(
            u(
                json!({"inputTokens": 2149, "outputTokens": 22, "cachedReadTokens": 12005, "cachedWriteTokens": 0, "thoughtTokens": 20, "totalTokens": 14176})
            ),
            t(2149, 22, 0, 12005),
            "Antigravity"
        );
        assert_eq!(
            u(
                json!({"inputTokens": 100, "outputTokens": 5, "cacheCreationTokens": 30, "totalTokens": 135})
            ),
            t(100, 5, 30, 0),
            "cacheCreationTokens"
        );
    }

    #[test]
    fn generic_mcp_call_names() {
        let servers = vec!["demo".to_owned()];
        let input = r#"{"Arguments":{"a":2},"ServerName":"demo","ToolName":"add"}"#;
        assert_eq!(
            generic_mcp_name(input, &servers).map(|(_, n)| n).as_deref(),
            Some("mcp__demo__add")
        );
        assert_eq!(
            generic_mcp_name(r#"{"ServerName":"other","ToolName":"add"}"#, &servers),
            None
        );
        assert_eq!(generic_mcp_name(r#"{"ServerName":"demo"}"#, &servers), None);
    }

    #[test]
    fn own_dir_paths() {
        let root = tempfile::tempdir().unwrap();
        let own = root.path().join("own");
        std::fs::create_dir_all(own.join("mcp/app")).unwrap();
        std::fs::create_dir_all(root.path().join("own-sibling")).unwrap();
        let own = std::fs::canonicalize(&own).unwrap();
        let input = |p: &Path| format!(r#"{{"file_path":{:?}}}"#, p.to_string_lossy());
        assert!(in_dir(&own, &input(&own.join("mcp/app/add.json"))));
        assert!(
            in_dir(&own, &input(&own.join("brain/new/plan.md"))),
            "new file"
        );
        assert!(!in_dir(&own, &input(&own.join("../x"))), "parent dir");
        assert!(!in_dir(&own, &input(&root.path().join("own-sibling/x"))));
        assert!(!in_dir(&own, r#"{"file_path":"rel/x"}"#));
        assert!(!in_dir(&own, "{}"));
    }

    /// Antigravity's own tools (as its CLI declares them) in common cards.
    #[test]
    fn antigravity_tools_use_common_cards() {
        let cases = [
            (
                "write_file",
                r#"{"Content":"go 1.22\n","Path":"/w/go.mod"}"#,
                "Write",
                r#"{"content":"go 1.22\n","file_path":"/w/go.mod"}"#,
            ),
            (
                "read_file",
                r#"{"Path":"/w/a.go","StartLine":10,"EndLine":19}"#,
                "Read",
                r#"{"file_path":"/w/a.go","limit":10,"offset":10}"#,
            ),
            (
                "run_command",
                r#"{"CommandLine":"go version","WaitMsBeforeAsync":5000,"toolSummary":"Check Go"}"#,
                "Bash",
                r#"{"command":"go version","description":"Check Go"}"#,
            ),
            (
                "search_web",
                r#"{"query":"tetris rotation","domain":""}"#,
                "WebSearch",
                r#"{"query":"tetris rotation"}"#,
            ),
            (
                "invoke_subagent",
                r#"{"Prompt":"review","Role":"Reviewer","TypeName":"reviewer"}"#,
                "Task",
                r#"{"description":"Reviewer","prompt":"review","subagent_type":"reviewer"}"#,
            ),
        ];
        for (name, input, want_name, want_input) in cases {
            let d = display(name, input);
            assert_eq!(
                (d.name.as_str(), d.input.as_str()),
                (want_name, want_input),
                "{name}"
            );
        }
        let raw = r#"{"Action":"list"}"#;
        assert_eq!(display("manage_task", raw).input, raw);
    }

    #[test]
    fn displays_in_common_vocabulary() {
        let d = display("execute", r#"{"command":"ls","workdir":"/w"}"#);
        assert_eq!(
            (d.name.as_str(), d.input.as_str()),
            ("Bash", r#"{"command":"ls"}"#)
        );
        let d = display("edit", r#"{"content":"bye\n","filePath":"/w/a"}"#);
        assert_eq!(
            (d.name.as_str(), d.input.as_str()),
            ("Write", r#"{"content":"bye\n","file_path":"/w/a"}"#)
        );
        let d = display(
            "edit",
            r#"{"filePath":"/w/a","oldString":"x","newString":"y"}"#,
        );
        assert_eq!(
            (d.name.as_str(), d.input.as_str()),
            (
                "Edit",
                r#"{"file_path":"/w/a","new_string":"y","old_string":"x"}"#
            )
        );
        assert_eq!(display("read", "").name, "Read");
        let d = display(
            "run_command",
            r#"{"CommandLine":"echo hi > hi.txt","WaitMsBeforeAsync":5000,"toolSummary":"s"}"#,
        );
        assert_eq!(
            (d.name.as_str(), d.input.as_str()),
            (
                "Bash",
                r#"{"command":"echo hi > hi.txt","description":"s"}"#
            )
        );
        assert_eq!(
            display("execute", r#"{"title":"ls"}"#).input,
            r#"{"command":"ls"}"#
        );
        let d = display(
            "edit_file",
            r#"{"Path":"/a","Replacement":"bye","Target":"hello"}"#,
        );
        assert_eq!(
            d.input,
            r#"{"file_path":"/a","new_string":"bye","old_string":"hello"}"#
        );
        assert_eq!(
            display("read_file", r#"{"Path":"/a"}"#).input,
            r#"{"file_path":"/a"}"#
        );
        assert_eq!(display("app_done", "{}").input, "{}");
    }

    #[test]
    fn modes_and_options() {
        let ids = ["build".to_owned(), "plan".to_owned()];
        assert_eq!(pick_mode("plan", "build", &ids).as_deref(), Some("plan"));
        assert_eq!(pick_mode("plan", "plan", &ids), None);
        assert_eq!(pick_mode("", "plan", &ids), None);
        assert_eq!(pick_mode("nope", "build", &ids), None);
        let opts = json!([{"optionId": "a", "kind": "allow_once"}, {"optionId": "r", "kind": "reject_once"}]);
        assert_eq!(pick(&opts, true, true)["outcome"]["optionId"], "a");
        assert_eq!(pick(&opts, false, false)["outcome"]["optionId"], "r");
        assert_eq!(pick(&json!([]), true, true), cancelled());
    }

    #[test]
    fn prompt_framing() {
        let req = TurnRequest {
            system_prompt: "You are the Coder.".into(),
            append_system_prompt: "AGENT mode.".into(),
            turn_append_prompt: "Looking at PR #3.".into(),
            prompt: "fix it".into(),
            ..Default::default()
        };
        assert_eq!(
            prompt_text(&req, false),
            "<role-instructions>\nYou are the Coder.\n\nAGENT mode.\n</role-instructions>\n\nfix it\n\nLooking at PR #3."
        );
        assert_eq!(prompt_text(&req, true), "fix it\n\nLooking at PR #3.");
    }

    #[test]
    fn updates_to_events() {
        let mut st = State::default();
        let up = |st: &mut State, v: Value| st.on_update(&v, true);
        up(
            &mut st,
            json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "hm"}}),
        );
        let evs = up(
            &mut st,
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Hi"}}),
        );
        assert_eq!(
            evs.iter().map(AgentEvent::kind).collect::<Vec<_>>(),
            ["thinking", "text_delta"]
        );
        assert!(up(&mut st, json!({"sessionUpdate": "tool_call", "toolCallId": "t", "kind": "execute", "title": "bash", "status": "pending", "rawInput": {}})).is_empty());
        let evs = up(
            &mut st,
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t", "status": "in_progress", "title": "ls", "rawInput": {"command": "ls"}}),
        );
        assert_eq!(
            evs.iter().map(AgentEvent::kind).collect::<Vec<_>>(),
            ["text", "step"]
        );
        let AgentEvent::Step(s) = &evs[1] else {
            panic!()
        };
        assert_eq!(
            (s.name.as_str(), s.summary.as_str(), s.input.as_str()),
            ("execute", "ls", r#"{"command":"ls"}"#)
        );
        let evs = up(
            &mut st,
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t", "status": "completed", "title": "x", "content": [{"type": "content", "content": {"type": "text", "text": "a.txt\n"}}, {"type": "diff", "path": "/a", "oldText": null, "newText": "x"}]}),
        );
        let AgentEvent::ToolResult(r) = &evs[0] else {
            panic!()
        };
        assert_eq!(
            (r.name.as_str(), r.text.as_str(), r.is_error),
            ("execute", "a.txt\n\nCreated /a", false)
        );
        assert!(up(&mut st, json!({"sessionUpdate": "tool_call_update", "toolCallId": "t", "status": "completed"})).is_empty());
        let evs = up(
            &mut st,
            json!({"sessionUpdate": "tool_call", "toolCallId": "u", "kind": "other", "title": "app_done", "status": "failed", "rawOutput": {"output": "nope"}}),
        );
        let AgentEvent::ToolResult(r) = &evs[1] else {
            panic!()
        };
        assert_eq!(
            (r.name.as_str(), r.text.as_str(), r.is_error),
            ("app_done", "nope", true)
        );
        assert_eq!(st.last_text, "Hi");
    }

    /// Antigravity: a `name` field, `in_progress` first, back to `pending`
    /// while asking, no content on completion, `exit_code` in rawOutput.
    #[test]
    fn antigravity_tool_shape() {
        let mut st = State::default();
        let call = json!({"toolCallId": "c", "name": "run_command", "kind": "execute", "title": "echo hi > hi.txt",
            "rawInput": {"CommandLine": "echo hi > hi.txt", "WaitMsBeforeAsync": 5000}});
        let with = |status: &str| {
            let mut v = call.clone();
            v["sessionUpdate"] = "tool_call_update".into();
            v["status"] = status.into();
            v
        };
        let mut steps = 0;
        for status in ["in_progress", "pending", "in_progress"] {
            steps += st
                .on_update(&with(status), false)
                .iter()
                .filter(|e| e.kind() == "step")
                .count();
        }
        steps += st.tool_events("c", &with("pending"), true).len();
        assert_eq!(steps, 1);
        let mut done = with("completed");
        done["rawOutput"] = json!({"output": "boom", "exit_code": 2});
        let evs = st.on_update(&done, false);
        let AgentEvent::ToolResult(r) = &evs[0] else {
            panic!()
        };
        assert_eq!(
            (r.name.as_str(), r.text.as_str(), r.is_error),
            ("run_command", "boom", true)
        );
    }

    /// OpenCode tool calls as captured live: no tool name, only kind and title.
    #[test]
    fn opencode_calls_use_common_cards() {
        let cases = [
            (
                json!({"kind": "search", "title": "private/tmp/w", "rawInput": {"pattern": "*.txt"}}),
                "Glob",
            ),
            (
                json!({"kind": "search", "title": "bye", "rawInput": {"pattern": "bye", "path": "/w", "include": "*.txt"}}),
                "Grep",
            ),
            (
                json!({"kind": "other", "title": "Exa Web Search: opencode acp", "rawInput": {"query": "opencode acp"}}),
                "WebSearch",
            ),
            (
                json!({"kind": "edit", "title": "w/a.txt", "rawInput": {"content": "hello", "filePath": "/w/a.txt"}}),
                "Write",
            ),
            (
                json!({"kind": "execute", "title": "ls", "rawInput": {"command": "ls", "workdir": "/w"}}),
                "Bash",
            ),
            (
                json!({"kind": "fetch", "title": "https://example.com", "rawInput": {"url": "https://example.com"}}),
                "WebFetch",
            ),
            (
                json!({"kind": "think", "title": "Look around", "rawInput": {"description": "Look around", "prompt": "look", "subagent_type": "explore"}}),
                "Task",
            ),
        ];
        for (i, (mut call, want)) in cases.into_iter().enumerate() {
            call["sessionUpdate"] = "tool_call".into();
            call["toolCallId"] = format!("t{i}").into();
            call["status"] = "in_progress".into();
            let mut st = State::default();
            let evs = st.on_update(&call, false);
            let AgentEvent::Step(step) = &evs[0] else {
                panic!("{want}")
            };
            assert_eq!(display(&step.name, &step.input).name, want, "{call}");
        }
    }

    /// Shapes seen live: Antigravity names MCP calls `mcp_<server>_<tool>`,
    /// OpenCode titles them `<server>_<tool>` with kind `other`.
    #[test]
    fn mcp_calls_use_the_common_name() {
        let servers = ["app", "playwright", "app__two", "app.two", "app😀x"].map(String::from);
        for (raw, want) in [
            ("mcp_app_report_finding", &["mcp__app__report_finding"][..]),
            (
                "playwright_browser_click",
                &["mcp__playwright__browser_click"],
            ),
            ("app__report_finding", &["mcp__app__report_finding"]),
            ("mcp__app__done", &["mcp__app__done"]),
            ("app__two__x", &["mcp__app__two__x", "mcp__app__two__x"]),
            ("app_two_x", &["mcp__app.two__x", "mcp__app__two_x"]),
            ("app__x_go", &["mcp__app😀x__go", "mcp__app__x_go"]),
            ("run_command", &[]),
            ("app_", &[]),
        ] {
            let names: Vec<_> = mcp_names(raw, &servers).into_iter().map(|n| n.1).collect();
            assert_eq!(names, want, "{raw}");
        }

        let mut st = State {
            servers: servers.into(),
            ..Default::default()
        };
        let evs = st.on_update(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "m", "kind": "other",
                "title": "app_report_finding", "status": "in_progress", "rawInput": {"title": "t"}}),
            false,
        );
        let AgentEvent::Step(s) = &evs[0] else {
            panic!()
        };
        assert_eq!(s.name, "mcp__app__report_finding");
    }

    /// Grok's live shape: the wire name in `_meta`, a display title later.
    #[test]
    fn grok_steps_use_the_wire_name() {
        let mut st = State::default();
        let meta = json!({"x.ai/tool": {"version": 1, "name": "search_tool",
            "kind": "search_tool", "namespace": "grok_build", "label": "Search Tools"}});
        let mut evs = st.on_update(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "s", "title": "search_tool",
                "rawInput": {"query": "pets"}, "_meta": meta}),
            false,
        );
        evs.extend(st.tool_events(
            "s",
            &json!({"toolCallId": "s", "kind": "other",
                "title": "Search tools: \"selekt sqlite query pets\"",
                "rawInput": {"query": "selekt sqlite query pets"}}),
            true,
        ));
        let names: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Step(s) => Some(s.name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(names, ["search_tool"]);
    }

    /// Live shapes: Antigravity's `call_mcp_tool` and Grok's `use_tool` wrap
    /// the arguments; the step and result carry the tool's own.
    #[test]
    fn wrapped_mcp_calls_carry_the_tool_input_and_output() {
        let mut st = State {
            servers: vec!["app".into()],
            ..Default::default()
        };
        let input = json!({"Arguments": {"a": 1, "b": 2}, "ServerName": "app", "ToolName": "add"});
        let mut evs = st.on_update(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "agy", "name": "call_mcp_tool",
                "kind": "execute", "title": "MCP Tool add", "status": "in_progress", "rawInput": input}),
            false,
        );
        evs.extend(st.on_update(
            &json!({"sessionUpdate": "tool_call_update", "toolCallId": "agy", "status": "completed",
                "rawOutput": "3", "content": [{"type": "content", "content": {"type": "text", "text": "3"}}]}),
            false,
        ));
        let grok =
            json!({"variant": "MCPTool", "tool_name": "app__add", "tool_input": {"a": 1, "b": 2}});
        evs.extend(st.on_update(
            &json!({"sessionUpdate": "tool_call", "toolCallId": "grok", "title": "use_tool",
                "rawInput": {"tool_name": "app__add", "tool_input": {"a": 1, "b": 2}}}),
            false,
        ));
        evs.extend(st.tool_events(
            "grok",
            &json!({"toolCallId": "grok", "kind": "other", "title": "app__add", "rawInput": grok}),
            true,
        ));
        evs.extend(st.on_update(
            &json!({"sessionUpdate": "tool_call_update", "toolCallId": "grok", "status": "completed",
                "rawOutput": {"type": "MCP", "tool_name": "add", "server_name": "app",
                    "output": {"OkayOutput": "3"}}}),
            false,
        ));
        let got: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Step(s) => Some(format!("step {} {}", s.name, s.input)),
                AgentEvent::ToolResult(r) => Some(format!("result {} {}", r.name, r.text)),
                _ => None,
            })
            .collect();
        let want = [
            r#"step mcp__app__add {"a":1,"b":2}"#,
            "result mcp__app__add 3",
        ];
        assert_eq!(got, [want, want].concat());
    }

    fn replay(fixture: &str, sid: &str, servers: &[&str]) -> (Vec<AgentEvent>, TokenUsage) {
        let mut evs = super::replay(fixture, "x", sid, servers);
        let Some(AgentEvent::TurnEnd(r)) = evs.pop() else {
            panic!("no TurnEnd")
        };
        (evs, r.usage)
    }

    fn summary(evs: &[AgentEvent]) -> Vec<String> {
        evs.iter()
            .map(|e| match e {
                AgentEvent::Step(s) => {
                    format!("step {} as {}", s.name, display(&s.name, &s.input).name)
                }
                AgentEvent::ToolResult(r) => {
                    format!("result {} {:?} err={}", r.name, r.text, r.is_error)
                }
                AgentEvent::Text { text, .. } => format!("text {text:?}"),
                AgentEvent::Thinking { text, .. } => format!("thinking {text:?}"),
                AgentEvent::Usage(u) => format!("usage {}/{}", u.input_tokens, u.context_window),
                e => e.kind().to_owned(),
            })
            .collect()
    }

    #[test]
    fn opencode_fixture() {
        let (evs, usage) = replay(
            include_str!("../../tests/fixtures/acp/opencode_turn.jsonl"),
            "ses_1",
            &["app"],
        );
        assert_eq!(
            summary(&evs),
            [
                r#"thinking "Looking around.""#,
                r#"text "Let me check.""#,
                "step glob as Glob",
                r#"result glob "/w/a.txt" err=false"#,
                "step grep as Grep",
                r#"result grep "/w/a.txt:1:bye" err=false"#,
                "step edit as Write",
                r#"result edit "Created /w/b.txt" err=false"#,
                "step execute as Bash",
                r#"result execute "ls: boom" err=true"#,
                "step websearch as WebSearch",
                r#"result websearch "3 results" err=false"#,
                "step mcp__app__report_finding as mcp__app__report_finding",
                r#"result mcp__app__report_finding "reported" err=false"#,
                "usage 5300/200000",
                r#"text "Done.""#,
            ]
        );
        assert_eq!(
            (
                usage.input_tokens,
                usage.output_tokens,
                usage.cache_read_tokens
            ),
            (4100, 120, 1100)
        );
    }

    #[test]
    fn antigravity_fixture() {
        let (evs, _) = replay(
            include_str!("../../tests/fixtures/acp/antigravity_turn.jsonl"),
            "8c1f",
            &["app"],
        );
        assert_eq!(
            summary(&evs),
            [
                r#"thinking "I'll run it.""#,
                "step run_command as Bash",
                r#"result run_command "" err=false"#,
                "step read_file as Read",
                r#"result read_file "hi" err=false"#,
                "step mcp__app__report_finding as mcp__app__report_finding",
                r#"result mcp__app__report_finding "ok" err=false"#,
                "step schedule as schedule",
                r#"result schedule "Not available here." err=true"#,
                "usage 9000/1048576",
                r#"text "pong""#,
            ]
        );
        let AgentEvent::Step(read) = &evs[3] else {
            panic!()
        };
        assert_eq!(
            display(&read.name, &read.input).input,
            r#"{"file_path":"/w/hi.txt","limit":3,"offset":1}"#
        );
    }

    #[test]
    fn grok_auto_compact_becomes_compact_events() {
        let n = |update: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","method":"_x.ai/session_notification","params":{{"sessionId":"g1","update":{update}}}}}"#
            )
        };
        let fixture = [
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Working"}}}}"#.to_owned(),
            n(r#"{"sessionUpdate":"auto_compact_started","tokens_used":9000,"context_window":10000,"percentage":90,"reason":"threshold"}"#),
            n(r#"{"sessionUpdate":"auto_compact_completed","tokens_before":9000,"tokens_after":2000,"summary_preview":"…"}"#),
            n(r#"{"sessionUpdate":"retry_state"}"#),
            r#"{"jsonrpc":"2.0","method":"_x.ai/session_notification","params":{"sessionId":"other","update":{"sessionUpdate":"auto_compact_started","tokens_used":1}}}"#.to_owned(),
        ]
        .join("\n");
        let (evs, _) = replay(&fixture, "g1", &[]);
        assert_eq!(summary(&evs), [r#"text "Working""#, "compact", "compact"]);
        let compacts: Vec<_> = evs
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Compact {
                    status, pre_tokens, ..
                } => Some((status.as_str(), *pre_tokens)),
                _ => None,
            })
            .collect();
        assert_eq!(compacts, [(COMPACT_STARTED, 9000), (COMPACT_DONE, 9000)]);
    }

    #[test]
    fn grok_fixture_reads_meta_usage() {
        let (evs, usage) = replay(
            include_str!("../../tests/fixtures/acp/grok_turn.jsonl"),
            "g1",
            &[],
        );
        assert_eq!(summary(&evs), [r#"text "Hello""#]);
        assert_eq!(
            (
                usage.input_tokens,
                usage.output_tokens,
                usage.cache_read_tokens
            ),
            (100, 12, 800),
            "inputTokens includes the cached 800 (totalTokens 912)"
        );
    }
}
