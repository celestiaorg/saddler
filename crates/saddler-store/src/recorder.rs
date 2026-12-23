//! Writes a turn's [`AgentEvent`]s through a [`SessionStore`].
//!
//! Message boundaries follow Anthropic's conversation shape: assistant
//! thinking, text and tool_use blocks accrue into an assistant message;
//! tool_result blocks accrue into a following user message. A tool result
//! closes the current step and the next assistant block opens a new message.
//!
//! A turn's `structured_output` is stored as a plain `text` block holding the
//! JSON unless the last text already is that JSON (Codex, Cursor), so the
//! answer survives in the transcript (Claude delivers it through a tool call)
//! and every [`HistorySource`] consumer replays it as ordinary assistant text.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use saddler_core::attach::user_content_blocks;
use saddler_core::event::COMPACT_DONE;
use saddler_core::message::{BLOCK_TOOL_RESULT, ToolResultPayload, blank_input};
use saddler_core::{
    AgentEvent, ContentBlock, EventSink, HistorySource, Message, MessageId, Role, SessionId,
    StreamStatus,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::{Completion, NewMessage, Result, SessionStatus, SessionStore, StoreError};

enum Op {
    Open(NewMessage),
    Block(MessageId, ContentBlock),
    Update(MessageId, ContentBlock),
    Complete(MessageId, Completion),
    Ref(String),
    Status(SessionStatus),
    /// Drop these messages (provider fallback retraction).
    Retract(Vec<MessageId>),
    Flush(oneshot::Sender<()>),
}

/// An [`EventSink`] that records one turn into a session.
///
/// `emit` decides message boundaries synchronously and queues the writes; one
/// task applies them in order. After the turn, call [`Recorder::finish`]
/// (`run_turn` returned `Ok`) or [`Recorder::finish_failed`] (`Err`) to close
/// the open message, return the session to idle and wait for every write.
/// Must be created inside a Tokio runtime. Create one per turn.
///
/// What is stored: complete text, thinking, tool_use and tool_result
/// blocks (a call's arguments are updated in place when they arrive late),
/// finished compactions, delivered steers and model fallbacks, the
/// provider's resume handle (as `provider_ref`), and the turn's usage on the
/// message that ends it. `Usage`, `Notice` and `PlanProposal` are live
/// only. A complete `Text` replaces the parent-turn `TextDelta`s before it,
/// and a message boundary or tool call drops them; when the turn stops first,
/// `finish` / `finish_failed` store the streamed text as a `text` block on
/// the last assistant message. A cancelled or failed turn therefore keeps
/// every completed block plus that partial text. `ThinkingDelta`s and
/// nested (`parent`) deltas are live only.
pub struct Recorder {
    state: Mutex<State>,
    worker: Mutex<Option<JoinHandle<Result<()>>>>,
}

#[derive(Default)]
struct State {
    tx: Option<UnboundedSender<Op>>,
    model: String,
    provider: String,
    provider_ref: String,
    streaming: bool,
    cur_msg: MessageId,
    cur_role: Option<Role>,
    /// Provider tool-use id → the internal id minted for it.
    tool_ids: HashMap<String, String>,
    /// The latest tool_use with a blank provider id, answered by the next
    /// blank-id result.
    blank_tool: String,
    /// Provider tool-use id → the running call's message and block, for
    /// arguments that arrive late.
    open_tools: HashMap<String, (MessageId, ContentBlock)>,
    /// Stamped on messages and blocks; 0 = the write time.
    created_at: i64,
    /// The running redacted-thinking estimate per parent ("" = parent turn).
    think_tokens: HashMap<String, i64>,
    /// The provider frame that last raised the parent-turn estimate.
    think_token_uuid: String,
    last_fallback_to: String,
    /// The last fallback block while it lacks the declining model.
    unnamed_fallback: Option<(MessageId, ContentBlock)>,
    /// Provider frame uuid → messages written under it.
    uuid_msgs: HashMap<String, Vec<MessageId>>,
    /// The latest top-level assistant text.
    last_text: String,
    /// Parent-turn text deltas not yet covered by a complete `Text`.
    pending_text: String,
}

impl Recorder {
    /// Records into `session`, stamping assistant messages with `model` (empty:
    /// the model the harness reports in [`AgentEvent::Init`]) and
    /// every message with `provider`.
    pub fn new(
        store: Arc<dyn SessionStore>,
        session: &SessionId,
        provider: &str,
        model: &str,
    ) -> Self {
        let (tx, rx) = unbounded_channel();
        let worker = tokio::spawn(drain(store, session.clone(), rx));
        Self {
            state: Mutex::new(State {
                tx: Some(tx),
                model: model.to_owned(),
                provider: provider.to_owned(),
                ..Default::default()
            }),
            worker: Mutex::new(Some(worker)),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until every event emitted so far is written, so the transcript
    /// can be read mid-turn. Streamed text without its complete `Text` is not
    /// written yet, and a failed write surfaces from [`Recorder::finish`].
    /// Returns at once after `finish`.
    pub async fn flush(&self) {
        let (done, wait) = oneshot::channel();
        self.state().send(Op::Flush(done));
        let _ = wait.await;
    }

    /// Stamps messages and blocks recorded from now on with `unix_ms`
    /// instead of the time they are written, for importing an old
    /// conversation event by event. 0 goes back to the write time.
    pub fn set_created_at(&self, unix_ms: i64) {
        self.state().created_at = unix_ms;
    }

    /// Completes the open message, sets the session idle and waits for every
    /// queued write. Later events are ignored.
    ///
    /// # Errors
    ///
    /// The first write that failed during the turn.
    pub async fn finish(&self) -> Result<()> {
        self.close_all(StreamStatus::Complete).await
    }

    /// [`Recorder::finish`] after `run_turn` returned `Err`: a failed turn
    /// emits no `TurnEnd`, so the open message is closed as
    /// [`StreamStatus::Error`] instead of complete.
    ///
    /// # Errors
    ///
    /// The first write that failed during the turn.
    pub async fn finish_failed(&self) -> Result<()> {
        self.close_all(StreamStatus::Error).await
    }

    async fn close_all(&self, status: StreamStatus) -> Result<()> {
        {
            let mut s = self.state();
            if s.tx.is_none() {
                return Ok(());
            }
            if !s.pending_text.is_empty() {
                s.ensure(Role::Assistant);
                let text = std::mem::take(&mut s.pending_text);
                s.append(ContentBlock::text(&text));
            }
            s.close(Completion {
                status,
                ..Default::default()
            });
            s.send(Op::Status(SessionStatus::Idle));
            s.tx = None;
        }
        let worker = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match worker {
            Some(w) => w.await.map_err(StoreError::backend)?,
            None => Ok(()),
        }
    }
}

async fn drain(
    store: Arc<dyn SessionStore>,
    session: SessionId,
    mut rx: UnboundedReceiver<Op>,
) -> Result<()> {
    let mut first = Ok(());
    while let Some(op) = rx.recv().await {
        let r = apply(&*store, &session, op).await;
        if first.is_ok() {
            first = r;
        }
    }
    first
}

async fn apply(store: &dyn SessionStore, session: &SessionId, op: Op) -> Result<()> {
    match op {
        Op::Open(m) => store.append_message(session, m).await.map(drop),
        Op::Block(m, b) => store.append_block(&m, b).await,
        Op::Update(m, b) => store.update_block(&m, b).await,
        Op::Complete(m, c) => store.complete_message(&m, c).await,
        Op::Ref(r) => store.set_provider_ref(session, Some(&r)).await,
        Op::Status(s) => store.set_status(session, s).await,
        Op::Retract(ids) => {
            let t = store.transcript(session).await?;
            store
                .remove_messages(session, &with_their_results(&t, ids))
                .await
        }
        Op::Flush(done) => {
            let _ = done.send(());
            Ok(())
        }
    }
}

/// `ids` plus the messages holding nothing but results of their tool calls,
/// which would answer nothing.
fn with_their_results(t: &[Message], mut ids: Vec<MessageId>) -> Vec<MessageId> {
    let calls: HashSet<String> = t
        .iter()
        .filter(|m| ids.contains(&m.id))
        .flat_map(|m| &m.content)
        .filter_map(|b| b.as_tool_use().map(|u| u.id))
        .collect();
    let orphaned = |m: &&Message| {
        !m.content.is_empty()
            && m.content.iter().all(|b| {
                b.as_tool_result()
                    .is_some_and(|r| calls.contains(&r.tool_use_id))
            })
    };
    ids.extend(t.iter().filter(orphaned).map(|m| m.id.clone()));
    ids
}

impl EventSink for Recorder {
    fn emit(&self, ev: AgentEvent) {
        let mut s = self.state();
        if s.tx.is_some() {
            s.event(ev);
        }
    }
}

impl State {
    fn send(&self, op: Op) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(op);
        }
    }

    fn event(&mut self, ev: AgentEvent) {
        match ev {
            AgentEvent::Init {
                session_id, model, ..
            } => {
                if self.model.is_empty() {
                    self.model = model;
                }
                self.set_ref(session_id);
            }
            AgentEvent::Text { text, uuid, parent } => {
                self.ensure(Role::Assistant);
                self.note_uuid(&uuid);
                self.append(ContentBlock::text(&text).with_parent(&parent));
                if parent.is_empty() {
                    self.pending_text.clear();
                    self.last_text = text;
                }
            }
            AgentEvent::ThinkingTokens {
                tokens,
                uuid,
                parent,
            } => {
                let id = uuid.trim();
                if !id.is_empty() && parent.is_empty() && id != self.think_token_uuid {
                    self.think_tokens.insert(String::new(), 0);
                    self.think_token_uuid = id.to_owned();
                }
                let cur = self.think_tokens.entry(parent).or_insert(0);
                *cur = (*cur).max(tokens);
            }
            AgentEvent::Thinking {
                text,
                signature,
                uuid,
                parent,
            } => {
                let tok = self.think_tokens.remove(&parent).unwrap_or(0);
                self.ensure(Role::Assistant);
                self.note_uuid(&uuid);
                self.append(ContentBlock::thinking(&text, &signature, tok).with_parent(&parent));
                if parent.is_empty() {
                    self.think_token_uuid.clear();
                }
            }
            AgentEvent::Step(st) => {
                // A re-emitted tool_use with a known id would mint an orphan
                // block; blank ids cannot be correlated and are never deduped.
                if !st.id.is_empty() && self.tool_ids.contains_key(&st.id) {
                    return;
                }
                // Text streamed before a tool call is final by now; a provider
                // that sent no `Text` for it does not record it.
                self.pending_text.clear();
                self.ensure(Role::Assistant);
                self.note_uuid(&st.uuid);
                let internal = uuid::Uuid::now_v7().to_string();
                if st.id.is_empty() {
                    self.blank_tool.clone_from(&internal);
                } else {
                    self.tool_ids.insert(st.id.clone(), internal.clone());
                }
                let block = self.append(ContentBlock::tool_use_nested(
                    &internal, &st.id, &st.parent, &st.name, &st.input,
                ));
                if !st.id.is_empty() {
                    self.open_tools.insert(st.id, (self.cur_msg.clone(), block));
                }
            }
            AgentEvent::ToolInput { id, input } => self.tool_input(&id, &input),
            AgentEvent::ToolResult(r) => {
                let argless = self
                    .open_tools
                    .get(&r.id)
                    .is_some_and(|(_, b)| b.as_tool_use().is_none_or(|u| blank_input(&u.input)));
                if argless {
                    self.tool_input(&r.id, &r.input);
                }
                self.open_tools.remove(&r.id);
                self.ensure(Role::User);
                self.note_uuid(&r.uuid);
                let internal = if r.id.is_empty() {
                    std::mem::take(&mut self.blank_tool)
                } else {
                    self.tool_ids
                        .get(&r.id)
                        .filter(|s| !s.is_empty())
                        .cloned()
                        .unwrap_or_else(|| r.id.clone())
                };
                self.append(
                    ContentBlock::from_payload(
                        BLOCK_TOOL_RESULT,
                        &ToolResultPayload {
                            tool_use_id: internal,
                            result: r.text,
                            is_error: r.is_error,
                            truncated: r.truncated,
                            images: r.images,
                            ..Default::default()
                        },
                    )
                    .with_parent(&r.parent),
                );
            }
            AgentEvent::Compact {
                status,
                trigger,
                summary,
                pre_tokens,
                uuid,
                parent,
            } => {
                // started is live-only; the done marker persists.
                if status != COMPACT_DONE {
                    return;
                }
                self.ensure(Role::Assistant);
                self.note_uuid(&uuid);
                self.append(
                    ContentBlock::compact(&status, &trigger, &summary, pre_tokens)
                        .with_parent(&parent),
                );
            }
            AgentEvent::User {
                text,
                display,
                live_steer,
                images,
            } => {
                if text.trim().is_empty() {
                    return;
                }
                self.close(Completion::complete());
                // A follow-up that started a new provider run may reuse call
                // ids; a live delivered steer keeps outstanding tools running.
                if !live_steer {
                    self.tool_ids.clear();
                    self.open_tools.clear();
                    self.blank_tool.clear();
                }
                self.ensure(Role::User);
                for b in user_content_blocks(&text, &display, &images) {
                    self.append(b);
                }
            }
            AgentEvent::Fallback {
                from_model,
                to_model,
                retracted_uuids,
                uuid,
            } => {
                self.pending_text.clear();
                self.retract(&retracted_uuids);
                let (from, to) = (from_model.trim(), to_model.trim());
                if to.is_empty() {
                    return;
                }
                if to == self.last_fallback_to {
                    if !from.is_empty()
                        && let Some((m, b)) = self.unnamed_fallback.take()
                    {
                        let b = ContentBlock {
                            id: b.id,
                            ..ContentBlock::fallback(from, to)
                        };
                        self.send(Op::Update(m, b));
                    }
                    return;
                }
                self.last_fallback_to = to.to_owned();
                self.model = to.to_owned();
                if self.cur_role == Some(Role::Assistant) {
                    self.close(Completion::complete());
                }
                self.ensure(Role::Assistant);
                self.note_uuid(&uuid);
                let block = self.append(ContentBlock::fallback(from, to));
                self.unnamed_fallback = from.is_empty().then(|| (self.cur_msg.clone(), block));
            }
            AgentEvent::TurnEnd(r) => {
                self.set_ref(r.session_id);
                let last = std::mem::take(&mut self.last_text);
                if let Some(v) = r.structured_output.filter(|v| {
                    serde_json::from_str::<serde_json::Value>(&last)
                        .ok()
                        .as_ref()
                        != Some(v)
                }) {
                    self.ensure(Role::Assistant);
                    self.append(ContentBlock::text(&v.to_string()));
                }
                let status = if r.is_error {
                    StreamStatus::Error
                } else {
                    StreamStatus::Complete
                };
                self.close(Completion {
                    status,
                    usage: r.usage,
                    total: r.total,
                    duration_ms: r.duration_ms,
                });
            }
            AgentEvent::TextDelta { text, parent } => {
                if parent.is_empty() {
                    self.pending_text.push_str(&text);
                }
            }
            AgentEvent::ThinkingDelta { .. }
            | AgentEvent::Usage(_)
            | AgentEvent::Notice { .. }
            | AgentEvent::PlanProposal { .. }
            | _ => {}
        }
    }

    fn set_ref(&mut self, r: String) {
        if !r.is_empty() && r != self.provider_ref {
            self.provider_ref = r.clone();
            self.send(Op::Ref(r));
        }
    }

    /// Queues `b` for the open message; returns it with its id.
    fn append(&self, mut b: ContentBlock) -> ContentBlock {
        b.id = uuid::Uuid::now_v7().to_string();
        b.created_at = self.created_at;
        self.send(Op::Block(self.cur_msg.clone(), b.clone()));
        b
    }

    /// Replaces the arguments of the running call `id`.
    fn tool_input(&mut self, id: &str, input: &str) {
        if blank_input(input) {
            return;
        }
        if let Some((m, b)) = self.open_tools.get_mut(id) {
            *b = b.clone().with_tool_input(input);
            let op = Op::Update(m.clone(), b.clone());
            self.send(op);
        }
    }

    fn ensure(&mut self, role: Role) {
        if self.cur_role == Some(role) {
            return;
        }
        // Deltas streamed after a tool result belong to the assistant
        // message about to open.
        let pending = if role == Role::Assistant {
            std::mem::take(&mut self.pending_text)
        } else {
            String::new()
        };
        self.close(Completion::complete());
        self.pending_text = pending;
        let id = MessageId::from(uuid::Uuid::now_v7().to_string());
        self.send(Op::Open(NewMessage {
            id: id.clone(),
            role,
            model: if role == Role::Assistant {
                self.model.clone()
            } else {
                String::new()
            },
            provider: self.provider.clone(),
            stream_status: StreamStatus::Streaming,
            created_at: self.created_at,
            ..Default::default()
        }));
        if !self.streaming {
            self.streaming = true;
            self.send(Op::Status(SessionStatus::Streaming));
        }
        self.cur_msg = id;
        self.cur_role = Some(role);
    }

    fn close(&mut self, c: Completion) {
        self.pending_text.clear();
        if self.cur_role.take().is_some() {
            let id = std::mem::take(&mut self.cur_msg);
            self.send(Op::Complete(id, c));
        }
    }

    fn note_uuid(&mut self, id: &str) {
        let id = id.trim();
        if id.is_empty() || self.cur_role.is_none() {
            return;
        }
        let ids = self.uuid_msgs.entry(id.to_owned()).or_default();
        if !ids.contains(&self.cur_msg) {
            ids.push(self.cur_msg.clone());
        }
    }

    fn retract(&mut self, uuids: &[String]) {
        if uuids.iter().any(|u| u.trim() == self.think_token_uuid) {
            self.think_tokens.remove("");
            self.think_token_uuid.clear();
        }
        let mut seen = HashSet::new();
        let ids: Vec<MessageId> = uuids
            .iter()
            .filter_map(|u| self.uuid_msgs.get(u.trim()))
            .flatten()
            .filter(|m| seen.insert((*m).clone()))
            .cloned()
            .collect();
        if ids.is_empty() {
            return;
        }
        if seen.contains(&self.cur_msg) {
            self.cur_msg = MessageId::default();
            self.cur_role = None;
        } else if self.cur_role == Some(Role::User) {
            // It may hold only results of retracted calls and go with them.
            self.close(Completion::complete());
        }
        self.open_tools.retain(|_, (m, _)| !seen.contains(m));
        self.unnamed_fallback = self
            .unnamed_fallback
            .take()
            .filter(|(m, _)| !seen.contains(m));
        self.send(Op::Retract(ids));
        self.uuid_msgs.retain(|_, mids| {
            mids.retain(|m| !seen.contains(m));
            !mids.is_empty()
        });
    }
}

/// A [`HistorySource`] over a [`SessionStore`]. History is rebuilt after the
/// last message holding a finished compaction with a summary.
pub struct StoreHistory {
    store: Arc<dyn SessionStore>,
    image_root: Option<std::path::PathBuf>,
}

impl StoreHistory {
    /// History read from `store`.
    pub fn new(store: Arc<dyn SessionStore>) -> Self {
        Self {
            store,
            image_root: None,
        }
    }

    /// The directory relative image paths in the transcript resolve under
    /// ([`HistorySource::image_root`]).
    #[must_use]
    pub fn with_image_root(mut self, root: impl Into<std::path::PathBuf>) -> Self {
        self.image_root = Some(root.into());
        self
    }
}

#[async_trait]
impl HistorySource for StoreHistory {
    async fn transcript(&self, session_id: &SessionId) -> Vec<Message> {
        self.store.transcript(session_id).await.unwrap_or_default()
    }

    fn image_root(&self) -> Option<std::path::PathBuf> {
        self.image_root.clone()
    }

    async fn history_after(&self, session_id: &SessionId) -> MessageId {
        let t = self.transcript(session_id).await;
        t.iter()
            .rev()
            .find(|m| {
                m.content.iter().any(|b| {
                    b.as_compact()
                        .is_some_and(|c| c.status == COMPACT_DONE && !c.summary.trim().is_empty())
                })
            })
            .map(|m| m.id.clone())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryStore;
    use crate::{NewSession, Session};
    use saddler_core::TokenUsage;
    use saddler_core::testing::ScriptedProvider;
    use saddler_core::{Provider, ToolResultEvent, ToolStep, TurnContext, TurnRequest, TurnResult};
    use tokio_util::sync::CancellationToken;

    async fn setup() -> (Arc<MemoryStore>, Session) {
        let store = Arc::new(MemoryStore::new());
        let s = store
            .create_session(NewSession {
                scope: "t".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .append_message(
                &s.id,
                NewMessage {
                    role: Role::User,
                    stream_status: StreamStatus::Complete,
                    content: vec![ContentBlock::text("go")],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        (store, s)
    }

    /// Runs `events` through a scripted provider into a recorder.
    async fn record(
        store: &Arc<MemoryStore>,
        session: &str,
        events: Vec<AgentEvent>,
    ) -> Result<()> {
        record_as(store, session, "m1", events).await
    }

    async fn record_as(
        store: &Arc<MemoryStore>,
        session: &str,
        model: &str,
        events: Vec<AgentEvent>,
    ) -> Result<()> {
        let rec = Arc::new(Recorder::new(
            store.clone(),
            &session.into(),
            "scripted",
            model,
        ));
        let cx = TurnContext::new(CancellationToken::new(), rec.clone());
        ScriptedProvider::from_events(events)
            .run_turn(TurnRequest::default(), cx)
            .await
            .unwrap();
        rec.finish().await
    }

    fn text(t: &str, uuid: &str) -> AgentEvent {
        AgentEvent::Text {
            text: t.into(),
            uuid: uuid.into(),
            parent: String::new(),
        }
    }

    fn step(id: &str) -> AgentEvent {
        AgentEvent::Step(ToolStep {
            id: id.into(),
            name: "Bash".into(),
            input: r#"{"command":"ls"}"#.into(),
            ..Default::default()
        })
    }

    fn result(id: &str) -> AgentEvent {
        AgentEvent::ToolResult(ToolResultEvent {
            id: id.into(),
            text: format!("out {id}"),
            ..Default::default()
        })
    }

    fn shape(t: &[Message]) -> Vec<(Role, Vec<&str>)> {
        t.iter()
            .map(|m| {
                (
                    m.role,
                    m.content.iter().map(|b| b.r#type.as_str()).collect(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn failed_turn_closes_the_open_message_as_error() {
        let (store, s) = setup().await;
        let rec = Recorder::new(store.clone(), &s.id, "scripted", "m1");
        rec.emit(text("partial", ""));
        rec.finish_failed().await.unwrap();
        let t = store.transcript(&s.id).await.unwrap();
        assert_eq!(t.last().unwrap().stream_status, StreamStatus::Error);
        let sess = store.get_session(&s.id).await.unwrap().unwrap();
        assert_eq!(sess.status, SessionStatus::Idle);
    }

    fn delta(t: &str, parent: &str) -> AgentEvent {
        AgentEvent::TextDelta {
            text: t.into(),
            parent: parent.into(),
        }
    }

    fn texts(t: &[Message]) -> Vec<String> {
        t.iter()
            .flat_map(|m| &m.content)
            .filter_map(|b| b.as_text())
            .map(|p| p.text)
            .collect()
    }

    async fn emit_then(
        events: Vec<AgentEvent>,
        failed: bool,
    ) -> (Arc<MemoryStore>, SessionId, Vec<Message>) {
        let (store, s) = setup().await;
        let rec = Recorder::new(store.clone(), &s.id, "scripted", "m1");
        for ev in events {
            rec.emit(ev);
        }
        if failed {
            rec.finish_failed().await.unwrap();
        } else {
            rec.finish().await.unwrap();
        }
        let t = store.transcript(&s.id).await.unwrap();
        (store, s.id, t)
    }

    #[tokio::test]
    async fn cancel_mid_stream_keeps_partial_text() {
        let (_, _, t) = emit_then(vec![delta("Hel", ""), delta("lo", "")], false).await;
        assert_eq!(
            shape(&t),
            [(Role::User, vec!["text"]), (Role::Assistant, vec!["text"])]
        );
        assert_eq!(texts(&t), ["go", "Hello"]);
        assert_eq!(t[1].stream_status, StreamStatus::Complete);
    }

    #[tokio::test]
    async fn failed_turn_keeps_partial_text_as_error() {
        let (store, id, t) = emit_then(vec![text("Done.", "u1"), delta("More", "")], true).await;
        assert_eq!(
            shape(&t),
            [
                (Role::User, vec!["text"]),
                (Role::Assistant, vec!["text", "text"])
            ]
        );
        assert_eq!(texts(&t), ["go", "Done.", "More"]);
        assert_eq!(t[1].stream_status, StreamStatus::Error);
        let sess = store.get_session(&id).await.unwrap().unwrap();
        assert_eq!(sess.status, SessionStatus::Idle);
    }

    #[tokio::test]
    async fn complete_text_replaces_its_deltas() {
        for end in [true, false] {
            let mut evs = vec![delta("Hi", ""), delta(" there", ""), text("Hi there", "u1")];
            if end {
                evs.push(AgentEvent::TurnEnd(TurnResult::default()));
            }
            let (_, _, t) = emit_then(evs, false).await;
            assert_eq!(texts(&t), ["go", "Hi there"]);
        }
        let (_, _, t) = emit_then(
            vec![
                delta("unsent", ""),
                AgentEvent::TurnEnd(TurnResult::default()),
            ],
            false,
        )
        .await;
        assert_eq!(
            texts(&t),
            ["go"],
            "a finished turn stores only complete text"
        );
    }

    #[tokio::test]
    async fn deltas_across_a_tool_step() {
        let (_, _, t) = emit_then(
            vec![
                delta("Look", ""),
                text("Looking", "u1"),
                delta("no final text", ""),
                step("t1"),
                result("t1"),
                delta("Fou", ""),
                delta("nd", ""),
            ],
            false,
        )
        .await;
        assert_eq!(
            shape(&t),
            [
                (Role::User, vec!["text"]),
                (Role::Assistant, vec!["text", "tool_use"]),
                (Role::User, vec!["tool_result"]),
                (Role::Assistant, vec!["text"]),
            ]
        );
        assert_eq!(texts(&t), ["go", "Looking", "Found"]);
    }

    #[tokio::test]
    async fn nested_deltas_are_not_stored() {
        let (_, _, t) = emit_then(
            vec![
                step("task"),
                delta("sub", "task"),
                delta("Wait", ""),
                delta("ing", ""),
            ],
            true,
        )
        .await;
        assert_eq!(
            shape(&t),
            [
                (Role::User, vec!["text"]),
                (Role::Assistant, vec!["tool_use", "text"])
            ]
        );
        assert_eq!(texts(&t), ["go", "Waiting"]);
        assert!(t[1].content[1].parent_tool_use_id().is_empty());
    }

    #[tokio::test]
    async fn late_tool_args_land_on_the_call() {
        let (store, s) = setup().await;
        let step = |id: &str, input: &str| {
            AgentEvent::Step(ToolStep {
                id: id.into(),
                name: "mcp__app__q".into(),
                input: input.into(),
                ..Default::default()
            })
        };
        let done = |id: &str| {
            AgentEvent::ToolResult(ToolResultEvent {
                id: id.into(),
                input: r#"{"q":1}"#.into(),
                text: "ok".into(),
                images: vec![saddler_core::ToolImage::default()],
                ..Default::default()
            })
        };
        record(
            &store,
            &s.id,
            vec![
                step("a", "{}"),
                done("a"),
                step("b", r#"{"q":2}"#),
                done("b"),
                step("c", ""),
                AgentEvent::ToolInput {
                    id: "c".into(),
                    input: r#"{"q":3}"#.into(),
                },
                AgentEvent::ToolInput {
                    id: "unknown".into(),
                    input: r#"{"q":4}"#.into(),
                },
                done("c"),
            ],
        )
        .await
        .unwrap();
        let t = store.transcript(&s.id).await.unwrap();
        let calls = saddler_core::message::tool_calls(&t);
        let inputs: Vec<_> = calls.iter().map(|c| c.call.input.as_str()).collect();
        assert_eq!(inputs, [r#"{"q":1}"#, r#"{"q":2}"#, r#"{"q":3}"#]);
        let results = || calls.iter().map(|c| c.result.as_ref().unwrap());
        assert!(results().all(|r| r.result == "ok" && r.images.len() == 1));
    }

    #[tokio::test]
    async fn flush_shows_the_turn_so_far() {
        let (store, s) = setup().await;
        let rec = Recorder::new(store.clone(), &s.id, "scripted", "m1");
        rec.emit(text("one", ""));
        rec.flush().await;
        let t = store.transcript(&s.id).await.unwrap();
        assert_eq!(texts(&t), ["go", "one"]);
        assert_eq!(t[1].stream_status, StreamStatus::Streaming);
        rec.emit(text("two", ""));
        rec.finish().await.unwrap();
        rec.flush().await;
        let t = store.transcript(&s.id).await.unwrap();
        assert_eq!(texts(&t), ["go", "one", "two"]);
    }

    #[tokio::test]
    async fn imported_events_keep_their_time() {
        let (store, s) = setup().await;
        let rec = Recorder::new(store.clone(), &s.id, "scripted", "m1");
        rec.set_created_at(1000);
        rec.emit(step("t1"));
        rec.set_created_at(2000);
        rec.emit(result("t1"));
        rec.set_created_at(0);
        rec.emit(text("now", ""));
        rec.finish().await.unwrap();
        let t = store.transcript(&s.id).await.unwrap();
        assert_eq!((t[1].created_at, t[1].content[0].created_at), (1000, 1000));
        assert_eq!((t[2].created_at, t[2].content[0].created_at), (2000, 2000));
        assert!(t[3].created_at > 2000);
    }

    #[tokio::test]
    async fn steps_alternate_and_turn_end_completes() {
        let (store, s) = setup().await;
        let usage = TokenUsage {
            input_tokens: 7,
            output_tokens: 3,
            context_window: 1000,
            ..Default::default()
        };
        record(
            &store,
            &s.id,
            vec![
                AgentEvent::Init {
                    session_id: "prov-sess".into(),
                    model: "m1".into(),
                    mcp_servers: vec![],
                },
                AgentEvent::TextDelta {
                    text: "Look".into(),
                    parent: String::new(),
                },
                AgentEvent::ThinkingTokens {
                    tokens: 12,
                    uuid: "u0".into(),
                    parent: String::new(),
                },
                AgentEvent::Thinking {
                    text: String::new(),
                    signature: "sig".into(),
                    uuid: "u0".into(),
                    parent: String::new(),
                },
                text("Looking", "u1"),
                step("t1"),
                step("t2"),
                step("t1"),
                result("t1"),
                result("t2"),
                text("Done.", "u2"),
                AgentEvent::TurnEnd(TurnResult {
                    session_id: "prov-sess".into(),
                    subtype: "success".into(),
                    duration_ms: 5,
                    usage: usage.clone(),
                    ..Default::default()
                }),
            ],
        )
        .await
        .unwrap();

        let t = store.transcript(&s.id).await.unwrap();
        assert_eq!(
            shape(&t),
            [
                (Role::User, vec!["text"]),
                (
                    Role::Assistant,
                    vec!["thinking", "text", "tool_use", "tool_use"]
                ),
                (Role::User, vec!["tool_result", "tool_result"]),
                (Role::Assistant, vec!["text"]),
            ]
        );
        assert_eq!(t[1].content[0].as_thinking().unwrap().estimated_tokens, 12);
        for i in 0..2 {
            let tu = t[1].content[2 + i].as_tool_use().unwrap();
            let tr = t[2].content[i].as_tool_result().unwrap();
            assert_eq!(tu.provider_tool_use_id, format!("t{}", i + 1));
            assert_ne!(tu.id, tu.provider_tool_use_id, "internal id is minted");
            assert_eq!(tr.tool_use_id, tu.id, "result answers the internal id");
        }
        assert_eq!(
            (t[1].model.as_str(), t[1].provider.as_str()),
            ("m1", "scripted")
        );
        assert!(t[2].model.is_empty());
        assert!(
            t[1..]
                .iter()
                .all(|m| m.stream_status == StreamStatus::Complete)
        );
        assert_eq!(t[3].usage, usage);
        assert_eq!(t[3].duration_ms, 5);
        assert_eq!(t[1].usage, TokenUsage::default());

        let sess = store.get_session(&s.id).await.unwrap().unwrap();
        assert_eq!(sess.provider_ref.as_deref(), Some("prov-sess"));
        assert_eq!(sess.status, SessionStatus::Idle);
    }

    #[tokio::test]
    async fn user_rows_error_and_unfinished_turns() {
        let (store, s) = setup().await;
        record(
            &store,
            &s.id,
            vec![
                text("a", ""),
                AgentEvent::User {
                    text: "steer ⟦attachment:i1⟧".into(),
                    display: "Steer".into(),
                    live_steer: true,
                    images: vec![saddler_core::UserImage {
                        id: "i1".into(),
                        path: "w/a.png".into(),
                        ..Default::default()
                    }],
                },
                text("b", ""),
                AgentEvent::TurnEnd(TurnResult {
                    is_error: true,
                    ..Default::default()
                }),
                text("after end", ""),
            ],
        )
        .await
        .unwrap();
        let t = store.transcript(&s.id).await.unwrap();
        assert_eq!(
            t.iter().map(|m| m.role).collect::<Vec<_>>(),
            [
                Role::User,
                Role::Assistant,
                Role::User,
                Role::Assistant,
                Role::Assistant
            ]
        );
        assert_eq!(t[2].content[0].as_text().unwrap().display_text, "Steer");
        assert_eq!(t[2].content[1].as_image().unwrap().path, "w/a.png");
        assert_eq!(t[3].stream_status, StreamStatus::Error);
        assert_eq!(
            t[4].stream_status,
            StreamStatus::Complete,
            "finish closes the open message"
        );
    }

    #[tokio::test]
    async fn fallback_retracts_refused_frames() {
        let (store, s) = setup().await;
        record(
            &store,
            &s.id,
            vec![
                text("refused", "u1"),
                step("t1"),
                result("t1"),
                text("more refused", "u1"),
                AgentEvent::Fallback {
                    from_model: "m1".into(),
                    to_model: "m2".into(),
                    retracted_uuids: vec!["u1".into()],
                    uuid: "u2".into(),
                },
                text("answer", "u2"),
                AgentEvent::TurnEnd(TurnResult::default()),
            ],
        )
        .await
        .unwrap();
        let t = store.transcript(&s.id).await.unwrap();
        assert_eq!(
            shape(&t),
            [
                (Role::User, vec!["text"]),
                (Role::Assistant, vec!["fallback", "text"]),
            ]
        );
        assert_eq!(t[1].model, "m2");
    }

    /// A steer delivered between refused frames survives, and a result
    /// message still open when its call is retracted goes with it.
    #[tokio::test]
    async fn retraction_keeps_unrelated_messages() {
        let retract = |uuids: &[&str]| AgentEvent::Fallback {
            from_model: "m1".into(),
            to_model: "m2".into(),
            retracted_uuids: uuids.iter().map(|u| u.to_string()).collect(),
            uuid: String::new(),
        };
        let nested = |id: &str, uuid: &str| {
            AgentEvent::Step(ToolStep {
                id: id.into(),
                uuid: uuid.into(),
                name: "Bash".into(),
                ..Default::default()
            })
        };
        let (_, _, t) = emit_then(
            vec![
                text("refused", "u1"),
                AgentEvent::User {
                    text: "steer".into(),
                    display: String::new(),
                    live_steer: true,
                    images: Vec::new(),
                },
                text("kept", "u2"),
                nested("t1", "u3"),
                result("t1"),
                nested("t2", "u4"),
                result("t2"),
                retract(&["u1", "u4"]),
                text("answer", "u5"),
            ],
            false,
        )
        .await;
        assert_eq!(texts(&t), ["go", "steer", "kept", "answer"]);
        assert_eq!(
            shape(&t),
            [
                (Role::User, vec!["text"]),
                (Role::User, vec!["text"]),
                (Role::Assistant, vec!["text", "tool_use"]),
                (Role::User, vec!["tool_result"]),
                (Role::Assistant, vec!["fallback", "text"]),
            ]
        );
    }

    #[tokio::test]
    async fn a_repeated_fallback_fills_in_the_model() {
        let fallback = |from: &str| AgentEvent::Fallback {
            from_model: from.into(),
            to_model: "m2".into(),
            retracted_uuids: vec![],
            uuid: String::new(),
        };
        let (_, _, t) = emit_then(
            vec![fallback(""), text("a", ""), fallback("m1"), fallback("m0")],
            false,
        )
        .await;
        assert_eq!(shape(&t)[1], (Role::Assistant, vec!["fallback", "text"]));
        let f = t[1].content[0].as_fallback().unwrap();
        assert_eq!((f.from.as_str(), f.to.as_str()), ("m1", "m2"));
    }

    #[tokio::test]
    async fn default_model_comes_from_init() {
        let (store, s) = setup().await;
        let init = |model: &str| AgentEvent::Init {
            session_id: String::new(),
            model: model.into(),
            mcp_servers: vec![],
        };
        record_as(&store, &s.id, "", vec![init("reported"), text("hi", "u1")])
            .await
            .unwrap();
        record_as(
            &store,
            &s.id,
            "picked",
            vec![init("reported"), text("hi", "u2")],
        )
        .await
        .unwrap();
        let t = store.transcript(&s.id).await.unwrap();
        assert_eq!(t[1].model, "reported", "no pick: the model the harness ran");
        assert_eq!(t[2].model, "picked", "the app's pick wins");
    }

    /// Claude answers through a tool call, so the JSON lands as a text block;
    /// Codex's last text already is the JSON, so nothing is added.
    #[tokio::test]
    async fn structured_output_lands_as_text_once() {
        let answer = serde_json::json!({"answer": 5});
        let end = || {
            AgentEvent::TurnEnd(TurnResult {
                structured_output: Some(answer.clone()),
                ..Default::default()
            })
        };

        let (store, s) = setup().await;
        record(
            &store,
            &s.id,
            vec![text("Adding.", "u1"), step("t"), result("t"), end()],
        )
        .await
        .unwrap();
        let t = store.transcript(&s.id).await.unwrap();
        assert_eq!(
            shape(&t),
            [
                (Role::User, vec!["text"]),
                (Role::Assistant, vec!["text", "tool_use"]),
                (Role::User, vec!["tool_result"]),
                (Role::Assistant, vec!["text"]),
            ]
        );
        assert_eq!(texts(&t), ["go", "Adding.", r#"{"answer":5}"#]);
        assert_eq!(t[3].stream_status, StreamStatus::Complete);

        let (store, s) = setup().await;
        record(&store, &s.id, vec![text("{ \"answer\": 5 }", "u1"), end()])
            .await
            .unwrap();
        let t = store.transcript(&s.id).await.unwrap();
        assert_eq!(texts(&t), ["go", "{ \"answer\": 5 }"]);
    }

    #[tokio::test]
    async fn finish_returns_first_error() {
        let store = Arc::new(MemoryStore::new());
        let err = record(&store, "missing", vec![text("x", "")]).await;
        assert!(matches!(err, Err(StoreError::NotFound("session", _))));
    }

    #[tokio::test]
    async fn history_after_last_summarized_compaction() {
        let (store, s) = setup().await;
        let compact = |summary: &str| AgentEvent::Compact {
            status: COMPACT_DONE.into(),
            trigger: "auto".into(),
            summary: summary.into(),
            pre_tokens: 0,
            uuid: String::new(),
            parent: String::new(),
        };
        record(
            &store,
            &s.id,
            vec![compact("sum"), step("t1"), result("t1"), compact("")],
        )
        .await
        .unwrap();
        let h = StoreHistory::new(store.clone());
        let t = h.transcript(&s.id).await;
        assert_eq!(t.len(), 4);
        assert_eq!(h.history_after(&s.id).await, t[1].id);
        assert_eq!(h.history_after(&"missing".into()).await, "");
    }
}
