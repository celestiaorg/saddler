//! The in-process agent loop over `POST /v1/responses` or
//! `/v1/chat/completions`: rounds of model output and tool calls, read-only
//! tools in parallel, halting tools, steers between rounds.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;
use saddler_core::permission::{PROMPT_TOOL_NAME, allows_server};
use saddler_core::{
    AgentEvent, ContextUsageTracker, EventSink, HistorySource, OutputSchema, ProviderError,
    TokenUsage, ToolCallMeta, ToolHost, ToolImage, ToolOutcome, ToolResultEvent, ToolStep,
    TurnContext, TurnRequest, TurnResult, UserImage,
};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::chat::chat_body;
use super::client::{Client, ClientError};
use super::config::{CompatibleApi, CompatibleProvider};
use super::flags::apply_flags;
use super::history::{
    drop_tool_images, harness_history, harness_instructions, tool_images_item, user_item,
};
use super::sse::valid;
use super::types::{
    Event, FunctionCall, InputItem, Request, Tool, Usage, assistant_text, function_call_item,
    function_output_item, function_tool, user_text,
};

/// Read-only calls in one round run concurrently, at most this many at once.
pub const HARNESS_PARALLEL_LIMIT: usize = 8;

/// Run in parallel even without [`ToolSpec::read_only`].
const PARALLEL_TOOL_NAMES: [&str; 3] = ["Read", "Glob", "Grep"];

/// A tool name without its `mcp__<server>__` prefix.
pub fn bare_name(name: &str) -> &str {
    name.strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
        .map_or(name, |(_, tool)| tool)
}

/// `tools = Some("")` (blank) disables every tool on the turn.
pub fn tools_disabled(req: &TurnRequest) -> bool {
    req.tools.as_deref().is_some_and(|t| t.trim().is_empty())
}

/// Whether the turn may call `name`. The permission prompt tool never runs
/// here.
pub fn tool_allowed_on_turn(name: &str, req: &TurnRequest) -> bool {
    if tools_disabled(req) {
        return false;
    }
    let bare = bare_name(name);
    if bare == PROMPT_TOOL_NAME {
        return false;
    }
    let Some(allowed) = &req.allowed_tools else {
        return true;
    };
    let server = match name.strip_prefix("mcp__").and_then(|n| n.split_once("__")) {
        Some((server, _)) => Some(server),
        None => req.host_mcp.as_ref().map(|h| h.name.as_str()),
    };
    allowed.iter().any(|a| a == name || bare_name(a) == bare)
        || server.is_some_and(|s| allows_server(allowed, s))
}

/// Every event runs through the context tracker and reaches the sink one at
/// a time, also from parallel tool tasks.
pub(crate) struct TurnEmitter {
    sink: Arc<dyn EventSink>,
    tracker: Mutex<ContextUsageTracker>,
}

impl TurnEmitter {
    pub(crate) fn new(sink: Arc<dyn EventSink>) -> Self {
        Self {
            sink,
            tracker: Mutex::new(ContextUsageTracker::default()),
        }
    }

    pub(crate) fn emit(&self, mut ev: AgentEvent) {
        let mut tracker = self.tracker.lock();
        tracker.observe(&mut ev);
        self.sink.emit(ev);
    }
}

/// One call's tool output as fed back to the model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CallResult {
    pub text: String,
    pub images: Vec<ToolImage>,
    pub halt: bool,
}

/// Everything one turn needs besides the request.
pub(crate) struct Harness<'a> {
    pub provider: &'a CompatibleProvider,
    pub client: &'a Client,
    pub data_root: Option<std::path::PathBuf>,
    /// Leaves the environment block and repo rules out of the instructions.
    pub omit_environment: bool,
}

impl Harness<'_> {
    pub(crate) async fn run(
        &self,
        req: TurnRequest,
        mut cx: TurnContext,
    ) -> Result<TurnResult, ProviderError> {
        let start = Instant::now();
        let emitter = Arc::new(TurnEmitter::new(Arc::clone(&cx.sink)));
        let mut model = req.model.clone();
        if model.is_empty()
            && let Some(m) = self.provider.models.first()
        {
            model = m.id.clone();
        }
        let tools: Vec<Tool> = match (&cx.tools, tools_disabled(&req)) {
            (Some(host), false) => host
                .tools(req.allowed_tools.as_deref())
                .into_iter()
                .filter(|t| tool_allowed_on_turn(&t.name, &req))
                .map(|t| function_tool(&t.name, &t.description, Some(t.schema)))
                .collect(),
            _ => Vec::new(),
        };
        let mut input = self.build_input(&req, cx.history.as_ref()).await;
        let instructions = harness_instructions(&req, !self.omit_environment);

        let mut usage = Usage::default();
        let mut total = Usage::default();
        let mut text = String::new();
        let mut last_id = String::new();
        let mut rounds: u32 = 0;
        let mut final_text = None;

        emitter.emit(AgentEvent::Init {
            session_id: req.session_id.to_string(),
            model: model.clone(),
            mcp_servers: Vec::new(),
        });

        loop {
            if cx.cancel.is_cancelled() {
                return Err(self.canceled(&req, start, &text, usage, total, &last_id));
            }
            rounds += 1;
            if req.max_turns > 0 && rounds > req.max_turns {
                let mut res = self.result(&req, start, &text, usage, total, &last_id);
                res.is_error = true;
                res.subtype = "error_max_turns".into();
                emitter.emit(AgentEvent::TurnEnd(res.clone()));
                return Ok(res);
            }
            let mut round = self
                .round(
                    &req,
                    &cx.cancel,
                    &model,
                    &instructions,
                    &input,
                    &tools,
                    &emitter,
                )
                .await;
            // No API says which models take images: one that refuses them
            // gets the round again with a note.
            if matches!(round, Err(ClientError::Refused(_))) && drop_tool_images(&mut input) {
                round = self
                    .round(
                        &req,
                        &cx.cancel,
                        &model,
                        &instructions,
                        &input,
                        &tools,
                        &emitter,
                    )
                    .await;
            }
            let round = round
                .map_err(|e| self.round_error(e, &req, start, &text, usage, total, &last_id))?;
            absorb(&round, &mut usage, &mut total, &mut last_id);
            text.push_str(&round.text);
            // The stateless ChatGPT route needs its own output items back,
            // encrypted reasoning included, in place of the rebuilt ones.
            let preserve = self.client.chatgpt && !round.output.is_empty();
            if preserve {
                input.extend(round.output.iter().cloned().filter_map(raw_item));
            } else if !round.text.is_empty() {
                input.push(assistant_text(&round.text));
            }

            let mut halt = false;
            if !round.calls.is_empty() {
                let results =
                    exec_calls(&req, &cx.cancel, cx.tools.as_ref(), &round.calls, &emitter).await;
                if cx.cancel.is_cancelled() {
                    return Err(self.canceled(&req, start, &text, usage, total, &last_id));
                }
                for (call, res) in round.calls.iter().zip(&results) {
                    if !preserve {
                        input.push(function_call_item(
                            &call.call_id,
                            &call.name,
                            &call.arguments,
                        ));
                    }
                    input.push(function_output_item(&call.call_id, &res.text));
                    halt |= res.halt;
                }
                input.extend(tool_images_item(results.iter().flat_map(|r| &r.images)));
            }
            if halt {
                break;
            }
            let steers = cx.steer.as_mut().map(|s| s.drain()).unwrap_or_default();
            if steers.is_empty() {
                if round.calls.is_empty() {
                    final_text = Some(round.text);
                    break;
                }
                continue;
            }
            for s in steers {
                let prompt = if s.is_plain() {
                    s.plain_parts().0
                } else {
                    s.prompt.clone()
                };
                emitter.emit(s.user_event(true).unwrap_or_else(|| {
                    let images = s.images.iter().map(|i| UserImage {
                        data: String::new(),
                        ..i.clone()
                    });
                    AgentEvent::User {
                        text: prompt.clone(),
                        display: String::new(),
                        live_steer: true,
                        images: images.collect(),
                    }
                }));
                input.push(user_item(&prompt, &s.images));
                s.ack(true);
            }
        }

        let mut structured = None;
        if req.output_schema.is_some()
            && let Some(answer) = final_text
        {
            let mut parsed = parse_json(&answer);
            // Tool rounds go without the schema (some servers reject the
            // pair), so a non-JSON answer gets one tool-less round with it.
            if parsed.is_err() && !tools.is_empty() {
                input.push(user_text(SCHEMA_RETRY_PROMPT));
                let round = self
                    .round(
                        &req,
                        &cx.cancel,
                        &model,
                        &instructions,
                        &input,
                        &[],
                        &emitter,
                    )
                    .await
                    .map_err(|e| self.round_error(e, &req, start, &text, usage, total, &last_id))?;
                absorb(&round, &mut usage, &mut total, &mut last_id);
                text.push_str(&round.text);
                parsed = parse_json(&round.text);
            }
            match parsed {
                Ok(v) => structured = Some(v),
                Err(e) => {
                    return Err(ProviderError::failed(format!(
                        "structured output: the reply is not valid JSON ({e})"
                    ))
                    .with_partial(self.result(&req, start, &text, usage, total, &last_id)));
                }
            }
        }
        let mut res = self.result(&req, start, &text, usage, total, &last_id);
        res.structured_output = structured;
        emitter.emit(AgentEvent::TurnEnd(res.clone()));
        Ok(res)
    }

    #[allow(clippy::too_many_arguments)]
    fn round_error(
        &self,
        e: ClientError,
        req: &TurnRequest,
        start: Instant,
        text: &str,
        usage: Usage,
        total: Usage,
        resp_id: &str,
    ) -> ProviderError {
        match e {
            ClientError::Canceled => self.canceled(req, start, text, usage, total, resp_id),
            e => ProviderError::from(e)
                .with_partial(self.result(req, start, text, usage, total, resp_id)),
        }
    }

    async fn build_input(
        &self,
        req: &TurnRequest,
        history: Option<&Arc<dyn HistorySource>>,
    ) -> Vec<InputItem> {
        let mut msgs = Vec::new();
        let mut after = req.history_after_id.clone();
        if let Some(h) = history
            && !req.session_id.is_empty()
        {
            msgs = h.transcript(&req.session_id).await;
            if after.is_empty() {
                after = h.history_after(&req.session_id).await.trim().into();
            }
        }
        let req = TurnRequest {
            history_after_id: after,
            ..req.clone()
        };
        harness_history(&msgs, &req, self.data_root.as_deref())
    }

    #[allow(clippy::too_many_arguments)]
    async fn round(
        &self,
        req: &TurnRequest,
        cancel: &CancellationToken,
        model: &str,
        instructions: &str,
        input: &[InputItem],
        tools: &[Tool],
        emitter: &TurnEmitter,
    ) -> Result<Round, ClientError> {
        let api = self.client.api;
        let mut body = match api {
            CompatibleApi::Responses => serde_json::to_value(Request {
                model: model.into(),
                instructions: instructions.into(),
                input: input.to_vec(),
                tools: tools.to_vec(),
                tool_choice: "auto".into(),
                stream: true,
                store: false,
                parallel_tool_calls: true,
                ..Default::default()
            })
            .map_err(|e| ClientError::Failed(e.to_string()))?,
            CompatibleApi::ChatCompletions => chat_body(model, instructions, input, tools),
        };
        if let Some(schema) = &req.output_schema
            && tools.is_empty()
        {
            set_output_schema(&mut body, api, schema);
        }
        if let (Some(m), Value::Object(map)) = (self.provider.model_by_id(model), &mut body) {
            apply_flags(map, api, &m.flags, &req.flags)
                .map_err(|e| ClientError::Failed(e.to_string()))?;
        }
        let payload = body.to_string();

        let mut st = RoundState {
            label: api.label(),
            keep_output: self.client.chatgpt,
            ..Default::default()
        };
        let streamed = self
            .client
            .stream_json(cancel, payload, &mut |ev| {
                st.on_event(ev, req.include_partials, emitter)
            })
            .await;
        let (text, think) = st.flush_items();
        if let Some(fail) = st.fail {
            return Err(ClientError::Failed(fail));
        }
        streamed?;
        terminal_error(
            st.label,
            &st.status,
            &st.incomplete_reason,
            st.saw_completed,
        )
        .map_err(ClientError::Failed)?;
        if !think.is_empty() {
            emitter.emit(AgentEvent::Thinking {
                text: think,
                signature: String::new(),
                uuid: String::new(),
                parent: String::new(),
            });
        }
        if !text.is_empty() {
            emitter.emit(AgentEvent::Text {
                text: text.clone(),
                uuid: String::new(),
                parent: String::new(),
            });
        }
        let calls = st
            .order
            .iter()
            .filter_map(|id| st.pending.get(id))
            .filter(|c| !c.name.is_empty())
            .cloned()
            .collect();
        Ok(Round {
            calls,
            text,
            usage: st.usage,
            resp_id: st.resp_id,
            output: st.output,
        })
    }

    fn result(
        &self,
        req: &TurnRequest,
        start: Instant,
        text: &str,
        usage: Usage,
        total: Usage,
        resp_id: &str,
    ) -> TurnResult {
        let window = self
            .provider
            .model_by_id(&req.model)
            .map_or(0, |m| m.context_window);
        TurnResult {
            session_id: if resp_id.is_empty() {
                req.session_id.to_string()
            } else {
                resp_id.to_owned()
            },
            subtype: "success".into(),
            text: text.to_owned(),
            duration_ms: start.elapsed().as_millis() as i64,
            usage: TokenUsage {
                input_tokens: responses_fresh_input(usage),
                output_tokens: usage.output_tokens,
                cache_read_tokens: usage.cache_read_tokens,
                context_window: window,
                ..Default::default()
            },
            total: TokenUsage {
                input_tokens: responses_fresh_input(total),
                output_tokens: total.output_tokens,
                cache_read_tokens: total.cache_read_tokens,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn canceled(
        &self,
        req: &TurnRequest,
        start: Instant,
        text: &str,
        usage: Usage,
        total: Usage,
        resp_id: &str,
    ) -> ProviderError {
        ProviderError::canceled().with_partial(self.result(req, start, text, usage, total, resp_id))
    }
}

const SCHEMA_RETRY_PROMPT: &str =
    "Give your final answer now as JSON matching the required schema, with no other text.";

/// The reply as JSON, unwrapped from a ```` ```json ```` fence if it has one.
fn parse_json(text: &str) -> Result<Value, serde_json::Error> {
    let t = text.trim();
    let fenced = t
        .strip_prefix("```")
        .and_then(|r| r.strip_suffix("```"))
        .map(|r| r.strip_prefix("json").unwrap_or(r));
    serde_json::from_str(fenced.unwrap_or(t))
}

/// Folds a round's usage and response id into the turn's.
fn absorb(round: &Round, usage: &mut Usage, total: &mut Usage, last_id: &mut String) {
    if !round.resp_id.is_empty() {
        last_id.clone_from(&round.resp_id);
    }
    if round.usage.input_tokens > 0 || round.usage.output_tokens > 0 {
        *usage = round.usage;
        total.input_tokens += usage.input_tokens;
        total.output_tokens += usage.output_tokens;
        total.cache_read_tokens += usage.cache_read_tokens;
        total.total_tokens += usage.total_tokens;
    }
}

/// Fresh prompt tokens: input minus cache reads (input as is when the
/// provider reports more cached than total).
pub fn responses_fresh_input(u: Usage) -> i64 {
    let fresh = u.input_tokens - u.cache_read_tokens;
    if fresh < 0 { u.input_tokens } else { fresh }
}

/// A round only counts when the response reached a terminal success state.
#[cfg(test)]
pub fn terminal_response_error(status: &str, saw_completed: bool) -> Result<(), String> {
    terminal_error(CompatibleApi::Responses.label(), status, "", saw_completed)
}

fn terminal_error(
    label: &str,
    status: &str,
    incomplete_reason: &str,
    saw_completed: bool,
) -> Result<(), String> {
    match status {
        "incomplete" => return Err(incomplete_error(incomplete_reason)),
        "failed" | "cancelled" | "canceled" => {
            return Err(format!("{label} status {status}"));
        }
        _ => {}
    }
    if saw_completed || status == "completed" {
        return Ok(());
    }
    Err(format!("{label}: stream ended before completion"))
}

/// The user-facing reason an `incomplete` reply stopped.
fn incomplete_error(reason: &str) -> String {
    match reason {
        "max_output_tokens" => "the model hit its output limit before finishing the reply".into(),
        "content_filter" => "the reply was blocked by the content filter".into(),
        "" => "the reply stopped before it finished".into(),
        r => format!("the reply stopped before it finished ({r})"),
    }
}

/// Constrains the reply to `schema`: Responses `text.format`, Chat
/// Completions `response_format`. OpenAI requires a name. Only set on rounds
/// without tools.
fn set_output_schema(body: &mut Value, api: CompatibleApi, schema: &OutputSchema) {
    let name = match schema.name.trim() {
        "" => "output",
        n => n,
    };
    match api {
        CompatibleApi::Responses => {
            body["text"] = json!({"format": {"type": "json_schema", "name": name,
                "schema": schema.schema, "strict": true}});
        }
        CompatibleApi::ChatCompletions => {
            body["response_format"] = json!({"type": "json_schema", "json_schema": {
                "name": name, "schema": schema.schema, "strict": true}});
        }
    }
}

struct Round {
    calls: Vec<FunctionCall>,
    text: String,
    usage: Usage,
    resp_id: String,
    output: Vec<Value>,
}

/// A server output item replayed as is.
fn raw_item(v: Value) -> Option<InputItem> {
    match v {
        Value::Object(m) => Some(InputItem {
            raw: Some(m),
            ..Default::default()
        }),
        _ => None,
    }
}

/// One Responses output item's streamed vs final text.
#[derive(Default)]
struct HarnessItem {
    text_stream: String,
    think_stream: String,
    text_final: String,
    think_final: String,
}

#[derive(Default)]
struct RoundState {
    label: &'static str,
    pending: HashMap<String, FunctionCall>,
    order: Vec<String>,
    items: HashMap<String, HarnessItem>,
    item_order: Vec<String>,
    anon: usize,
    status: String,
    incomplete_reason: String,
    saw_completed: bool,
    fail: Option<String>,
    usage: Usage,
    resp_id: String,
    keep_output: bool,
    output: Vec<Value>,
}

impl RoundState {
    fn item(&mut self, ev: &Event) -> &mut HarnessItem {
        let mut id = ev.item_id.clone();
        if id.is_empty()
            && self
                .items
                .get("")
                .is_some_and(|b| !b.text_final.is_empty() || !b.think_final.is_empty())
        {
            self.anon += 1;
            id = format!("anon-{}", self.anon);
        }
        if !self.items.contains_key(&id) {
            self.item_order.push(id.clone());
        }
        self.items.entry(id).or_default()
    }

    fn on_event(&mut self, ev: Event, partials: bool, emitter: &TurnEmitter) {
        if self.keep_output && !ev.output.is_empty() {
            if ev.r#type == "response.completed" {
                self.output.clear();
            }
            self.output.extend(ev.output.iter().cloned());
        }
        if !ev.response_id.is_empty() {
            self.resp_id = ev.response_id.clone();
        }
        if !ev.status.is_empty() {
            self.status = ev.status.clone();
        }
        if !ev.incomplete_reason.is_empty() {
            self.incomplete_reason = ev.incomplete_reason.clone();
        }
        if ev.r#type == "response.completed" {
            self.saw_completed = true;
        }
        if ev.r#type == "response.incomplete" {
            self.status = "incomplete".into();
        }
        if !ev.error_message.is_empty() || ev.r#type == "error" || ev.r#type == "response.failed" {
            let msg = if ev.error_message.is_empty() {
                &ev.r#type
            } else {
                &ev.error_message
            };
            self.fail = Some(format!("{}: {msg}", self.label));
            return;
        }
        let t = ev.r#type.as_str();
        if t == "response.output_text.delta" || t.ends_with("output_text.delta") {
            if ev.delta.is_empty() {
                return;
            }
            self.item(&ev).text_stream.push_str(&ev.delta);
            if partials {
                emitter.emit(AgentEvent::TextDelta {
                    text: ev.delta.clone(),
                    parent: String::new(),
                });
            }
        } else if t == "response.reasoning_summary_text.delta"
            || t == "response.reasoning_text.delta"
        {
            if ev.delta.is_empty() {
                return;
            }
            self.item(&ev).think_stream.push_str(&ev.delta);
            if partials {
                emitter.emit(AgentEvent::ThinkingDelta {
                    text: ev.delta.clone(),
                    parent: String::new(),
                });
            }
        } else if t == "response.reasoning_summary_text.done" || t == "response.reasoning_text.done"
        {
            let b = self.item(&ev);
            if b.think_stream.is_empty() {
                b.think_final = ev.delta.clone();
            }
        } else if t == "response.output_text.done" {
            let b = self.item(&ev);
            if b.text_stream.is_empty() {
                b.text_final = ev.delta.clone();
            }
        } else if (t == "response.output_item.done" || t.ends_with("output_item.done"))
            && !ev.output_text.is_empty()
        {
            let b = self.item(&ev);
            if b.text_stream.is_empty() {
                b.text_final = ev.output_text.clone();
            }
        } else if let Some(call) = &ev.call {
            let mut c = call.clone();
            let mut id = if c.id.is_empty() {
                c.call_id.clone()
            } else {
                c.id.clone()
            };
            if id.is_empty() {
                id = format!("call-{}", self.order.len());
            }
            if c.call_id.is_empty() {
                c.call_id = id.clone();
            }
            if !self.pending.contains_key(&id) {
                self.order.push(id.clone());
            }
            self.pending.insert(id, c);
        } else if t == "response.function_call_arguments.delta"
            && !ev.delta.is_empty()
            && let Some(p) = self.pending.get_mut(&ev.item_id)
        {
            p.arguments.push_str(&ev.delta);
        }
        if let Some(u) = ev.usage {
            self.usage = u;
        }
    }

    fn flush_items(&self) -> (String, String) {
        let mut text = String::new();
        let mut think = String::new();
        for id in &self.item_order {
            let Some(b) = self.items.get(id) else {
                continue;
            };
            text.push_str(if b.text_stream.is_empty() {
                &b.text_final
            } else {
                &b.text_stream
            });
            think.push_str(if b.think_stream.is_empty() {
                &b.think_final
            } else {
                &b.think_stream
            });
        }
        (text, think)
    }
}

/// Runs one round's calls: read-only tools first, in parallel up to
/// [`HARNESS_PARALLEL_LIMIT`], then the rest in order, stopping after a
/// halting tool or cancellation. Unrun calls keep an empty result.
pub(crate) async fn exec_calls(
    req: &TurnRequest,
    cancel: &CancellationToken,
    tools: Option<&Arc<dyn ToolHost>>,
    calls: &[FunctionCall],
    emitter: &Arc<TurnEmitter>,
) -> Vec<CallResult> {
    let mut out = vec![CallResult::default(); calls.len()];
    if cancel.is_cancelled() {
        return out;
    }
    // The batch is one model message: every Step before any result.
    for call in calls {
        let args = call_args(call);
        emitter.emit(AgentEvent::Step(ToolStep {
            id: call.call_id.clone(),
            name: call.name.clone(),
            summary: args.into(),
            input: args.into(),
            ..Default::default()
        }));
    }
    let specs = tools.map_or_else(Vec::new, |t| t.tools(req.allowed_tools.as_deref()));
    let (parallel, serial): (Vec<usize>, Vec<usize>) = (0..calls.len()).partition(|&i| {
        let name = bare_name(&calls[i].name);
        PARALLEL_TOOL_NAMES.contains(&name)
            || specs
                .iter()
                .any(|s| s.read_only && bare_name(&s.name) == name)
    });
    if !parallel.is_empty() {
        let sem = Arc::new(Semaphore::new(HARNESS_PARALLEL_LIMIT));
        let mut set = tokio::task::JoinSet::new();
        for i in parallel {
            let permit = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                p = Arc::clone(&sem).acquire_owned() => match p {
                    Ok(p) => p,
                    Err(_) => break,
                },
            };
            let (req, cancel, tools, call, emitter) = (
                req.clone(),
                cancel.clone(),
                tools.cloned(),
                calls[i].clone(),
                Arc::clone(emitter),
            );
            set.spawn(async move {
                let _permit = permit;
                (
                    i,
                    exec_one(&req, &cancel, tools.as_ref(), &call, &emitter).await,
                )
            });
        }
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((i, r)) => out[i] = r,
                Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
                Err(_) => {}
            }
        }
    }
    let mut halted = out.iter().any(|r| r.halt);
    for i in serial {
        if cancel.is_cancelled() {
            break;
        }
        if halted {
            emit_result(emitter, &calls[i], SKIPPED_AFTER_HALT, true, Vec::new());
            continue;
        }
        out[i] = exec_one(req, cancel, tools, &calls[i], emitter).await;
        halted = out[i].halt;
    }
    out
}

const SKIPPED_AFTER_HALT: &str = "Not run: an earlier tool call ended the turn.";

fn call_args(call: &FunctionCall) -> &str {
    if valid(&call.arguments) {
        &call.arguments
    } else {
        "{}"
    }
}

fn emit_result(
    emitter: &TurnEmitter,
    call: &FunctionCall,
    text: &str,
    is_error: bool,
    images: Vec<ToolImage>,
) {
    emitter.emit(AgentEvent::ToolResult(ToolResultEvent {
        id: call.call_id.clone(),
        name: call.name.clone(),
        text: text.to_owned(),
        is_error,
        images,
        ..Default::default()
    }));
}

async fn exec_one(
    req: &TurnRequest,
    cancel: &CancellationToken,
    tools: Option<&Arc<dyn ToolHost>>,
    call: &FunctionCall,
    emitter: &TurnEmitter,
) -> CallResult {
    let name = call.name.as_str();
    let args = call_args(call);
    let outcome = if !tool_allowed_on_turn(name, req) {
        None
    } else if let Some(host) = tools {
        Some(
            host.call(
                name,
                args,
                ToolCallMeta {
                    call_id: call.call_id.clone(),
                    cancel: cancel.clone(),
                },
            )
            .await,
        )
    } else {
        Some(ToolOutcome {
            text: format!("unknown tool: {name}"),
            is_error: true,
            ..Default::default()
        })
    };
    let outcome = outcome.unwrap_or_else(|| ToolOutcome {
        text: format!("tool not allowed: {name}"),
        is_error: true,
        ..Default::default()
    });
    emit_result(
        emitter,
        call,
        &outcome.text,
        outcome.is_error,
        outcome.images.clone(),
    );
    CallResult {
        text: outcome.text,
        images: outcome.images,
        halt: !outcome.is_error && outcome.halt,
    }
}
