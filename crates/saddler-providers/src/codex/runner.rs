//! One Codex turn over a per-turn `codex app-server`.
//!
//! | TurnRequest | Codex |
//! |---|---|
//! | `cwd` | `cwd` + process directory |
//! | `model`, flags `effort` / `fast` | thread/turn model, `effort`, `serviceTier` |
//! | flags `context=272k` / `context=1m` | `model_context_window` / `model_auto_compact_token_limit` overrides |
//! | `system_prompt` | `developerInstructions` on thread/start and thread/resume, never also in the user text |
//! | `append_system_prompt` | user-text suffix on a fresh thread or a remount |
//! | `turn_append_prompt` | user-text suffix every turn |
//! | `images` | `image` items (`data:` URLs) after the text, in marker order; markers kept in the text |
//! | `host_mcp`, `mcp_servers` | `-c mcp_servers…` overrides (nothing written to the cwd) |
//! | `resume_session` | thread/resume, falling back to a new thread that gets `resume_fallback_prompt` |
//! | `ephemeral` | `ephemeral` thread (not persisted) |
//! | steers | `turn/steer` (30 s each) |
//! | cancel | `turn/interrupt` + process-group kill |
//! | `read_only`, read-only allowlist, `tools = Some("")` | `read-only` sandbox with network (`gh pr view`); exceptions are declined without a human |
//! | `read_only` | file changes and wider permissions are declined even with a human |
//! | `PermissionMode::Bypass` | `danger-full-access`, approvals `never` |
//! | in an external sandbox ([`RunConfig::external_sandbox`]) | `danger-full-access`; a read-only turn gets approvals `untrusted`, declined without a human |
//!
//! ## Allowlist translation
//!
//! Codex has no per-tool allowlist. The app's Claude-syntax list is read
//! for one bit: a list (empty included) without `Edit`, `Write` or
//! `NotebookEdit` runs in the read-only sandbox, as does `tools = Some("")`
//! (Codex's shell cannot be turned off); anything else gets `workspace-write` (or
//! `danger-full-access` under bypass). Rule syntax (`Bash(git diff:*)`) is
//! ignored and sandbox exceptions reach the human as approval requests. The
//! host server's `mcp__<host>__<tool>` entries become its `enabled_tools`
//! ([`saddler_core::permission::server_tools`]), so Codex only sees the
//! allowed tools; the host server refuses the rest too, so Codex approves
//! what it sees. The other servers' tools follow `permission_mode`
//! ([`mcp_servers_for`]).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use saddler_core::attach::images_in_marker_order;
use saddler_core::message::blank_input;
use saddler_core::permission::{allows_server, server_tools};
use saddler_core::{
    AgentEvent, ContextUsageTracker, ErrorKind, EventSink, Flags, McpServerStatus, PermissionMode,
    ProviderError, TurnContext, TurnRequest, TurnResult, UserImage, standing_in_user_prompt,
};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::codex::approvals::{self, FileItems, McpRules, approval_policy, approval_tool};
use crate::codex::client::Client;
use crate::codex::items::{TurnState, item_completed, item_started, turn_usage};
use crate::codex::mcp::{McpServer, config_overrides};
use crate::codex::rpc::{BoxFuture, Ctx, NotifyFn};
use crate::ClientInfo;
use crate::codex::server::{Server, ServerConfig};
use crate::codex::types::{
    SandboxPolicy, ThreadStartParams, TurnStartParams, TurnSteerParams, UserInput,
};

/// Codex's default GPT-5.6 window. Larger prompts bill at 2× input / 1.5×
/// output.
const GPT56_DEFAULT_CONTEXT_WINDOW: i64 = 272_000;

/// Codex's default window for GPT-6.1 and GPT-6.2 Sol.
const GPT6_SOL_DEFAULT_CONTEXT_WINDOW: i64 = 500_000;

/// Fallback tier when a saved flag still says `fast=true`.
const FAST_SERVICE_TIER: &str = "priority";

const STEER_TIMEOUT: Duration = Duration::from_secs(30);
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(5);

/// The settings a turn runs with.
#[derive(Debug, Clone, Default)]
pub struct RunConfig {
    /// The resolved `codex` binary.
    pub bin: String,
    /// Empty = the ChatGPT login in `home`.
    pub api_key: String,
    /// The provider's `CODEX_HOME`.
    pub home: std::path::PathBuf,
    /// `sandbox_workspace_write.network_access` on writable turns.
    pub network_access: bool,
    /// Extra environment for app-server.
    pub env: std::collections::BTreeMap<String, String>,
    /// Environment variables app-server must not inherit.
    pub env_scrub: Vec<String>,
    /// Copied into `home` when no API key is used.
    pub seed_auth_from: Option<std::path::PathBuf>,
    /// Extra `-c` overrides, applied before `approval_policy`.
    pub config_overrides: Vec<String>,
    /// Runs inside a sandbox of the app's, which stands in for Codex's own
    /// ([`full_access`], [`approval_for`]).
    pub external_sandbox: bool,
    /// Sent in the handshake; its name is the thread's `serviceName`.
    pub client: ClientInfo,
}

/// Runs one turn on a fresh app-server (see the module docs for the request
/// mapping).
pub async fn run(
    rc: RunConfig,
    req: TurnRequest,
    cx: TurnContext,
) -> Result<TurnResult, ProviderError> {
    if req.cwd.to_string_lossy().trim().is_empty() {
        return Err(ProviderError::failed("codex runner: cwd is required"));
    }
    let servers = mcp_servers_for(&req);
    let mut overrides = config_overrides(&servers);
    overrides.extend(long_context_overrides(&req.flags));
    overrides.extend(network_overrides(rc.network_access));
    overrides.extend(rc.config_overrides.iter().cloned());
    // Codex 0.178 takes `untrusted` in thread/start but not as config.
    overrides.push(format!(
        r#"approval_policy="{}""#,
        match approval_for(&req, rc.external_sandbox) {
            "untrusted" => "on-request",
            policy => policy,
        }
    ));
    let api_key = rc.api_key.trim().to_owned();
    let mut env_scrub = rc.env_scrub.clone();
    env_scrub.extend(req.env_scrub.iter().cloned());
    let cfg = ServerConfig {
        bin: rc.bin.clone(),
        home: rc.home.clone(),
        cwd: req.cwd.clone(),
        env: rc.env.clone(),
        seed_auth_from: if api_key.is_empty() {
            rc.seed_auth_from.clone()
        } else {
            None
        },
        api_key,
        config_overrides: overrides,
        env_scrub,
        client: rc.client.clone(),
    };
    let ctx = Ctx::new(cx.cancel.clone());
    let srv = Server::start(&cfg, &ctx)
        .await
        .map_err(|e| fail(&cx, format!("codex start: {e}")))?;
    let res = drive(&srv, &rc, &req, servers, cx).await;
    srv.close().await;
    res
}

/// A cancelled turn's error is a cancel even when it carries a step's wording.
fn fail(cx: &TurnContext, msg: String) -> ProviderError {
    let kind = if cx.cancel.is_cancelled() {
        ErrorKind::Canceled
    } else {
        ErrorKind::Failed
    };
    ProviderError::new(kind, msg)
}

async fn drive(
    srv: &Server,
    rc: &RunConfig,
    req: &TurnRequest,
    servers: Vec<McpServer>,
    cx: TurnContext,
) -> Result<TurnResult, ProviderError> {
    let client = Client::new(srv.conn().clone());
    let file_items = FileItems::default();
    let mut mode = req.permission_mode;
    // An approved exception runs outside the read-only sandbox, and an external
    // sandbox has none: only a human may approve one.
    if read_only(req) && mode == PermissionMode::Bypass {
        mode = PermissionMode::Deny;
    }
    if mode != PermissionMode::Bypass {
        let asker = cx.permissions.clone();
        let cancel = cx.cancel.clone();
        let items = file_items.clone();
        let no_edits = req.read_only;
        let mcp = Arc::new(McpRules {
            host: req.host_mcp.as_ref().map_or_else(String::new, |h| h.name.trim().to_owned()),
            allowed: req.allowed_tools.clone().unwrap_or_default(),
            mode: req.permission_mode,
        });
        srv.conn()
            .on_server_request(Some(Arc::new(move |method: String, params: String| {
                let (asker, cancel, items) = (asker.clone(), cancel.clone(), items.clone());
                let mcp = Arc::clone(&mcp);
                let edits = matches!(approval_tool(&method), Some("Edit" | "Permissions"));
                let mode = match no_edits && edits {
                    true => PermissionMode::Deny,
                    false => mode,
                };
                Box::pin(async move {
                    let asker = asker.as_ref();
                    Ok(match method.as_str() {
                        "mcpServer/elicitation/request" => {
                            approvals::elicitation(&params, &mcp, asker, &cancel).await
                        }
                        _ => {
                            approvals::handle(&method, &params, mode, asker, &cancel, &items).await
                        }
                    })
                }) as BoxFuture<_>
            })));
    }

    let (sandbox, turn_sandbox) = match rc.external_sandbox {
        true => full_access(),
        false => sandbox_for(req, rc.network_access),
    };
    let approval = approval_for(req, rc.external_sandbox);
    let thread_params = ThreadStartParams {
        model: req.model.clone(),
        cwd: req.cwd.to_string_lossy().into_owned(),
        approval_policy: approval.into(),
        sandbox: sandbox.into(),
        developer_instructions: req.system_prompt.clone(),
        service_name: rc.client.name.clone(),
        ephemeral: req.ephemeral.then_some(true),
        ..Default::default()
    };
    let ctx = Ctx::new(cx.cancel.clone());
    let mut resumed = false;
    let thread = if req.resume_session.is_empty() {
        client.thread_start(&ctx, thread_params).await
    } else {
        match client
            .thread_resume(&ctx, &req.resume_session, &thread_params)
            .await
        {
            Ok(t) => {
                resumed = true;
                Ok(t)
            }
            Err(e) => {
                tracing::warn!(
                    "codex thread/resume {:?} failed ({e}): starting a new thread",
                    req.resume_session
                );
                client.thread_start(&ctx, thread_params).await
            }
        }
    };
    let thread =
        thread.map_err(|e| fail(&cx, format!("codex thread: {e}\n{}", srv.stderr_tail())))?;

    let emitter = Arc::new(Emitter::new(Arc::clone(&cx.sink)));
    emitter.emit(AgentEvent::Init {
        session_id: thread.id.clone(),
        model: req.model.clone(),
        mcp_servers: servers
            .iter()
            .map(|s| McpServerStatus {
                name: s.name.clone(),
                status: "connected".into(),
            })
            .collect(),
    });
    let prompt = user_prompt(req, resumed);
    consume_turn(
        srv,
        &client,
        req,
        &thread.id,
        (turn_sandbox, approval),
        prompt,
        cx,
        emitter,
        file_items,
    )
    .await
}

/// The `turn/start` user text. `system_prompt` is already
/// `developerInstructions`, so it is never repeated here. `append_system_prompt` has no Codex flag, so it rides
/// in-band on a fresh thread and on remounts, not on an ordinary resume. A
/// failed resume sends [`TurnRequest::resume_fallback_prompt`].
pub fn user_prompt(req: &TurnRequest, resumed: bool) -> String {
    let prompt = join_append_prompt(req.prompt_for(resumed), &req.turn_append_prompt);
    if !req.append_system_prompt.is_empty() && standing_in_user_prompt(req, resumed) {
        return join_append_prompt(&prompt, &req.append_system_prompt);
    }
    prompt
}

/// The `turn/start` input: the user text, then the images in marker order as
/// `image` items with `data:` URLs (checked against Codex 0.170).
pub fn turn_input(req: &TurnRequest, prompt: String) -> Vec<UserInput> {
    user_input(prompt, &images_in_marker_order(&req.prompt, &req.images))
}

fn user_input(text: String, images: &[UserImage]) -> Vec<UserInput> {
    let images = images
        .iter()
        .map(|i| UserInput::image_data(&i.mime, &i.data));
    std::iter::once(UserInput::text(text)).chain(images).collect()
}

fn join_append_prompt(base: &str, extra: &str) -> String {
    let (base, extra) = (base.trim(), extra.trim());
    match (base.is_empty(), extra.is_empty()) {
        (true, _) => extra.to_owned(),
        (_, true) => base.to_owned(),
        _ => format!("{base}\n\n{extra}"),
    }
}

/// Serializes every emit and closes the stream at the result: no event after
/// it, even from a notification callback already running when the handler
/// was cleared.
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

    /// Stops further events without a result, so cancel settlement owns the
    /// turn footer.
    fn detach(&self) {
        self.gate.lock().0 = true;
    }

    fn finish(&self, mut ev: AgentEvent) {
        let mut g = self.gate.lock();
        g.0 = true;
        g.1.observe(&mut ev);
        self.sink.emit(ev);
    }
}

struct TurnDone {
    status: String,
    error: String,
}

#[allow(clippy::too_many_arguments)]
async fn consume_turn(
    srv: &Server,
    client: &Client,
    req: &TurnRequest,
    thread_id: &str,
    (turn_sandbox, approval): (SandboxPolicy, &'static str),
    prompt: String,
    cx: TurnContext,
    emitter: Arc<Emitter>,
    file_items: FileItems,
) -> Result<TurnResult, ProviderError> {
    let state = Arc::new(Mutex::new(TurnState::default()));
    let (done_tx, mut done_rx) = mpsc::channel::<TurnDone>(1);
    let conn = client.conn().clone();

    // Registered before turn/start so a fast turn/completed (or an early
    // item/started) is not dropped.
    let partials = req.include_partials;
    let handler: NotifyFn = {
        let (state, emitter) = (Arc::clone(&state), Arc::clone(&emitter));
        // Calls whose step came without arguments.
        let argless = Mutex::new(HashSet::new());
        Arc::new(move |method: &str, params: &str| {
            let v = || serde_json::from_str::<Value>(params).unwrap_or_default();
            let text_of = |v: &Value, k: &str| {
                v.get(k)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            let ev = match method {
                "turn/completed" => {
                    let turn = v().get("turn").cloned().unwrap_or_default();
                    let _ = done_tx.try_send(TurnDone {
                        status: text_of(&turn, "status"),
                        error: turn
                            .get("error")
                            .map(|e| text_of(e, "message"))
                            .unwrap_or_default(),
                    });
                    None
                }
                "item/agentMessage/delta" => {
                    let p = v();
                    let mut chunk = text_of(&p, "delta");
                    if chunk.is_empty() {
                        chunk = text_of(&p, "text");
                    }
                    if chunk.is_empty() {
                        return;
                    }
                    state.lock().final_text.push_str(&chunk);
                    partials.then_some(AgentEvent::TextDelta {
                        text: chunk,
                        parent: String::new(),
                    })
                }
                "item/completed" => item_completed(params, &mut state.lock()),
                "item/started" => item_started(params, &mut state.lock(), &file_items),
                // summaryTextDelta is the readable summary (GPT-5.x);
                // textDelta is raw reasoning when a model exposes it.
                "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                    let delta = text_of(&v(), "delta");
                    (partials && !delta.is_empty()).then_some(AgentEvent::ThinkingDelta {
                        text: delta,
                        parent: String::new(),
                    })
                }
                // A boundary between summary sections (index 0 is the first).
                "item/reasoning/summaryPartAdded" => {
                    let idx = v()
                        .get("summaryIndex")
                        .and_then(Value::as_i64)
                        .unwrap_or_default();
                    (partials && idx > 0).then(|| AgentEvent::ThinkingDelta {
                        text: "\n\n".into(),
                        parent: String::new(),
                    })
                }
                "thread/tokenUsage/updated" => Some(state.lock().observe_usage(params)),
                _ => None,
            };
            match &ev {
                Some(AgentEvent::Step(s)) if blank_input(&s.input) => {
                    argless.lock().insert(s.id.clone());
                }
                Some(AgentEvent::ToolResult(r))
                    if argless.lock().remove(&r.id) && !blank_input(&r.input) =>
                {
                    emitter.emit(AgentEvent::ToolInput {
                        id: r.id.clone(),
                        input: r.input.clone(),
                    });
                }
                _ => {}
            }
            if let Some(ev) = ev {
                emitter.emit(ev);
            }
        })
    };
    conn.on_notification(Some(handler));

    // turn/completed has no duration; wall time (floored at 1 ms) lets the
    // result publish session.turn_end and the transcript footer that hosts
    // the findings digest.
    let started = Instant::now();
    let ctx = Ctx::new(cx.cancel.clone());
    let turn = client
        .turn_start(
            &ctx,
            &TurnStartParams {
                thread_id: thread_id.into(),
                input: turn_input(req, prompt),
                model: req.model.clone(),
                cwd: req.cwd.to_string_lossy().into_owned(),
                approval_policy: approval.into(),
                sandbox_policy: Some(turn_sandbox),
                effort: req.flags.get("effort").cloned().unwrap_or_default(),
                service_tier: service_tier_from_flags(&req.flags),
                collaboration: None,
                output_schema: req.output_schema.as_ref().map(|s| s.schema.clone()),
            },
        )
        .await;
    let turn = match turn {
        Ok(t) => t,
        Err(e) => {
            conn.on_notification(None);
            return Err(fail(
                &cx,
                format!("codex turn/start: {e}\n{}", srv.stderr_tail()),
            ));
        }
    };

    // Mid-turn steers (D49). turn_cancel ends the loop when the turn settles.
    let turn_cancel = cx.cancel.child_token();
    let steer_task = cx.steer.map(|mut inbox| {
        let (client, emitter, cancel) = (client.clone(), Arc::clone(&emitter), turn_cancel.clone());
        let (thread_id, turn_id) = (thread_id.to_owned(), turn.id.clone());
        tokio::spawn(async move {
            loop {
                let s = tokio::select! {
                    _ = cancel.cancelled() => return,
                    s = inbox.recv() => match s {
                        Some(s) => s,
                        None => return,
                    },
                };
                // Orchestrator steers go in as is, without the steer prefix
                // Claude's stdin path adds.
                let text = if s.is_plain() {
                    s.plain_parts().0
                } else {
                    s.prompt.trim().to_owned()
                };
                if text.is_empty() {
                    s.ack(false);
                    continue;
                }
                let images = images_in_marker_order(&text, &s.images);
                let ctx = Ctx::new(cancel.clone()).with_timeout(STEER_TIMEOUT);
                let sent = client
                    .turn_steer(
                        &ctx,
                        &TurnSteerParams {
                            thread_id: thread_id.clone(),
                            expected_turn_id: turn_id.clone(),
                            input: user_input(text, &images),
                        },
                    )
                    .await;
                if sent.is_err() {
                    s.ack(false);
                    continue;
                }
                if let Some(user) = s.user_event(true) {
                    emitter.emit(user);
                }
                s.ack(true);
            }
        })
    });
    let settle_steers = async |task: Option<tokio::task::JoinHandle<()>>| {
        turn_cancel.cancel();
        if let Some(t) = task {
            let _ = t.await;
        }
    };

    let tail_result = |text: String, stderr: String| TurnResult {
        session_id: thread_id.into(),
        subtype: "error_during_execution".into(),
        is_error: true,
        text,
        stderr,
        duration_ms: elapsed_ms(started),
        ..Default::default()
    };

    let done = tokio::select! {
        d = done_rx.recv() => d.unwrap_or(TurnDone { status: String::new(), error: String::new() }),
        _ = srv.reaped() => {
            settle_steers(steer_task).await;
            let tail = srv.stderr_tail();
            let mut msg = "codex app-server exited before turn completed".to_owned();
            if !tail.is_empty() {
                msg = format!("{msg}\n{tail}");
            }
            conn.on_notification(None);
            emitter.detach();
            return Err(ProviderError::failed(msg.clone()).with_partial(tail_result(msg, tail)));
        }
        _ = cx.cancel.cancelled() => {
            settle_steers(steer_task).await;
            // No TurnEnd: the app's cancel settlement owns the footer.
            conn.on_notification(None);
            emitter.detach();
            let (client, thread_id, turn_id) = (client.clone(), thread_id.to_owned(), turn.id.clone());
            tokio::spawn(async move {
                let ctx = Ctx::default().with_timeout(INTERRUPT_TIMEOUT);
                let _ = client.turn_interrupt(&ctx, &thread_id, &turn_id).await;
            });
            let partial = tail_result("context canceled".into(), srv.stderr_tail());
            return Err(ProviderError::canceled().with_partial(partial));
        }
    };
    settle_steers(steer_task).await;

    let (mut res, last_message) = {
        let st = state.lock();
        let res = TurnResult {
            session_id: thread_id.into(),
            subtype: "success".into(),
            text: if st.last_message.is_empty() {
                st.final_text.clone()
            } else {
                st.last_message.clone()
            },
            stderr: srv.stderr_tail(),
            usage: turn_usage(&st.usage_last, &st.usage_turn, st.context_window),
            total: st.turn_total(),
            ..Default::default()
        };
        (res, st.last_message.clone())
    };
    let status = done.status.to_lowercase();
    if !status.is_empty() && status != "completed" && status != "success" {
        res.is_error = true;
        res.subtype = "error_during_execution".into();
        if !done.error.is_empty() {
            res.text = done.error;
            // `classify` shows stderr first, which is often an unrelated
            // warning. An expired login is only recognizable there.
            if !matches!(saddler_core::error::classify(None, &res).kind, ErrorKind::LoginExpired(_)) {
                res.stderr.clear();
            }
        }
    } else if req.output_schema.is_some() {
        structured_answer(&mut res, &last_message);
    }
    res.duration_ms = elapsed_ms(started);
    conn.on_notification(None);
    if res.is_error {
        // Persist tokens and context through the result frame, but with no
        // duration, so session.turn_end is not published; settlement stamps
        // the footer on the error note from the returned result.
        let mut frame = res.clone();
        frame.duration_ms = 0;
        emitter.finish(AgentEvent::TurnEnd(frame));
        return Ok(res);
    }
    emitter.finish(AgentEvent::TurnEnd(res.clone()));
    Ok(res)
}

/// Parses the schema-bound final message into `structured_output`; an answer
/// that is not JSON fails the turn rather than passing as free text. The turn
/// itself completed, so its stderr is dropped: `classify` would show it first.
pub fn structured_answer(res: &mut TurnResult, last_message: &str) {
    match serde_json::from_str(last_message.trim()) {
        Ok(v) => {
            res.structured_output = Some(v);
            res.text = last_message.to_owned();
        }
        Err(e) => {
            res.is_error = true;
            res.subtype = "error_structured_output".into();
            res.text = format!("codex: final message is not JSON ({e}): {last_message}");
            res.stderr.clear();
        }
    }
}

/// Wall time since `started`, floored at 1 ms: a 0 would skip
/// session.turn_end and the transcript footer.
pub fn elapsed_ms(started: Instant) -> i64 {
    i64::try_from(started.elapsed().as_millis())
        .unwrap_or(i64::MAX)
        .max(1)
}

/// The host MCP (required, scoped to the allowlist) and the extra servers.
/// Their tools follow `permission_mode`: all approved on `Bypass`, asked about
/// on `Ask`, and on `Deny` only the allowlisted ones are offered (Codex runs
/// a tool it should ask about when approvals are `never` and nothing is
/// sandboxed).
pub fn mcp_servers_for(req: &TurnRequest) -> Vec<McpServer> {
    let mut out = Vec::new();
    if let Some(h) = req
        .host_mcp
        .as_ref()
        .filter(|h| !h.url.is_empty() && !h.name.trim().is_empty())
    {
        let name = h.name.trim();
        out.push(McpServer {
            name: name.into(),
            url: h.url.clone(),
            required: true,
            enabled_tools: server_tools(name, req.allowed_tools.as_deref())
                .map(|t| t.into_iter().collect()),
            ..Default::default()
        });
    }
    for u in &req.mcp_servers {
        let name = u.name.trim();
        if name.is_empty() {
            continue;
        }
        let allowed = req.allowed_tools.as_deref().unwrap_or_default();
        let refuse = req.permission_mode == PermissionMode::Deny && !allows_server(allowed, name);
        out.push(McpServer {
            name: name.into(),
            url: u.url.clone(),
            command: u.command.clone(),
            args: u.args.clone(),
            env: u.env.clone(),
            http_headers: u.headers.clone(),
            ask: req.permission_mode == PermissionMode::Ask,
            required: false,
            enabled_tools: refuse
                .then(|| server_tools(name, Some(allowed)))
                .flatten()
                .map(|t| t.into_iter().collect()),
        });
    }
    out
}

/// The thread sandbox and turn policy. A read-only allowlist or
/// `tools = Some("")` still gets network so `gh pr view` / `gh pr diff` work.
/// Bypass on a writable turn is `danger-full-access`.
///
/// Inside an external sandbox Codex's own cannot start (its bubblewrap needs
/// user namespaces, which an unprivileged box lacks), so every turn gets
/// [`full_access`] there instead ([`approval_for`]).
pub fn sandbox_for(req: &TurnRequest, network: bool) -> (&'static str, SandboxPolicy) {
    if read_only(req) {
        return (
            "read-only",
            SandboxPolicy {
                typ: "readOnly".into(),
                network_access: true,
            },
        );
    }
    if req.permission_mode == PermissionMode::Bypass {
        return full_access();
    }
    (
        "workspace-write",
        SandboxPolicy {
            typ: "workspaceWrite".into(),
            network_access: network,
        },
    )
}

/// The `danger-full-access` thread sandbox and turn policy.
pub fn full_access() -> (&'static str, SandboxPolicy) {
    (
        "danger-full-access",
        SandboxPolicy {
            typ: "dangerFullAccess".into(),
            network_access: false,
        },
    )
}

/// [`TurnRequest::read_only`], a read-only allowlist or `tools = Some("")`.
fn read_only(req: &TurnRequest) -> bool {
    req.read_only
        || req.tools.as_deref() == Some("") || read_only_allowlist(req.allowed_tools.as_deref())
}

/// The approval policy. A read-only turn in an external sandbox, which has
/// full access there, asks before anything that is not a known-safe read.
pub fn approval_for(req: &TurnRequest, external_sandbox: bool) -> &'static str {
    match external_sandbox && read_only(req) {
        true => "untrusted",
        false => approval_policy(req.permission_mode),
    }
}

/// An allowlist (empty included) without edit tools.
fn read_only_allowlist(allowed: Option<&[String]>) -> bool {
    allowed.is_some_and(|a| {
        !a.iter()
            .any(|t| matches!(t.as_str(), "Edit" | "Write" | "NotebookEdit"))
    })
}

/// Lifts the workspace-write sandbox's network block.
pub fn network_overrides(on: bool) -> Vec<String> {
    if on {
        vec!["sandbox_workspace_write.network_access=true".into()]
    } else {
        Vec::new()
    }
}

/// Sets Codex's window, compacting at 90%, from the Context flag: an explicit
/// 272K holds on models with a larger default, and anything above it except
/// 500K raises the window to Codex's 872K cap.
pub fn long_context_overrides(flags: &Flags) -> Vec<String> {
    let window = parse_context_flag(flags.get("context").map_or("", String::as_str));
    if window < GPT56_DEFAULT_CONTEXT_WINDOW || window == GPT6_SOL_DEFAULT_CONTEXT_WINDOW {
        return Vec::new();
    }
    let window = match window {
        GPT56_DEFAULT_CONTEXT_WINDOW => window,
        _ => 872_000,
    };
    vec![
        format!("model_context_window={window}"),
        format!("model_auto_compact_token_limit={}", window / 10 * 9),
    ]
}

/// `272k` / `1m` / `1.5M` in tokens; 0 when empty or not positive.
pub fn parse_context_flag(s: &str) -> i64 {
    let s = s.trim().to_lowercase();
    let (num, mult) = if let Some(n) = s.strip_suffix('m') {
        (n, 1_000_000.0)
    } else if let Some(n) = s.strip_suffix('k') {
        (n, 1_000.0)
    } else {
        (s.as_str(), 1.0)
    };
    match go_parse_float(num.trim()) {
        Some(f) if f > 0.0 => (f * mult) as i64,
        _ => 0,
    }
}

/// A float: decimal and hex (`0x1p-2`) literals with digit-separating
/// underscores, an optional sign, and inf/infinity/nan.
fn go_parse_float(s: &str) -> Option<f64> {
    let (neg, body) = match s.as_bytes().first() {
        Some(b'+') => (false, &s[1..]),
        Some(b'-') => (true, &s[1..]),
        _ => (false, s),
    };
    let lower = body.to_ascii_lowercase();
    let v = match lower.as_str() {
        "inf" | "infinity" => f64::INFINITY,
        "nan" => f64::NAN,
        _ if lower.starts_with("0x") => parse_hex_float(&lower[2..])?,
        _ => {
            if !underscores_ok(&lower, false) {
                return None;
            }
            lower.replace('_', "").parse::<f64>().ok()?
        }
    };
    Some(if neg { -v } else { v })
}

/// An underscore must sit between two digits (or right after a
/// base prefix).
fn underscores_ok(s: &str, hex: bool) -> bool {
    let b = s.as_bytes();
    let digit = |c: u8| {
        if hex {
            c.is_ascii_hexdigit()
        } else {
            c.is_ascii_digit()
        }
    };
    b.iter().enumerate().all(|(i, &c)| {
        c != b'_'
            || (i + 1 < b.len() && digit(b[i + 1]) && (i == 0 && hex || i > 0 && digit(b[i - 1])))
    })
}

/// The part after `0x`: hex mantissa with an optional point, and a required
/// binary exponent `p±d`.
fn parse_hex_float(s: &str) -> Option<f64> {
    let (mant, exp) = s.split_once('p')?;
    if !underscores_ok(mant, true) || !underscores_ok(exp.trim_start_matches(['+', '-']), false) {
        return None;
    }
    let mant = mant.replace('_', "");
    let exp: i32 = exp.replace('_', "").parse().ok()?;
    let (int, frac) = mant.split_once('.').unwrap_or((&mant, ""));
    if int.is_empty() && frac.is_empty() {
        return None;
    }
    let mut v = 0f64;
    for c in int.chars().chain(frac.chars()) {
        v = v * 16.0 + f64::from(c.to_digit(16)?);
    }
    let shift = exp - 4 * i32::try_from(frac.len()).ok()?;
    Some(v * 2f64.powi(shift))
}

/// The `turn/start` service tier: the Fast flag's tier id (legacy
/// `true`/`on` mean `priority`), or a legacy `serviceTier` flag, which wins.
pub fn service_tier_from_flags(flags: &Flags) -> String {
    let get = |k: &str| flags.get(k).map_or("", |v| v.trim());
    let legacy = get("serviceTier");
    if !legacy.is_empty() {
        return match legacy.to_lowercase().as_str() {
            "standard" | "default" | "off" | "false" => String::new(),
            _ => legacy.to_owned(),
        };
    }
    let fast = get("fast");
    match fast.to_lowercase().as_str() {
        "" | "false" | "off" | "0" | "standard" | "default" => String::new(),
        "true" | "on" | "1" => FAST_SERVICE_TIER.into(),
        _ => fast.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(v: &[&str]) -> Option<Vec<String>> {
        Some(v.iter().map(|s| (*s).to_owned()).collect())
    }

    fn flags(pairs: &[(&str, &str)]) -> Flags {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn user_text_omits_system_prompt() {
        let r = TurnRequest {
            system_prompt: "You are a release bot: long charter.".into(),
            prompt: "where are we?".into(),
            ..Default::default()
        };
        assert_eq!(user_prompt(&r, false), "where are we?");
        let nudge = TurnRequest {
            system_prompt: "You are a release bot.".into(),
            append_system_prompt: "Name the chat.".into(),
            prompt: "hi".into(),
            ..Default::default()
        };
        assert_eq!(user_prompt(&nudge, false), "hi\n\nName the chat.");
    }

    #[test]
    fn user_text_omits_plan_and_resume_standing() {
        let plan = "Plan: touch foo.go";
        let first = TurnRequest {
            system_prompt: format!("You are the Coder.\n\n{plan}"),
            append_system_prompt: "This chat is in AGENT mode.".into(),
            prompt: "do the thing".into(),
            ..Default::default()
        };
        let got = user_prompt(&first, false);
        assert!(!got.contains(plan) && got.contains("AGENT mode") && got.contains("do the thing"));
        let resumed = TurnRequest {
            prompt: "and persist it".into(),
            resume_session: "thread-1".into(),
            ..first.clone()
        };
        assert_eq!(user_prompt(&resumed, true), "and persist it");
        let subject = TurnRequest {
            append_system_prompt: "This chat is in AGENT mode.".into(),
            turn_append_prompt: "The operator is looking at GitHub pull request #3.".into(),
            prompt: "what changed?".into(),
            resume_session: "thread-1".into(),
            ..Default::default()
        };
        let got = user_prompt(&subject, true);
        assert_eq!(
            got,
            "what changed?\n\nThe operator is looking at GitHub pull request #3."
        );
        let remount = TurnRequest {
            append_system_prompt: "This chat is in PLAN mode.".into(),
            prompt: "continue".into(),
            resume_session: "thread-1".into(),
            refresh_standing: true,
            ..Default::default()
        };
        assert!(user_prompt(&remount, true).contains("PLAN mode"));
    }

    #[test]
    fn sandbox_follows_allowlist() {
        let coder = |tools: &[&str]| TurnRequest {
            allowed_tools: strs(tools),
            ..Default::default()
        };
        let (s, p) = sandbox_for(&coder(&["Read", "Grep", "Bash"]), false);
        assert_eq!(
            (s, p.typ.as_str(), p.network_access),
            ("read-only", "readOnly", true)
        );
        let (s, p) = sandbox_for(&coder(&["Read", "Edit", "Write", "Bash"]), false);
        assert_eq!(
            (s, p.typ.as_str(), p.network_access),
            ("workspace-write", "workspaceWrite", false)
        );
        assert_eq!(
            serde_json::to_string(&p).unwrap(),
            r#"{"type":"workspaceWrite"}"#
        );
        let (_, on) = sandbox_for(&coder(&["Read", "Edit", "Write", "Bash"]), true);
        assert_eq!(
            serde_json::to_string(&on).unwrap(),
            r#"{"type":"workspaceWrite","networkAccess":true}"#
        );
        let (s, p) = sandbox_for(&TurnRequest::default(), false);
        assert_eq!(
            (s, p.typ.as_str(), p.network_access),
            ("workspace-write", "workspaceWrite", false)
        );
        let (_, p) = sandbox_for(&coder(&["Read"]), false);
        assert_eq!(
            serde_json::to_string(&p).unwrap(),
            r#"{"type":"readOnly","networkAccess":true}"#
        );
        let (s, p) = sandbox_for(&coder(&[]), false);
        assert_eq!((s, p.typ.as_str()), ("read-only", "readOnly"));
        let no_tools = TurnRequest {
            tools: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(sandbox_for(&no_tools, false).0, "read-only");
        let no_tools_edit = TurnRequest {
            tools: Some(String::new()),
            ..coder(&["Edit"])
        };
        assert_eq!(sandbox_for(&no_tools_edit, false).0, "read-only");
    }

    #[test]
    fn bypass_is_danger_full_access() {
        let edit = TurnRequest {
            allowed_tools: strs(&["Read", "Edit", "Write", "Bash"]),
            permission_mode: PermissionMode::Bypass,
            ..Default::default()
        };
        let (s, p) = sandbox_for(&edit, true);
        assert_eq!(
            (s, p.typ.as_str(), p.network_access),
            ("danger-full-access", "dangerFullAccess", false)
        );
        let read_only = TurnRequest {
            allowed_tools: strs(&["Read", "Grep"]),
            permission_mode: PermissionMode::Bypass,
            ..Default::default()
        };
        let (s, p) = sandbox_for(&read_only, false);
        assert_eq!((s, p.network_access), ("read-only", true));
        let none = TurnRequest {
            allowed_tools: Some(Vec::new()),
            permission_mode: PermissionMode::Bypass,
            ..Default::default()
        };
        assert_eq!(sandbox_for(&none, false).0, "read-only");
    }

    #[test]
    fn overrides() {
        assert!(network_overrides(false).is_empty());
        assert_eq!(
            network_overrides(true),
            ["sandbox_workspace_write.network_access=true"]
        );
        assert!(long_context_overrides(&Flags::new()).is_empty());
        assert_eq!(
            long_context_overrides(&flags(&[("context", "272k")])),
            [
                "model_context_window=272000",
                "model_auto_compact_token_limit=244800"
            ]
        );
        assert!(long_context_overrides(&flags(&[("context", "500k")])).is_empty());
        assert_eq!(
            long_context_overrides(&flags(&[("context", "1m")])),
            [
                "model_context_window=872000",
                "model_auto_compact_token_limit=784800"
            ]
        );
        for (s, want) in [
            ("", 0),
            ("272k", 272_000),
            ("1M", 1_000_000),
            ("1.5m", 1_500_000),
            ("x", 0),
            ("-1k", 0),
            ("500", 500),
        ] {
            assert_eq!(parse_context_flag(s), want, "{s}");
        }
    }

    #[test]
    fn service_tiers() {
        for (f, want) in [
            (flags(&[]), ""),
            (flags(&[("fast", "false")]), ""),
            (flags(&[("fast", "true")]), "priority"),
            (flags(&[("fast", "on")]), "priority"),
            (flags(&[("fast", "priority")]), "priority"),
            (flags(&[("fast", "turbo")]), "turbo"),
            (flags(&[("serviceTier", "standard")]), ""),
            (flags(&[("serviceTier", "priority")]), "priority"),
            (
                flags(&[("serviceTier", "priority"), ("fast", "false")]),
                "priority",
            ),
        ] {
            assert_eq!(service_tier_from_flags(&f), want, "{f:?}");
        }
    }

    #[test]
    fn elapsed() {
        assert!(elapsed_ms(Instant::now() - Duration::from_millis(1500)) >= 1400);
        assert_eq!(elapsed_ms(Instant::now() + Duration::from_secs(1)), 1);
    }

    #[test]
    fn mcp_servers() {
        let r = TurnRequest {
            host_mcp: Some(saddler_core::HostMcp {
                name: "app".into(),
                url: "http://127.0.0.1:1/t/mcp".into(),
                ..Default::default()
            }),
            mcp_servers: vec![
                saddler_core::McpAttach {
                    name: " ".into(),
                    ..Default::default()
                },
                saddler_core::McpAttach {
                    name: "linear".into(),
                    url: "https://mcp.linear.app/mcp".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let got = mcp_servers_for(&r);
        let names: Vec<_> = got.iter().map(|s| (s.name.as_str(), s.required)).collect();
        assert_eq!(names, [("app", true), ("linear", false)]);
        let tools = |t: &[&str]| Some(t.iter().map(|t| (*t).to_owned()).collect::<Vec<_>>());
        assert_eq!(got[0].enabled_tools, None);
        assert_eq!(got[1].enabled_tools, tools(&[]), "nothing pre-approved");
        let listed = &["Read", "mcp__app__ok", "mcp__linear__x"][..];
        for (mode, allowed, linear, ask) in [
            (PermissionMode::Deny, listed, tools(&["x"]), false),
            (PermissionMode::Deny, &["mcp__linear"], None, false),
            (PermissionMode::Ask, listed, None, true),
            (PermissionMode::Bypass, listed, None, false),
        ] {
            let got = mcp_servers_for(&TurnRequest {
                allowed_tools: tools(allowed),
                permission_mode: mode,
                ..r.clone()
            });
            assert!(got[0].enabled_tools.is_some());
            assert!(!got[0].ask, "the host server is never asked about");
            assert_eq!((&got[1].enabled_tools, got[1].ask), (&linear, ask), "{mode:?}");
        }
    }

    fn img(id: &str, mime: &str, data: &str) -> saddler_core::UserImage {
        saddler_core::UserImage {
            id: id.into(),
            mime: mime.into(),
            data: data.into(),
            ..Default::default()
        }
    }

    fn wire(input: &[UserInput]) -> String {
        serde_json::to_string(input).unwrap()
    }

    #[test]
    fn turn_input_text_then_images_in_marker_order() {
        use saddler_core::attach::marker;
        let req = TurnRequest {
            prompt: format!("compare {} with {}", marker("b"), marker("a")),
            turn_append_prompt: "Be brief.".into(),
            images: vec![img("a", "image/png", "QUFB"), img("b", "image/jpeg", "QkJC")],
            ..Default::default()
        };
        let input = turn_input(&req, user_prompt(&req, false));
        assert_eq!(
            wire(&input),
            r#"[{"type":"text","text":"compare ⟦attachment:b⟧ with ⟦attachment:a⟧\n\nBe brief."},{"type":"image","url":"data:image/jpeg;base64,QkJC"},{"type":"image","url":"data:image/png;base64,QUFB"}]"#
        );
    }

    #[test]
    fn turn_input_without_images_is_text_only() {
        let req = TurnRequest {
            prompt: "hi".into(),
            ..Default::default()
        };
        assert_eq!(
            wire(&turn_input(&req, user_prompt(&req, false))),
            r#"[{"type":"text","text":"hi"}]"#
        );
    }

    #[test]
    fn turn_input_marker_without_image_stays_text() {
        use saddler_core::attach::marker;
        let req = TurnRequest {
            prompt: format!("{} and {}", marker("gone"), marker("a")),
            images: vec![img("a", "image/png", "QUFB")],
            ..Default::default()
        };
        assert_eq!(
            wire(&turn_input(&req, user_prompt(&req, false))),
            r#"[{"type":"text","text":"⟦attachment:gone⟧ and ⟦attachment:a⟧"},{"type":"image","url":"data:image/png;base64,QUFB"}]"#
        );
    }
}
