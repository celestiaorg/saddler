//! JSONL [`SessionStore`]: one append-only log per session in a directory.
//!
//! `<dir>/<session id>.jsonl` holds one record per line. The first line is the
//! session header; every later write appends a record (message, block,
//! block update, completion, provider ref, status, config patch, truncate or
//! remove tombstone) and
//! reads replay the log. Nothing is rewritten in place.
//!
//! - **Forks** write a new log: the header (with the parent and fork message)
//!   followed by snapshots of the shared prefix messages, keeping their ids and
//!   origin session. Each log replays on its own, so deleting or truncating a
//!   parent never touches its forks. A block or completion for a message that
//!   several sessions hold is appended to each of their logs.
//! - **Durability.** Each record is one `write` of the line and its newline.
//!   A new log is written to a temp file, synced, then linked into place, so a
//!   session or fork appears whole or not at all. `complete_message` syncs its
//!   logs; other records reach disk when the OS flushes, so a power loss can
//!   drop the latest blocks of an unfinished message (a process crash cannot).
//!   A fan-out write to several logs is not atomic across a crash.
//! - **Recovery.** A record counts once its newline is written. A torn last
//!   line is ignored on read and cut off on [`JsonlStore::open`], so later
//!   appends start on a fresh line.
//! - **Concurrency.** A store serializes its own calls. One process owns a
//!   directory; several processes writing the same directory is unsupported.
//! - **Ids.** Session ids name the files, so they are limited to ASCII
//!   alphanumerics, `-`, `_` and `.`, and must not start with `.`.
//! - **Index.** `open` replays every log once to index sessions and which
//!   sessions hold each message. `get_session` and `list_sessions` read the
//!   index; `transcript` replays the session's log from disk.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use saddler_core::{ContentBlock, Message, MessageId, SessionId, StreamStatus, TokenUsage};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    Completion, NewMessage, NewSession, Result, Session, SessionStatus, SessionStore, StoreError,
    merge_patch, new_message, new_session, now_ms, stamp,
};

/// One log line. `at` is the write time; it becomes the session's
/// `updated_at`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Record {
    Session {
        session: Session,
    },
    Message {
        at: i64,
        message: Box<Message>,
    },
    Block {
        message: String,
        block: ContentBlock,
    },
    UpdateBlock {
        message: String,
        block: ContentBlock,
    },
    Complete {
        message: String,
        status: StreamStatus,
        usage: TokenUsage,
        total: TokenUsage,
        duration_ms: i64,
        completed_at: i64,
    },
    ProviderRef {
        at: i64,
        provider_ref: Option<String>,
    },
    Status {
        at: i64,
        status: SessionStatus,
    },
    Config {
        at: i64,
        patch: Value,
    },
    Truncate {
        after: String,
    },
    Remove {
        messages: Vec<MessageId>,
    },
}

struct Log {
    session: Session,
    messages: Vec<Message>,
}

impl Log {
    fn message(&mut self, id: &str) -> Option<&mut Message> {
        self.messages.iter_mut().rev().find(|m| m.id == id)
    }

    fn apply(&mut self, r: Record) {
        match r {
            Record::Session { .. } => {}
            Record::Message { at, message } => {
                self.session.updated_at = at;
                self.messages.push(*message);
            }
            Record::Block { message, block } => {
                if let Some(m) = self.message(&message) {
                    m.content.push(block);
                }
            }
            Record::UpdateBlock { message, block } => {
                if let Some(old) = self
                    .message(&message)
                    .and_then(|m| m.content.iter_mut().find(|b| b.id == block.id))
                {
                    *old = ContentBlock {
                        created_at: old.created_at,
                        ..block
                    };
                }
            }
            Record::Complete {
                message,
                status,
                usage,
                total,
                duration_ms,
                completed_at,
            } => {
                if let Some(m) = self.message(&message) {
                    m.stream_status = status;
                    m.usage = usage;
                    m.total = total;
                    m.duration_ms = duration_ms;
                    m.completed_at = completed_at;
                }
            }
            Record::Truncate { after } => {
                if let Some(i) = self.messages.iter().position(|m| m.id.as_str() == after) {
                    self.messages.truncate(i + 1);
                }
            }
            Record::Remove { messages } => {
                self.messages.retain(|m| !messages.contains(&m.id));
            }
            r => apply_session(&mut self.session, r),
        }
    }
}

fn apply_session(s: &mut Session, r: Record) {
    match r {
        Record::ProviderRef { at, provider_ref } => {
            s.provider_ref = provider_ref;
            s.updated_at = at;
        }
        Record::Status { at, status } => {
            s.status = status;
            s.updated_at = at;
        }
        Record::Config { at, patch } => {
            merge_patch(&mut s.config, &patch);
            s.updated_at = at;
        }
        _ => {}
    }
}

/// The length of `data` up to and including its last newline.
fn committed(data: &[u8]) -> usize {
    data.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1)
}

fn replay(path: &Path, data: &[u8]) -> Result<Log> {
    let bad = |e: &dyn std::fmt::Display| StoreError::backend(format!("{}: {e}", path.display()));
    let mut records = data[..committed(data)]
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_slice::<Record>(l).map_err(|e| bad(&e)));
    let Some(Record::Session { session }) = records.next().transpose()? else {
        return Err(bad(&"no session header"));
    };
    let mut log = Log {
        session,
        messages: Vec::new(),
    };
    for r in records {
        log.apply(r?);
    }
    Ok(log)
}

fn lines<'a>(records: impl IntoIterator<Item = &'a Record>) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    for r in records {
        serde_json::to_writer(&mut buf, r)?;
        buf.push(b'\n');
    }
    Ok(buf)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        Self::backend(e)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(e: serde_json::Error) -> Self {
        Self::backend(e)
    }
}

struct Entry {
    session: Session,
    /// Message ids in order.
    messages: Vec<String>,
}

struct Index {
    dir: PathBuf,
    sessions: HashMap<String, Entry>,
    /// Message id → the sessions whose logs hold it.
    holders: HashMap<String, Vec<String>>,
}

impl Index {
    fn load(dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&dir)?;
        let mut ix = Self {
            dir,
            sessions: HashMap::new(),
            holders: HashMap::new(),
        };
        for e in fs::read_dir(&ix.dir)? {
            let path = e?.path();
            if path.extension().is_none_or(|x| x != "jsonl") {
                continue;
            }
            let data = fs::read(&path)?;
            let end = committed(&data);
            if end < data.len() {
                OpenOptions::new()
                    .write(true)
                    .open(&path)?
                    .set_len(end as u64)?;
            }
            let log = replay(&path, &data)?;
            ix.insert(
                log.session,
                log.messages.into_iter().map(|m| m.id.into()).collect(),
            );
        }
        Ok(ix)
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.jsonl"))
    }

    fn entry(&mut self, id: &str) -> Result<&mut Entry> {
        self.sessions
            .get_mut(id)
            .ok_or_else(|| StoreError::NotFound("session", id.to_string()))
    }

    fn position(&mut self, session: &str, message: &str) -> Result<usize> {
        self.entry(session)?
            .messages
            .iter()
            .position(|m| m == message)
            .ok_or_else(|| StoreError::NotFound("message", message.to_string()))
    }

    fn holders(&self, message: &str) -> Result<Vec<String>> {
        self.holders
            .get(message)
            .cloned()
            .ok_or_else(|| StoreError::NotFound("message", message.to_string()))
    }

    fn insert(&mut self, session: Session, messages: Vec<String>) {
        for m in &messages {
            self.holders
                .entry(m.clone())
                .or_default()
                .push(session.id.to_string());
        }
        self.sessions
            .insert(session.id.to_string(), Entry { session, messages });
    }

    fn release(&mut self, session: &str, messages: Vec<String>) {
        for m in messages {
            if let Some(h) = self.holders.get_mut(&m) {
                h.retain(|s| s != session);
                if h.is_empty() {
                    self.holders.remove(&m);
                }
            }
        }
    }

    /// Writes a new log for `s` holding `messages`, all or nothing.
    fn create(&mut self, s: Session, messages: Vec<Message>) -> Result<()> {
        if !valid_id(&s.id) {
            return Err(StoreError::Invalid(format!("session id: {:?}", s.id)));
        }
        if self.sessions.contains_key(s.id.as_str()) {
            return Err(StoreError::Invalid(format!("session exists: {}", s.id)));
        }
        let ids = messages.iter().map(|m| m.id.to_string()).collect();
        let records: Vec<Record> = std::iter::once(Record::Session { session: s.clone() })
            .chain(messages.into_iter().map(|m| Record::Message {
                at: s.created_at,
                message: Box::new(m),
            }))
            .collect();
        let tmp = self.dir.join(format!("{}.tmp", s.id));
        let mut f = File::create(&tmp)?;
        f.write_all(&lines(&records)?)?;
        f.sync_all()?;
        let linked = fs::hard_link(&tmp, self.path(&s.id));
        fs::remove_file(&tmp)?;
        match linked {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                return Err(StoreError::Invalid(format!("session exists: {}", s.id)));
            }
            r => r?,
        }
        #[cfg(unix)]
        File::open(&self.dir)?.sync_all()?;
        self.insert(s, ids);
        Ok(())
    }

    fn append(&self, session: &str, r: &Record, sync: bool) -> Result<()> {
        let mut f = OpenOptions::new().append(true).open(self.path(session))?;
        f.write_all(&lines([r])?)?;
        if sync {
            f.sync_data()?;
        }
        Ok(())
    }

    /// Appends a session-field record and applies it to the index.
    fn update(&mut self, id: &str, r: Record) -> Result<()> {
        self.entry(id)?;
        self.append(id, &r, false)?;
        apply_session(&mut self.entry(id)?.session, r);
        Ok(())
    }

    /// Appends a message record to every log holding `message`.
    fn fan_out(&self, message: &str, r: Record, sync: bool) -> Result<()> {
        for s in self.holders(message)? {
            self.append(&s, &r, sync)?;
        }
        Ok(())
    }
}

/// A [`SessionStore`] keeping one append-only JSONL log per session in a
/// directory (see the module docs). Clones share the index.
#[derive(Clone)]
pub struct JsonlStore(Arc<Mutex<Index>>);

impl JsonlStore {
    /// Opens (creating if needed) a store in `dir` and indexes its logs.
    ///
    /// # Errors
    ///
    /// [`StoreError::Backend`] when `dir` cannot be created or a log cannot
    /// be read.
    pub async fn open(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        let ix = tokio::task::spawn_blocking(move || Index::load(dir))
            .await
            .map_err(StoreError::backend)??;
        Ok(Self(Arc::new(Mutex::new(ix))))
    }

    async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Index) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let ix = self.0.clone();
        tokio::task::spawn_blocking(move || {
            f(&mut ix.lock().unwrap_or_else(PoisonError::into_inner))
        })
        .await
        .map_err(StoreError::backend)?
    }
}

#[async_trait]
impl SessionStore for JsonlStore {
    async fn create_session(&self, s: NewSession) -> Result<Session> {
        let s = new_session(s, None)?;
        self.call(move |ix| {
            ix.create(s.clone(), Vec::new())?;
            Ok(s)
        })
        .await
    }

    async fn get_session(&self, id: &SessionId) -> Result<Option<Session>> {
        let id = id.to_string();
        self.call(move |ix| Ok(ix.sessions.get(&id).map(|e| e.session.clone())))
            .await
    }

    async fn list_sessions(&self, scope: &str) -> Result<Vec<Session>> {
        let scope = scope.to_owned();
        self.call(move |ix| {
            let mut out: Vec<Session> = ix
                .sessions
                .values()
                .filter(|e| e.session.scope == scope)
                .map(|e| e.session.clone())
                .collect();
            out.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
            Ok(out)
        })
        .await
    }

    async fn set_provider_ref(&self, id: &SessionId, r: Option<&str>) -> Result<()> {
        let (id, provider_ref) = (id.to_string(), r.map(str::to_owned));
        self.call(move |ix| {
            ix.update(
                &id,
                Record::ProviderRef {
                    at: now_ms(),
                    provider_ref,
                },
            )
        })
        .await
    }

    async fn set_status(&self, id: &SessionId, status: SessionStatus) -> Result<()> {
        let id = id.to_string();
        self.call(move |ix| {
            ix.update(
                &id,
                Record::Status {
                    at: now_ms(),
                    status,
                },
            )
        })
        .await
    }

    async fn patch_config(&self, id: &SessionId, patch: &Value) -> Result<()> {
        let (id, patch) = (id.to_string(), patch.clone());
        self.call(move |ix| {
            ix.update(
                &id,
                Record::Config {
                    at: now_ms(),
                    patch,
                },
            )
        })
        .await
    }

    async fn append_message(&self, session: &SessionId, m: NewMessage) -> Result<Message> {
        let m = new_message(session, m);
        self.call(move |ix| {
            if ix.holders.contains_key(m.id.as_str()) {
                return Err(StoreError::Invalid(format!("message exists: {}", m.id)));
            }
            let session = m.origin_session_id.to_string();
            ix.entry(&session)?;
            let at = now_ms();
            ix.append(
                &session,
                &Record::Message {
                    at,
                    message: Box::new(m.clone()),
                },
                false,
            )?;
            let e = ix.entry(&session)?;
            e.messages.push(m.id.to_string());
            e.session.updated_at = at;
            ix.holders.insert(m.id.to_string(), vec![session]);
            Ok(m)
        })
        .await
    }

    async fn append_block(&self, message: &MessageId, b: ContentBlock) -> Result<()> {
        let (message, block) = (message.to_string(), stamp(b, now_ms()));
        self.call(move |ix| ix.fan_out(&message.clone(), Record::Block { message, block }, false))
            .await
    }

    async fn update_block(&self, message: &MessageId, block: ContentBlock) -> Result<()> {
        let message = message.to_string();
        self.call(move |ix| {
            let holders = ix.holders(&message)?;
            let path = ix.path(&holders[0]);
            let known = replay(&path, &fs::read(&path)?)?
                .message(&message)
                .is_some_and(|m| m.content.iter().any(|b| b.id == block.id));
            if !known {
                return Err(StoreError::NotFound("block", block.id));
            }
            ix.fan_out(
                &message.clone(),
                Record::UpdateBlock { message, block },
                false,
            )
        })
        .await
    }

    async fn complete_message(&self, message: &MessageId, c: Completion) -> Result<()> {
        let message = message.to_string();
        self.call(move |ix| {
            let r = Record::Complete {
                message: message.clone(),
                status: c.status,
                usage: c.usage,
                total: c.total,
                duration_ms: c.duration_ms,
                completed_at: now_ms(),
            };
            ix.fan_out(&message, r, true)
        })
        .await
    }

    async fn transcript(&self, session: &SessionId) -> Result<Vec<Message>> {
        let session = session.to_string();
        self.call(move |ix| {
            ix.entry(&session)?;
            let path = ix.path(&session);
            Ok(replay(&path, &fs::read(&path)?)?.messages)
        })
        .await
    }

    async fn truncate_after(&self, session: &SessionId, message: &MessageId) -> Result<()> {
        let (session, message) = (session.to_string(), message.to_string());
        self.call(move |ix| {
            let at = ix.position(&session, &message)?;
            ix.append(&session, &Record::Truncate { after: message }, false)?;
            let dropped = ix.entry(&session)?.messages.split_off(at + 1);
            ix.release(&session, dropped);
            Ok(())
        })
        .await
    }

    async fn remove_messages(&self, session: &SessionId, messages: &[MessageId]) -> Result<()> {
        let (session, messages) = (session.to_string(), messages.to_vec());
        self.call(move |ix| {
            let ids = &ix.entry(&session)?.messages;
            let (dropped, kept): (Vec<String>, Vec<String>) = ids
                .iter()
                .cloned()
                .partition(|id| messages.iter().any(|m| m == id.as_str()));
            if dropped.is_empty() {
                return Ok(());
            }
            ix.append(&session, &Record::Remove { messages }, false)?;
            ix.entry(&session)?.messages = kept;
            ix.release(&session, dropped);
            Ok(())
        })
        .await
    }

    async fn fork(
        &self,
        session: &SessionId,
        at_message: &MessageId,
        into: NewSession,
    ) -> Result<Session> {
        let (session, at_message) = (session.to_string(), at_message.to_string());
        let s = new_session(into, Some((&session, &at_message)))?;
        self.call(move |ix| {
            let at = ix.position(&session, &at_message)?;
            let path = ix.path(&session);
            let mut prefix = replay(&path, &fs::read(&path)?)?.messages;
            prefix.truncate(at + 1);
            ix.create(s.clone(), prefix)?;
            Ok(s)
        })
        .await
    }

    async fn delete_session(&self, id: &SessionId) -> Result<()> {
        let id = id.to_string();
        self.call(move |ix| {
            if !ix.sessions.contains_key(&id) {
                return Ok(());
            }
            match fs::remove_file(ix.path(&id)) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            if let Some(e) = ix.sessions.remove(&id) {
                ix.release(&id, e.messages);
            }
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saddler_core::Role;
    use serde_json::json;

    fn session(id: &str) -> NewSession {
        NewSession {
            id: id.into(),
            scope: "t".into(),
            provider: "test".into(),
            ..Default::default()
        }
    }

    async fn say(store: &JsonlStore, session: &str, text: &str) -> Message {
        store
            .append_message(
                &session.into(),
                NewMessage {
                    role: Role::User,
                    content: vec![ContentBlock::text(text)],
                    ..Default::default()
                },
            )
            .await
            .unwrap()
    }

    async fn texts(store: &JsonlStore, session: &str) -> Vec<String> {
        store
            .transcript(&session.into())
            .await
            .unwrap()
            .iter()
            .map(|m| {
                m.content
                    .iter()
                    .filter_map(|b| b.as_text().map(|t| t.text))
                    .collect::<Vec<_>>()
                    .join("+")
            })
            .collect()
    }

    #[tokio::test]
    async fn conformance() {
        let dir = tempfile::tempdir().unwrap();
        crate::conformance::run(&JsonlStore::open(dir.path()).await.unwrap()).await;
    }

    #[tokio::test]
    async fn conformance_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        crate::conformance::run(&JsonlStore::open(dir.path()).await.unwrap()).await;
        let a = JsonlStore::open(dir.path()).await.unwrap();
        let b = JsonlStore::open(dir.path()).await.unwrap();
        for s in ["conf", "conf-sessions", "conf-other", "conf-fork"] {
            let (la, lb) = (
                a.list_sessions(s).await.unwrap(),
                b.list_sessions(s).await.unwrap(),
            );
            assert_eq!(la, lb);
            for s in la {
                assert_eq!(
                    a.transcript(&s.id).await.unwrap(),
                    b.transcript(&s.id).await.unwrap()
                );
            }
        }
    }

    #[tokio::test]
    async fn replay_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlStore::open(dir.path()).await.unwrap();
        let s = store.create_session(session("s")).await.unwrap();
        let m = say(&store, &s.id, "a").await;
        store
            .append_block(&m.id, ContentBlock::raw("widget", r#"{"z":"é"}"#))
            .await
            .unwrap();
        store
            .complete_message(
                &m.id,
                Completion {
                    duration_ms: 7,
                    ..Completion::complete()
                },
            )
            .await
            .unwrap();
        let gone = say(&store, &s.id, "gone").await;
        store.remove_messages(&s.id, &[gone.id]).await.unwrap();
        let widget = store.transcript(&s.id).await.unwrap()[0].content[1].clone();
        store
            .update_block(
                &m.id,
                ContentBlock {
                    content_json: r#"{"z":"ü"}"#.into(),
                    ..widget
                },
            )
            .await
            .unwrap();
        store.set_provider_ref(&s.id, Some("r1")).await.unwrap();
        store
            .set_status(&s.id, SessionStatus::Streaming)
            .await
            .unwrap();
        store
            .patch_config(&s.id, &json!({"title": "x"}))
            .await
            .unwrap();
        let before = (
            store.get_session(&s.id).await.unwrap(),
            store.transcript(&s.id).await.unwrap(),
        );
        drop(store);

        let store = JsonlStore::open(dir.path()).await.unwrap();
        let after = (
            store.get_session(&s.id).await.unwrap(),
            store.transcript(&s.id).await.unwrap(),
        );
        assert_eq!(before, after);
        let got = after.0.unwrap();
        assert_eq!(got.provider_ref.as_deref(), Some("r1"));
        assert_eq!(got.config, json!({"title": "x"}));
        assert_eq!(after.1[0].duration_ms, 7);
        assert_eq!(after.1.len(), 1);
        assert_eq!(after.1[0].content[1].content_json, r#"{"z":"ü"}"#);
    }

    #[tokio::test]
    async fn torn_last_line_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlStore::open(dir.path()).await.unwrap();
        say(
            &store,
            &store.create_session(session("s")).await.unwrap().id,
            "a",
        )
        .await;
        let path = dir.path().join("s.jsonl");
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(br#"{"message":{"at":1,"mess"#).unwrap();
        assert_eq!(texts(&store, "s").await, ["a"], "read skips the torn line");
        drop(store);

        let store = JsonlStore::open(dir.path()).await.unwrap();
        say(&store, "s", "b").await;
        assert!(fs::read(&path).unwrap().ends_with(b"\n"));
        drop(store);
        let store = JsonlStore::open(dir.path()).await.unwrap();
        assert_eq!(texts(&store, "s").await, ["a", "b"]);
    }

    #[tokio::test]
    async fn fork_replays_alone_and_shares_live_messages() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlStore::open(dir.path()).await.unwrap();
        let p = store.create_session(session("p")).await.unwrap();
        say(&store, &p.id, "a").await;
        let b = say(&store, &p.id, "b").await;
        say(&store, &p.id, "c").await;
        let f = store.fork(&p.id, &b.id, session("f")).await.unwrap();
        store
            .append_block(&b.id, ContentBlock::text("late"))
            .await
            .unwrap();
        say(&store, &f.id, "x").await;
        assert_eq!(texts(&store, &p.id).await, ["a", "b+late", "c"]);
        assert_eq!(texts(&store, &f.id).await, ["a", "b+late", "x"]);

        store.delete_session(&p.id).await.unwrap();
        assert!(!dir.path().join("p.jsonl").exists());
        drop(store);
        let store = JsonlStore::open(dir.path()).await.unwrap();
        let got = store.get_session(&f.id).await.unwrap().unwrap();
        assert_eq!(got.parent_session_id.as_deref(), Some("p"));
        assert_eq!(got.fork_message_id, Some(b.id.clone()));
        let t = store.transcript(&f.id).await.unwrap();
        assert_eq!(
            (t[1].id.as_str(), t[1].origin_session_id.as_str()),
            (b.id.as_str(), "p")
        );
        assert_eq!(texts(&store, &f.id).await, ["a", "b+late", "x"]);
        store
            .append_block(&b.id, ContentBlock::text("still"))
            .await
            .unwrap();
        assert_eq!(texts(&store, &f.id).await, ["a", "b+late+still", "x"]);
    }

    #[tokio::test]
    async fn truncate_tombstone_then_append() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlStore::open(dir.path()).await.unwrap();
        let a = say(
            &store,
            &store.create_session(session("s")).await.unwrap().id,
            "a",
        )
        .await;
        let b = say(&store, "s", "b").await;
        store.truncate_after(&"s".into(), &a.id).await.unwrap();
        say(&store, "s", "c").await;
        assert!(matches!(
            store.append_block(&b.id, ContentBlock::text("x")).await,
            Err(StoreError::NotFound(..))
        ));
        let log = fs::read_to_string(dir.path().join("s.jsonl")).unwrap();
        assert_eq!(
            log.lines().count(),
            5,
            "append-only: header, a, b, tombstone, c"
        );
        assert!(log.lines().nth(3).unwrap().starts_with(r#"{"truncate""#));
        drop(store);
        let store = JsonlStore::open(dir.path()).await.unwrap();
        assert_eq!(texts(&store, "s").await, ["a", "c"]);
    }

    #[tokio::test]
    async fn rejects_path_like_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlStore::open(dir.path()).await.unwrap();
        for id in ["../x", ".hidden", "a/b", "a\\b"] {
            assert!(matches!(
                store.create_session(session(id)).await,
                Err(StoreError::Invalid(_))
            ));
        }
        assert!(fs::read_dir(dir.path()).unwrap().next().is_none());
    }

    #[tokio::test]
    async fn large_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonlStore::open(dir.path()).await.unwrap();
        store.create_session(session("big")).await.unwrap();
        let mut ids = Vec::new();
        for i in 0..2000 {
            let m = say(&store, "big", &i.to_string()).await;
            for j in 0..3 {
                store
                    .append_block(&m.id, ContentBlock::text(&format!("{i}.{j}")))
                    .await
                    .unwrap();
            }
            ids.push(m.id);
        }
        let f = store
            .fork(&"big".into(), &ids[999], session("big-fork"))
            .await
            .unwrap();
        drop(store);
        let store = JsonlStore::open(dir.path()).await.unwrap();
        let t = store.transcript(&"big".into()).await.unwrap();
        assert_eq!(t.len(), 2000);
        assert!(
            t.iter()
                .zip(&ids)
                .all(|(m, id)| m.id == *id && m.content.len() == 4)
        );
        assert_eq!(t[1234].content[3].as_text().unwrap().text, "1234.2");
        assert_eq!(store.transcript(&f.id).await.unwrap(), t[..1000]);
    }
}
