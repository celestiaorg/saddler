//! `POST /v1/chat/completions`: the harness's Responses-shaped input as chat
//! messages, and chat chunks (or a whole `chat.completion`) as the same
//! [`Event`]s the Responses parser yields, so one agent loop serves both.

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use super::types::{Event, FunctionCall, InputItem, Tool, Usage};

/// The streamed request body. `tool_choice` and `parallel_tool_calls` stay
/// unset: their defaults are auto and parallel, and some servers reject them.
pub fn chat_body(model: &str, instructions: &str, input: &[InputItem], tools: &[Tool]) -> Value {
    let mut body = json!({
        "model": model,
        "messages": chat_messages(instructions, input),
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    if !tools.is_empty() {
        body["tools"] = tools.iter().map(chat_tool).collect();
    }
    body
}

fn chat_tool(t: &Tool) -> Value {
    let mut f = json!({"name": t.name, "parameters": t.parameters});
    if !t.description.is_empty() {
        f["description"] = json!(t.description);
    }
    json!({"type": "function", "function": f})
}

fn is_tool_item(it: &InputItem) -> bool {
    matches!(it.r#type.as_str(), "function_call" | "function_call_output")
}

/// The system prompt, then the input as `user` / `assistant` / `tool`
/// messages. Each run of function items becomes one assistant message with
/// every call (merged into the assistant text right before it), then one
/// `tool` message per call: outputs without their call are dropped and calls
/// without an output get an empty one, since servers reject either.
pub fn chat_messages(instructions: &str, input: &[InputItem]) -> Vec<Value> {
    let mut out = Vec::new();
    if !instructions.is_empty() {
        out.push(json!({"role": "system", "content": instructions}));
    }
    let mut i = 0;
    while i < input.len() {
        if is_tool_item(&input[i]) {
            let start = i;
            while i < input.len() && is_tool_item(&input[i]) {
                i += 1;
            }
            push_tool_run(&mut out, &input[start..i]);
            continue;
        }
        out.push(chat_message(&input[i]));
        i += 1;
    }
    out
}

fn chat_message(it: &InputItem) -> Value {
    let role = if it.role.is_empty() { "user" } else { &it.role };
    if it.content.iter().all(|c| c.image_url.is_empty()) {
        let text: Vec<&str> = it.content.iter().map(|c| c.text.as_str()).collect();
        return json!({"role": role, "content": text.join("\n")});
    }
    let parts: Vec<Value> = it
        .content
        .iter()
        .map(|c| {
            if c.image_url.is_empty() {
                json!({"type": "text", "text": c.text})
            } else {
                json!({"type": "image_url", "image_url": {"url": c.image_url}})
            }
        })
        .collect();
    json!({"role": role, "content": parts})
}

fn push_tool_run(out: &mut Vec<Value>, run: &[InputItem]) {
    let calls: Vec<&InputItem> = run.iter().filter(|c| c.r#type == "function_call").collect();
    if calls.is_empty() {
        return;
    }
    let tool_calls: Vec<Value> = calls
        .iter()
        .map(|c| {
            let args = if c.arguments.trim().is_empty() {
                "{}"
            } else {
                &c.arguments
            };
            json!({"id": c.call_id, "type": "function",
                "function": {"name": c.name, "arguments": args}})
        })
        .collect();
    match out.last_mut() {
        Some(m) if m["role"] == "assistant" && m.get("tool_calls").is_none() => {
            m["tool_calls"] = tool_calls.into();
        }
        _ => out.push(json!({"role": "assistant", "tool_calls": tool_calls})),
    }
    let mut answered = HashSet::new();
    for o in run.iter().filter(|o| o.r#type == "function_call_output") {
        if calls.iter().any(|c| c.call_id == o.call_id) && answered.insert(o.call_id.as_str()) {
            out.push(json!({"role": "tool", "tool_call_id": o.call_id,
                "content": o.output.as_deref().unwrap_or_default()}));
        }
    }
    for c in calls
        .iter()
        .filter(|c| !answered.contains(c.call_id.as_str()))
    {
        out.push(json!({"role": "tool", "tool_call_id": c.call_id, "content": ""}));
    }
}

/// One tool call being assembled from deltas.
#[derive(Debug, Default)]
struct PartialCall {
    index: Option<u64>,
    id: String,
    name: String,
    arguments: String,
}

/// Turns chat chunks into [`Event`]s: text and reasoning deltas as they
/// arrive, then at [`ChatStream::finish`] the assembled tool calls and a
/// terminal event carrying the usage. Without a `finish_reason` no terminal
/// event is emitted, so the harness rejects a truncated stream.
#[derive(Debug, Default)]
pub struct ChatStream {
    id: String,
    calls: Vec<PartialCall>,
    finish_reason: Option<String>,
    usage: Option<Usage>,
}

impl ChatStream {
    /// One SSE data payload. Undecodable payloads are skipped.
    pub fn push(&mut self, payload: &str, emit: &mut dyn FnMut(Event)) {
        let Ok(Value::Object(chunk)) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        if let Some(msg) = error_message(&chunk) {
            emit(error_event(msg));
            return;
        }
        if let Some(id) = chunk.get("id").and_then(Value::as_str) {
            self.id = id.to_owned();
        }
        if let Some(u) = chunk.get("usage").and_then(parse_chat_usage) {
            self.usage = Some(u);
        }
        let Some(choice) = first_choice(&chunk) else {
            return;
        };
        if let Some(delta) = choice.get("delta").and_then(Value::as_object) {
            self.on_message(delta, false, emit);
        }
        if let Some(r) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(r.to_owned());
        }
    }

    /// The body ended: the assembled calls, then the terminal event.
    pub fn finish(&mut self, emit: &mut dyn FnMut(Event)) {
        for c in std::mem::take(&mut self.calls) {
            if c.name.is_empty() {
                continue;
            }
            emit(Event {
                r#type: "response.output_item.done".into(),
                response_id: self.id.clone(),
                call: Some(FunctionCall {
                    call_id: c.id,
                    name: c.name,
                    arguments: c.arguments,
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        let Some(reason) = self.finish_reason.take() else {
            return;
        };
        let (r#type, status, why) = match reason.as_str() {
            "length" => ("response.incomplete", "incomplete", "max_output_tokens"),
            "content_filter" => {
                emit(error_event(
                    "the reply was blocked by the content filter".into(),
                ));
                return;
            }
            _ => ("response.completed", "completed", ""),
        };
        emit(Event {
            r#type: r#type.into(),
            response_id: self.id.clone(),
            status: status.into(),
            incomplete_reason: why.into(),
            usage: self.usage.take(),
            ..Default::default()
        });
    }

    /// A streamed `delta` or a final `message`. A final message's calls
    /// carry no `index`, so their position stands in.
    fn on_message(&mut self, m: &Map<String, Value>, whole: bool, emit: &mut dyn FnMut(Event)) {
        let reasoning = ["reasoning_content", "reasoning"]
            .iter()
            .find_map(|k| m.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()));
        if let Some(t) = reasoning {
            emit(Event {
                r#type: "response.reasoning_text.delta".into(),
                delta: t.to_owned(),
                ..Default::default()
            });
        }
        let text = content_text(m.get("content"));
        if !text.is_empty() {
            emit(Event {
                r#type: "response.output_text.delta".into(),
                delta: text,
                ..Default::default()
            });
        }
        let calls = m.get("tool_calls").and_then(Value::as_array);
        for (pos, tc) in calls.into_iter().flatten().enumerate() {
            let fallback = whole.then_some(pos as u64);
            self.on_tool_call(tc, fallback);
        }
    }

    /// Appends one tool-call delta to the call at its `index`. A new id on a
    /// call that already has one starts another call: some servers send each
    /// call whole under the same (or no) index.
    fn on_tool_call(&mut self, tc: &Value, fallback_index: Option<u64>) {
        let index = tc.get("index").and_then(Value::as_u64).or(fallback_index);
        let id = tc.get("id").and_then(Value::as_str).unwrap_or_default();
        let pos = match index {
            Some(i) => self.calls.iter().rposition(|c| c.index == Some(i)),
            None => self.calls.len().checked_sub(1),
        };
        let pos = match pos {
            Some(p) if id.is_empty() || self.calls[p].id.is_empty() || self.calls[p].id == id => p,
            _ => {
                self.calls.push(PartialCall {
                    index,
                    ..Default::default()
                });
                self.calls.len() - 1
            }
        };
        let call = &mut self.calls[pos];
        if call.id.is_empty() {
            call.id = id.to_owned();
        }
        let f = tc.get("function");
        if let Some(name) = f.and_then(|f| f.get("name")).and_then(Value::as_str) {
            call.name.push_str(name);
        }
        match f.and_then(|f| f.get("arguments")) {
            Some(Value::String(s)) => call.arguments.push_str(s),
            None | Some(Value::Null) => {}
            Some(other) => call.arguments.push_str(&other.to_string()),
        }
    }
}

fn first_choice(obj: &Map<String, Value>) -> Option<&Map<String, Value>> {
    obj.get("choices")?.as_array()?.first()?.as_object()
}

/// `content` as a string, or the text parts of a content array.
fn content_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect(),
        _ => String::new(),
    }
}

/// `{"error": {"message": …}}` or `{"error": "…"}`.
fn error_message(obj: &Map<String, Value>) -> Option<String> {
    match obj.get("error")? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        e => Some(
            e.get("message")
                .and_then(Value::as_str)
                .map_or_else(|| e.to_string(), str::to_owned),
        ),
    }
}

fn error_event(msg: String) -> Event {
    Event {
        r#type: "error".into(),
        error_message: msg,
        ..Default::default()
    }
}

/// Chat usage; cached prompt tokens from `prompt_tokens_details`, else
/// DeepSeek's `prompt_cache_hit_tokens`. `None` when all zero.
pub fn parse_chat_usage(v: &Value) -> Option<Usage> {
    let n = |v: Option<&Value>| v.and_then(Value::as_i64).unwrap_or(0);
    let input = n(v.get("prompt_tokens"));
    let output = n(v.get("completion_tokens"));
    let mut cached = n(v.pointer("/prompt_tokens_details/cached_tokens"));
    if cached == 0 {
        cached = n(v.get("prompt_cache_hit_tokens"));
    }
    if input == 0 && output == 0 && cached == 0 {
        return None;
    }
    Some(Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cached,
        total_tokens: n(v.get("total_tokens")),
    })
}

/// A non-stream `chat.completion` body as the events its stream would have
/// produced. A missing `finish_reason` counts as `stop`.
pub fn decode_chat_completion(body: &[u8]) -> Result<Vec<Event>, String> {
    let not_chat = || "not a Chat Completions object".to_owned();
    let v: Value = serde_json::from_slice(body).map_err(|_| not_chat())?;
    let obj = v.as_object().ok_or_else(not_chat)?;
    if let Some(msg) = error_message(obj) {
        return Ok(vec![error_event(msg)]);
    }
    if !obj.get("choices").is_some_and(Value::is_array) {
        return Err(not_chat());
    }
    let mut out = Vec::new();
    let mut emit = |e| out.push(e);
    let mut st = ChatStream {
        id: obj
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        usage: obj.get("usage").and_then(parse_chat_usage),
        ..Default::default()
    };
    let choice = first_choice(obj);
    if let Some(m) = choice
        .and_then(|c| c.get("message"))
        .and_then(Value::as_object)
    {
        st.on_message(m, true, &mut emit);
    }
    st.finish_reason = Some(
        choice
            .and_then(|c| c.get("finish_reason"))
            .and_then(Value::as_str)
            .unwrap_or("stop")
            .to_owned(),
    );
    st.finish(&mut emit);
    Ok(out)
}
