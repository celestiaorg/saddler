//! In-memory [`SessionStore`]: the test double and reference implementation.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use saddler_core::{ContentBlock, Message, MessageId, SessionId};
use serde_json::Value;

use crate::{
    Completion, NewMessage, NewSession, Result, Session, SessionStatus, SessionStore, StoreError,
    merge_patch, new_message, new_session, now_ms, stamp,
};

/// A [`SessionStore`] held in memory; everything is lost on drop.
#[derive(Default)]
pub struct MemoryStore(Mutex<Inner>);

#[derive(Default)]
struct Inner {
    sessions: HashMap<SessionId, Session>,
    /// Session id → message ids; the position is the message's index.
    order: HashMap<SessionId, Vec<MessageId>>,
    messages: HashMap<MessageId, Message>,
}

impl Inner {
    fn session(&mut self, id: &str) -> Result<&mut Session> {
        self.sessions
            .get_mut(id)
            .ok_or_else(|| StoreError::NotFound("session", id.to_owned()))
    }

    fn message(&mut self, id: &str) -> Result<&mut Message> {
        self.messages
            .get_mut(id)
            .ok_or_else(|| StoreError::NotFound("message", id.to_owned()))
    }

    fn position(&self, session: &str, message: &str) -> Result<usize> {
        self.order
            .get(session)
            .and_then(|ids| ids.iter().position(|m| m == message))
            .ok_or_else(|| StoreError::NotFound("message", message.to_owned()))
    }

    fn touch(&mut self, id: &str, f: impl FnOnce(&mut Session)) -> Result<()> {
        let s = self.session(id)?;
        f(s);
        s.updated_at = now_ms();
        Ok(())
    }

    /// Drops messages no session contains.
    fn gc(&mut self) {
        let order = &self.order;
        self.messages
            .retain(|id, _| order.values().any(|ids| ids.contains(id)));
    }
}

impl MemoryStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl SessionStore for MemoryStore {
    async fn create_session(&self, s: NewSession) -> Result<Session> {
        let s = new_session(s, None)?;
        let mut g = self.lock();
        if g.sessions.contains_key(&s.id) {
            return Err(StoreError::Invalid(format!("session exists: {}", s.id)));
        }
        g.order.insert(s.id.clone(), Vec::new());
        g.sessions.insert(s.id.clone(), s.clone());
        Ok(s)
    }

    async fn get_session(&self, id: &SessionId) -> Result<Option<Session>> {
        Ok(self.lock().sessions.get(id).cloned())
    }

    async fn list_sessions(&self, scope: &str) -> Result<Vec<Session>> {
        let mut out: Vec<Session> = self
            .lock()
            .sessions
            .values()
            .filter(|s| s.scope == scope)
            .cloned()
            .collect();
        out.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
        Ok(out)
    }

    async fn set_provider_ref(&self, id: &SessionId, r: Option<&str>) -> Result<()> {
        self.lock()
            .touch(id, |s| s.provider_ref = r.map(str::to_owned))
    }

    async fn set_status(&self, id: &SessionId, status: SessionStatus) -> Result<()> {
        self.lock().touch(id, |s| s.status = status)
    }

    async fn patch_config(&self, id: &SessionId, patch: &Value) -> Result<()> {
        self.lock().touch(id, |s| merge_patch(&mut s.config, patch))
    }

    async fn append_message(&self, session: &SessionId, m: NewMessage) -> Result<Message> {
        let m = new_message(session, m);
        let mut g = self.lock();
        if g.messages.contains_key(&m.id) {
            return Err(StoreError::Invalid(format!("message exists: {}", m.id)));
        }
        g.touch(session, |_| {})?;
        g.order
            .entry(session.to_owned())
            .or_default()
            .push(m.id.clone());
        g.messages.insert(m.id.clone(), m.clone());
        Ok(m)
    }

    async fn append_block(&self, message: &MessageId, b: ContentBlock) -> Result<()> {
        let b = stamp(b, now_ms());
        self.lock().message(message)?.content.push(b);
        Ok(())
    }

    async fn update_block(&self, message: &MessageId, b: ContentBlock) -> Result<()> {
        let mut g = self.lock();
        let old = g
            .message(message)?
            .content
            .iter_mut()
            .find(|c| c.id == b.id)
            .ok_or_else(|| StoreError::NotFound("block", b.id.clone()))?;
        *old = ContentBlock {
            created_at: old.created_at,
            ..b
        };
        Ok(())
    }

    async fn complete_message(&self, message: &MessageId, c: Completion) -> Result<()> {
        let mut g = self.lock();
        let m = g.message(message)?;
        m.stream_status = c.status;
        m.usage = c.usage;
        m.total = c.total;
        m.duration_ms = c.duration_ms;
        m.completed_at = now_ms();
        Ok(())
    }

    async fn transcript(&self, session: &SessionId) -> Result<Vec<Message>> {
        let g = self.lock();
        let ids = g
            .order
            .get(session)
            .ok_or_else(|| StoreError::NotFound("session", session.to_string()))?;
        Ok(ids
            .iter()
            .filter_map(|id| g.messages.get(id).cloned())
            .collect())
    }

    async fn truncate_after(&self, session: &SessionId, message: &MessageId) -> Result<()> {
        let mut g = self.lock();
        let at = g.position(session, message)?;
        if let Some(ids) = g.order.get_mut(session) {
            ids.truncate(at + 1);
        }
        g.gc();
        Ok(())
    }

    async fn remove_messages(&self, session: &SessionId, messages: &[MessageId]) -> Result<()> {
        let mut g = self.lock();
        g.order
            .get_mut(session)
            .ok_or_else(|| StoreError::NotFound("session", session.to_string()))?
            .retain(|id| !messages.contains(id));
        g.gc();
        Ok(())
    }

    async fn fork(
        &self,
        session: &SessionId,
        at_message: &MessageId,
        into: NewSession,
    ) -> Result<Session> {
        let s = new_session(into, Some((session, at_message)))?;
        let mut g = self.lock();
        let at = g.position(session, at_message)?;
        if g.sessions.contains_key(&s.id) {
            return Err(StoreError::Invalid(format!("session exists: {}", s.id)));
        }
        let prefix = g.order[session][..=at].to_vec();
        g.order.insert(s.id.clone(), prefix);
        g.sessions.insert(s.id.clone(), s.clone());
        Ok(s)
    }

    async fn delete_session(&self, id: &SessionId) -> Result<()> {
        let mut g = self.lock();
        g.sessions.remove(id);
        g.order.remove(id);
        g.gc();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn conformance() {
        crate::conformance::run(&super::MemoryStore::new()).await;
    }
}
