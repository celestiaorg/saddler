//! saddler-store: session transcript storage.
//!
//! - [`SessionStore`]: the transcript-only storage contract. Writes follow the
//!   event stream (open message → append blocks → complete); only
//!   [`SessionStore::truncate_after`] and [`SessionStore::patch_config`]
//!   change existing data. Each call is atomic.
//! - [`Recorder`]: an [`saddler_core::EventSink`] that writes a turn's
//!   [`saddler_core::AgentEvent`]s through a store.
//! - [`StoreHistory`]: a [`saddler_core::HistorySource`] over a store.
//! - Engines: `sqlite` (default feature), `memory` and `jsonl`.
//! - `conformance` (feature): the behavior every engine must pass.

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
use saddler_core::{ContentBlock, Message, Role, StreamStatus, TokenUsage};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use recorder::{Recorder, StoreHistory};

pub type Result<T, E = StoreError> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{0} not found: {1}")]
    NotFound(&'static str, String),
    #[error("invalid: {0}")]
    Invalid(String),
    #[error(transparent)]
    Backend(Box<dyn std::error::Error + Send + Sync>),
}

impl StoreError {
    pub fn backend(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self::Backend(e.into())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionStatus {
    #[default]
    Idle,
    Streaming,
}

impl SessionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Streaming => "streaming",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "idle" => Some(Self::Idle),
            "streaming" => Some(Self::Streaming),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Session {
    pub id: String,
    /// The app's grouping key (a project, a connection, a workspace).
    pub scope: String,
    pub provider: String,
    /// The provider's resume handle (Claude session, Codex thread, ...).
    pub provider_ref: Option<String>,
    /// Set on forks: the session forked from and the last shared message.
    pub parent_session_id: Option<String>,
    pub fork_message_id: Option<String>,
    pub status: SessionStatus,
    /// App-specific session fields. Always a JSON object.
    pub config: Value,
    /// Unix ms.
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NewSession {
    /// Empty mints a UUIDv7.
    pub id: String,
    pub scope: String,
    pub provider: String,
    /// A JSON object; `null` means `{}`.
    pub config: Value,
}

/// How a message ended. See [`SessionStore::complete_message`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Completion {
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

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NewMessage {
    /// Empty mints a UUIDv7.
    pub id: String,
    pub role: Role,
    pub model: String,
    pub provider: String,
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
    async fn create_session(&self, s: NewSession) -> Result<Session>;
    /// `None` when absent.
    async fn get_session(&self, id: &str) -> Result<Option<Session>>;
    /// Sessions of `scope`, oldest first.
    async fn list_sessions(&self, scope: &str) -> Result<Vec<Session>>;
    async fn set_provider_ref(&self, id: &str, r: Option<&str>) -> Result<()>;
    async fn set_status(&self, id: &str, status: SessionStatus) -> Result<()>;
    /// Applies an RFC 7396 JSON merge patch to the session config
    /// ([`merge_patch`]).
    async fn patch_config(&self, id: &str, patch: &Value) -> Result<()>;

    /// Appends a message (and its initial blocks) at the end of the session.
    async fn append_message(&self, session: &str, m: NewMessage) -> Result<Message>;
    /// Appends a block to the end of a message. An empty block id is minted;
    /// a zero `created_at` is the write time.
    async fn append_block(&self, message: &str, b: ContentBlock) -> Result<()>;
    /// Sets the final status, usage, turn totals, duration and
    /// `completed_at`.
    async fn complete_message(&self, message: &str, c: Completion) -> Result<()>;

    /// The session's messages in order, each with its blocks in order.
    async fn transcript(&self, session: &str) -> Result<Vec<Message>>;
    /// Drops every message after `message` from the session. Messages still
    /// in another session (through a fork) are kept there.
    async fn truncate_after(&self, session: &str, message: &str) -> Result<()>;
    /// A new session sharing `session`'s messages up to and including
    /// `at_message`.
    async fn fork(&self, session: &str, at_message: &str, into: NewSession) -> Result<Session>;
    /// Deletes the session and every message no other session contains.
    /// Deleting an absent session is a no-op.
    async fn delete_session(&self, id: &str) -> Result<()>;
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
        id: id_or_new(&m.id),
        origin_session_id: session.to_owned(),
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
        id: id_or_new(&s.id),
        scope: s.scope,
        provider: s.provider,
        provider_ref: None,
        parent_session_id: parent.map(|p| p.0.to_owned()),
        fork_message_id: parent.map(|p| p.1.to_owned()),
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
