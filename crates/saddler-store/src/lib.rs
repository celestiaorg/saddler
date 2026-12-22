//! saddler-store: session transcript storage.
//!
//! - [`SessionStore`]: the transcript-only storage contract. Writes follow the
//!   event stream (open message → append blocks → complete); only
//!   [`SessionStore::update_block`], [`SessionStore::remove_messages`],
//!   [`SessionStore::truncate_after`] and [`SessionStore::patch_config`]
//!   change existing data. Each call is atomic.
//! - [`Recorder`]: an [`saddler_core::EventSink`] that writes a turn's
//!   [`saddler_core::AgentEvent`]s through a store.
//! - [`StoreHistory`]: a [`saddler_core::HistorySource`] over a store, for
//!   providers that rebuild input from the transcript (compatible).
//! - Engines: [`sqlite::SqliteStore`] (default feature `sqlite`),
//!   `memory::MemoryStore` (feature `memory`) and `jsonl::JsonlStore`
//!   (feature `jsonl`).
//! - `conformance` (feature): the behavior every engine must pass.
//!
//! # Recording a turn
//!
//! The app writes the user message itself, then hands a [`Recorder`] to the
//! turn as its sink (or calls [`Recorder::emit`](saddler_core::EventSink::emit)
//! from its own sink). After `run_turn` returns, call [`Recorder::finish`] on
//! `Ok` and [`Recorder::finish_failed`] on `Err`:
//!
//! ```
//! use std::sync::{Arc, Mutex};
//!
//! use saddler_core::{
//!     AgentEvent, ContentBlock, EventSink, Provider, Role, SessionId, StreamStatus,
//!     TurnContext, TurnRequest, TurnResult,
//! };
//! use saddler_store::sqlite::SqliteStore;
//! use saddler_store::{NewMessage, NewSession, Recorder, SessionStore};
//! use tokio_util::sync::CancellationToken;
//!
//! async fn turn(
//!     provider: &dyn Provider,
//!     store: Arc<dyn SessionStore>,
//!     session: &SessionId,
//!     prompt: &str,
//! ) -> Result<TurnResult, Box<dyn std::error::Error>> {
//!     let user = store
//!         .append_message(session, NewMessage {
//!             role: Role::User,
//!             provider: provider.id().into(),
//!             stream_status: StreamStatus::Complete,
//!             content: vec![ContentBlock::text(prompt)],
//!             ..Default::default()
//!         })
//!         .await?;
//!     let recorder = Arc::new(Recorder::new(store.clone(), session, provider.id(), ""));
//!     let cx = TurnContext::new(CancellationToken::new(), recorder.clone());
//!     let req = TurnRequest {
//!         prompt: prompt.into(),
//!         session_id: session.clone(),
//!         user_message_id: user.id,
//!         ..Default::default()
//!     };
//!     match provider.run_turn(req, cx).await {
//!         Ok(r) => {
//!             recorder.finish().await?;
//!             Ok(r)
//!         }
//!         Err(e) => {
//!             recorder.finish_failed().await?;
//!             Err(e.into())
//!         }
//!     }
//! }
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! // The app owns the connection; saddler's tables get a prefix.
//! let conn = rusqlite::Connection::open_in_memory()?;
//! let store: Arc<dyn SessionStore> =
//!     Arc::new(SqliteStore::open(Arc::new(Mutex::new(conn)), "saddler_").await?);
//! let session = store.create_session(NewSession::default()).await?;
//!
//! // What a provider would emit:
//! let rec = Recorder::new(store.clone(), &session.id, "demo", "demo-model");
//! rec.emit(AgentEvent::Text {
//!     text: "Hello.".into(),
//!     uuid: String::new(),
//!     parent: String::new(),
//! });
//! rec.finish().await?;
//!
//! let t = store.transcript(&session.id).await?;
//! assert_eq!(t[0].role, Role::Assistant);
//! assert_eq!(t[0].stream_status, StreamStatus::Complete);
//! assert_eq!(t[0].content[0].as_text().unwrap().text, "Hello.");
//! # Ok(())
//! # }
//! ```
//!
//! `memory::MemoryStore::new()` and `jsonl::JsonlStore::open(dir)` drop in
//! for `SqliteStore`.

// Engine helpers below are unused when only the trait and recorder are built.
#![cfg_attr(
    not(any(test, feature = "memory", feature = "sqlite", feature = "jsonl")),
    allow(dead_code)
)]

#[cfg(any(test, feature = "conformance"))]
pub mod conformance;
#[cfg(feature = "jsonl")]
pub mod jsonl;
#[cfg(any(test, feature = "memory"))]
pub mod memory;
mod recorder;
#[cfg(feature = "sqlite")]
pub mod sqlite;

use async_trait::async_trait;
use saddler_core::{ContentBlock, Message, MessageId, Role, SessionId, StreamStatus, TokenUsage};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use recorder::{Recorder, StoreHistory};

/// A store call's result.
pub type Result<T, E = StoreError> = std::result::Result<T, E>;

/// Why a store call failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StoreError {
    /// The named thing (`"session"`, `"message"`, `"block"`) with this id
    /// does not exist.
    #[error("{0} not found: {1}")]
    NotFound(&'static str, String),
    /// The arguments break a rule (a non-object config, a bad id or
    /// prefix).
    #[error("invalid: {0}")]
    Invalid(String),
    /// The engine itself failed (SQLite, I/O).
    #[error(transparent)]
    Backend(Box<dyn std::error::Error + Send + Sync>),
}

impl StoreError {
    /// Wraps an engine error.
    pub fn backend(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self::Backend(e.into())
    }
}

/// Whether a turn is writing into the session. The [`Recorder`] sets
/// `Streaming` on the first write and `Idle` on finish; a session left
/// `Streaming` after a restart had its turn interrupted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum SessionStatus {
    /// No turn is recording.
    #[default]
    Idle,
    /// A turn is recording.
    Streaming,
}

impl SessionStatus {
    /// The lowercase name, as stored.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Streaming => "streaming",
        }
    }

    /// The inverse of [`SessionStatus::as_str`]; `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "idle" => Some(Self::Idle),
            "streaming" => Some(Self::Streaming),
            _ => None,
        }
    }
}

/// One conversation: an ordered list of [`Message`]s plus metadata.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Session {
    /// A UUIDv7 unless the creator chose one.
    pub id: SessionId,
    /// The app's grouping key (a project, a connection, a workspace).
    pub scope: String,
    /// The [`saddler_core::Provider::id`] the session was created for.
    pub provider: String,
    /// The provider's resume handle (Claude session, Codex thread, ...).
    pub provider_ref: Option<String>,
    /// Set on forks: the session forked from and the last shared message.
    pub parent_session_id: Option<SessionId>,
    /// On forks: the last message shared with the parent.
    pub fork_message_id: Option<MessageId>,
    /// Whether a turn is recording into it.
    pub status: SessionStatus,
    /// App-specific session fields. Always a JSON object.
    pub config: Value,
    /// Unix ms.
    pub created_at: i64,
    /// Unix ms of the last write to the session row.
    pub updated_at: i64,
}

/// The fields of a session to create.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NewSession {
    /// Empty mints a UUIDv7.
    pub id: SessionId,
    /// [`Session::scope`].
    pub scope: String,
    /// [`Session::provider`].
    pub provider: String,
    /// A JSON object; `null` means `{}`.
    pub config: Value,
}

/// How a message ended. See [`SessionStore::complete_message`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Completion {
    /// The final status (`Complete` or `Error`).
    pub status: StreamStatus,
    /// The context meter's last-request footprint.
    pub usage: TokenUsage,
    /// Tokens billed across the turn this message ended.
    pub total: TokenUsage,
    /// The wall time of the turn this message ended; 0 when it did not end
    /// one.
    pub duration_ms: i64,
}

impl Completion {
    /// `Complete` with no usage (a message that did not end the turn).
    pub fn complete() -> Self {
        Self {
            status: StreamStatus::Complete,
            ..Default::default()
        }
    }
}

/// The fields of a message to append.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NewMessage {
    /// Empty mints a UUIDv7.
    pub id: MessageId,
    /// [`Message::role`].
    pub role: Role,
    /// [`Message::model`]; empty on user messages.
    pub model: String,
    /// [`Message::provider`].
    pub provider: String,
    /// Usually `Complete` for a user prompt the app writes, `Streaming`
    /// for a message a turn will keep writing.
    pub stream_status: StreamStatus,
    /// Unix ms; 0 is the write time.
    pub created_at: i64,
    /// Initial blocks, written with the message.
    pub content: Vec<ContentBlock>,
}

/// Transcript storage. Message order within a session is an explicit index;
/// forked sessions share their prefix messages with the parent.
#[async_trait]
pub trait SessionStore: Send + Sync {
    /// Creates an empty session. `Invalid` when `config` is not an object
    /// or null.
    async fn create_session(&self, s: NewSession) -> Result<Session>;
    /// `None` when absent.
    async fn get_session(&self, id: &SessionId) -> Result<Option<Session>>;
    /// Sessions of `scope`, oldest first.
    async fn list_sessions(&self, scope: &str) -> Result<Vec<Session>>;
    /// Sets (or clears) [`Session::provider_ref`].
    async fn set_provider_ref(&self, id: &SessionId, r: Option<&str>) -> Result<()>;
    /// Sets [`Session::status`].
    async fn set_status(&self, id: &SessionId, status: SessionStatus) -> Result<()>;
    /// Applies an RFC 7396 JSON merge patch to the session config
    /// ([`merge_patch`]).
    async fn patch_config(&self, id: &SessionId, patch: &Value) -> Result<()>;

    /// Appends a message (and its initial blocks) at the end of the session.
    async fn append_message(&self, session: &SessionId, m: NewMessage) -> Result<Message>;
    /// Appends a block to the end of a message. An empty block id is minted;
    /// a zero `created_at` is the write time.
    async fn append_block(&self, message: &MessageId, b: ContentBlock) -> Result<()>;
    /// Replaces the type and payload of the block of `message` with `b`'s id,
    /// keeping its position and `created_at` (tool arguments that arrive
    /// late). Sessions sharing the message see the change.
    async fn update_block(&self, message: &MessageId, b: ContentBlock) -> Result<()>;
    /// Sets the final status, usage, turn totals, duration and
    /// `completed_at`.
    async fn complete_message(&self, message: &MessageId, c: Completion) -> Result<()>;

    /// The session's messages in order, each with its blocks in order.
    async fn transcript(&self, session: &SessionId) -> Result<Vec<Message>>;
    /// Drops every message after `message` from the session. Messages still
    /// in another session (through a fork) are kept there.
    async fn truncate_after(&self, session: &SessionId, message: &MessageId) -> Result<()>;
    /// Drops `messages` from the session, keeping the order of the rest. Ids
    /// not in the session are ignored; messages still in another session are
    /// kept there.
    async fn remove_messages(&self, session: &SessionId, messages: &[MessageId]) -> Result<()>;
    /// A new session sharing `session`'s messages up to and including
    /// `at_message`.
    async fn fork(
        &self,
        session: &SessionId,
        at_message: &MessageId,
        into: NewSession,
    ) -> Result<Session>;
    /// Deletes the session and every message no other session contains.
    /// Deleting an absent session is a no-op.
    async fn delete_session(&self, id: &SessionId) -> Result<()>;
}

/// RFC 7396 JSON merge patch: objects merge recursively, `null` removes a
/// key, anything else replaces.
pub fn merge_patch(target: &mut Value, patch: &Value) {
    let Value::Object(p) = patch else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = Value::Object(Default::default());
    }
    if let Value::Object(t) = target {
        for (k, v) in p {
            if v.is_null() {
                t.remove(k);
            } else {
                merge_patch(t.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
    }
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

pub(crate) fn id_or_new(id: &str) -> String {
    if id.is_empty() {
        uuid::Uuid::now_v7().to_string()
    } else {
        id.to_owned()
    }
}

pub(crate) fn config_or_empty(v: Value) -> Result<Value> {
    match v {
        Value::Null => Ok(Value::Object(Default::default())),
        Value::Object(_) => Ok(v),
        _ => Err(StoreError::Invalid(
            "session config must be an object".into(),
        )),
    }
}

/// Stamps a block's id and time for writing.
pub(crate) fn stamp(mut b: ContentBlock, now: i64) -> ContentBlock {
    b.id = id_or_new(&b.id);
    if b.created_at == 0 {
        b.created_at = now;
    }
    b
}

/// The message a [`NewMessage`] becomes in `session`.
pub(crate) fn new_message(session: &str, m: NewMessage) -> Message {
    let now = now_ms();
    let created_at = if m.created_at == 0 { now } else { m.created_at };
    Message {
        id: id_or_new(&m.id).into(),
        origin_session_id: session.into(),
        role: m.role,
        model: m.model,
        provider: m.provider,
        stream_status: m.stream_status,
        created_at,
        content: m.content.into_iter().map(|b| stamp(b, now)).collect(),
        ..Default::default()
    }
}

pub(crate) fn new_session(s: NewSession, parent: Option<(&str, &str)>) -> Result<Session> {
    let now = now_ms();
    Ok(Session {
        id: id_or_new(&s.id).into(),
        scope: s.scope,
        provider: s.provider,
        provider_ref: None,
        parent_session_id: parent.map(|p| p.0.into()),
        fork_message_id: parent.map(|p| p.1.into()),
        status: SessionStatus::Idle,
        config: config_or_empty(s.config)?,
        created_at: now,
        updated_at: now,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merge_patch_rfc7396() {
        let mut v = json!({"a": 1, "b": {"c": 2, "d": 3}});
        merge_patch(&mut v, &json!({"a": null, "b": {"c": 9}, "e": [1]}));
        assert_eq!(v, json!({"b": {"c": 9, "d": 3}, "e": [1]}));
    }
}
