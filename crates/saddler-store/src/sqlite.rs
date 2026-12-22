//! SQLite [`SessionStore`] over a connection the app may share.
//!
//! Tables (each name carries the optional prefix): `session`, `message`,
//! `session_message` (membership and order; forks share rows here instead of
//! copying messages) and `message_content`. A trigger drops a message and its
//! blocks once no session contains it, so cleanup does not depend on
//! `PRAGMA foreign_keys`. Migrations are tracked in `saddler_migration`.

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use saddler_core::{ContentBlock, Message, MessageId, Role, SessionId, StreamStatus, TokenUsage};
use serde_json::Value;

use crate::{
    Completion, NewMessage, NewSession, Result, Session, SessionStatus, SessionStore, StoreError,
    merge_patch, new_message, new_session, now_ms, stamp,
};

/// `{p}` is the table prefix.
const MIGRATIONS: &[&str] = &[r#"
CREATE TABLE {p}session (
    id                   TEXT PRIMARY KEY,
    scope                TEXT NOT NULL,
    provider             TEXT NOT NULL DEFAULT '',
    provider_session_ref TEXT,
    parent_session_id    TEXT,
    fork_message_id      TEXT,
    status               TEXT NOT NULL DEFAULT 'idle',
    config_json          TEXT NOT NULL DEFAULT '{}',
    created_at           INTEGER NOT NULL,
    updated_at           INTEGER NOT NULL
);
CREATE INDEX {p}idx_session_scope ON {p}session (scope, created_at);
CREATE INDEX {p}idx_session_parent ON {p}session (parent_session_id)
    WHERE parent_session_id IS NOT NULL;

CREATE TABLE {p}message (
    id                    TEXT PRIMARY KEY,
    origin_session_id     TEXT NOT NULL,
    role                  TEXT NOT NULL,
    model_id              TEXT NOT NULL DEFAULT '',
    provider              TEXT NOT NULL DEFAULT '',
    stream_status         TEXT NOT NULL DEFAULT 'pending',
    input_tokens          INTEGER NOT NULL DEFAULT 0,
    output_tokens         INTEGER NOT NULL DEFAULT 0,
    cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens     INTEGER NOT NULL DEFAULT 0,
    context_window        INTEGER NOT NULL DEFAULT 0,
    total_input_tokens          INTEGER NOT NULL DEFAULT 0,
    total_output_tokens         INTEGER NOT NULL DEFAULT 0,
    total_cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
    total_cache_read_tokens     INTEGER NOT NULL DEFAULT 0,
    duration_ms           INTEGER NOT NULL DEFAULT 0,
    created_at            INTEGER NOT NULL,
    completed_at          INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE {p}session_message (
    session_id TEXT NOT NULL REFERENCES {p}session(id) ON DELETE CASCADE,
    message_id TEXT NOT NULL REFERENCES {p}message(id) ON DELETE CASCADE,
    idx        INTEGER NOT NULL,
    PRIMARY KEY (session_id, message_id)
);
CREATE UNIQUE INDEX {p}idx_session_message ON {p}session_message (session_id, idx);
CREATE INDEX {p}idx_session_message_msg ON {p}session_message (message_id);

CREATE TABLE {p}message_content (
    id           TEXT PRIMARY KEY,
    message_id   TEXT NOT NULL REFERENCES {p}message(id) ON DELETE CASCADE,
    idx          INTEGER NOT NULL,
    type         TEXT NOT NULL,
    content_json TEXT NOT NULL,
    created_at   INTEGER NOT NULL
);
CREATE UNIQUE INDEX {p}idx_content_msg ON {p}message_content (message_id, idx);

CREATE TRIGGER {p}session_message_gc
    AFTER DELETE ON {p}session_message
    WHEN NOT EXISTS (SELECT 1 FROM {p}session_message WHERE message_id = OLD.message_id)
BEGIN
    DELETE FROM {p}message_content WHERE message_id = OLD.message_id;
    DELETE FROM {p}message WHERE id = OLD.message_id;
END;
"#];

const SESSION_COLS: &str = "id, scope, provider, provider_session_ref, parent_session_id, \
     fork_message_id, status, config_json, created_at, updated_at";

/// A [`SessionStore`] in a SQLite database the app opens. Clones share the
/// connection.
#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
    prefix: Arc<str>,
}

impl SqliteStore {
    /// Wraps `conn` and applies pending migrations. `prefix` (ASCII
    /// alphanumerics and `_`) is prepended to every table, index and trigger
    /// name.
    ///
    /// # Errors
    ///
    /// [`StoreError::Invalid`] for a bad `prefix`, [`StoreError::Backend`]
    /// when a migration fails.
    pub async fn open(conn: Arc<Mutex<Connection>>, prefix: &str) -> Result<Self> {
        if !prefix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(StoreError::Invalid(format!("table prefix: {prefix:?}")));
        }
        let s = Self {
            conn,
            prefix: prefix.into(),
        };
        s.call(migrate).await?;
        Ok(s)
    }

    /// Runs `f` on the blocking pool inside one transaction.
    async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Transaction<'_>, &str) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let conn = self.conn.clone();
        let p = self.prefix.clone();
        tokio::task::spawn_blocking(move || {
            let mut c = conn.lock().unwrap_or_else(PoisonError::into_inner);
            let tx = c.transaction()?;
            let out = f(&tx, &p)?;
            tx.commit()?;
            Ok(out)
        })
        .await
        .map_err(StoreError::backend)?
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        Self::backend(e)
    }
}

fn q(p: &str, sql: &str) -> String {
    sql.replace("{p}", p)
}

fn migrate(c: &Transaction<'_>, p: &str) -> Result<()> {
    c.execute_batch(&q(
        p,
        "CREATE TABLE IF NOT EXISTS {p}saddler_migration (
            version    INTEGER PRIMARY KEY,
            applied_at INTEGER NOT NULL
        )",
    ))?;
    let have: i64 = c.query_row(
        &q(
            p,
            "SELECT COALESCE(MAX(version), 0) FROM {p}saddler_migration",
        ),
        [],
        |r| r.get(0),
    )?;
    for (v, sql) in (1_i64..).zip(MIGRATIONS).skip(have.max(0) as usize) {
        c.execute_batch(&q(p, sql))?;
        c.execute(
            &q(p, "INSERT INTO {p}saddler_migration VALUES (?1, ?2)"),
            params![v, now_ms()],
        )?;
    }
    Ok(())
}

fn session_row(r: &Row<'_>) -> rusqlite::Result<Session> {
    Ok(Session {
        id: r.get::<_, String>(0)?.into(),
        scope: r.get(1)?,
        provider: r.get(2)?,
        provider_ref: r.get(3)?,
        parent_session_id: r.get::<_, Option<String>>(4)?.map(Into::into),
        fork_message_id: r.get::<_, Option<String>>(5)?.map(Into::into),
        status: SessionStatus::parse(&r.get::<_, String>(6)?).unwrap_or_default(),
        config: r.get(7)?,
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
    })
}

fn message_row(r: &Row<'_>) -> rusqlite::Result<Message> {
    Ok(Message {
        id: r.get::<_, String>(0)?.into(),
        origin_session_id: r.get::<_, String>(1)?.into(),
        role: Role::parse(&r.get::<_, String>(2)?).unwrap_or_default(),
        model: r.get(3)?,
        provider: r.get(4)?,
        stream_status: StreamStatus::parse(&r.get::<_, String>(5)?).unwrap_or_default(),
        usage: TokenUsage {
            input_tokens: r.get(6)?,
            output_tokens: r.get(7)?,
            cache_creation_tokens: r.get(8)?,
            cache_read_tokens: r.get(9)?,
            context_window: r.get(10)?,
        },
        created_at: r.get(11)?,
        completed_at: r.get(12)?,
        total: TokenUsage {
            input_tokens: r.get(13)?,
            output_tokens: r.get(14)?,
            cache_creation_tokens: r.get(15)?,
            cache_read_tokens: r.get(16)?,
            context_window: 0,
        },
        duration_ms: r.get(17)?,
        ..Default::default()
    })
}

fn insert_session(c: &Transaction<'_>, p: &str, s: &Session) -> Result<()> {
    c.execute(
        &q(p, &format!("INSERT INTO {{p}}session ({SESSION_COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)")),
        params![
            s.id.as_str(),
            s.scope,
            s.provider,
            s.provider_ref,
            s.parent_session_id.as_deref(),
            s.fork_message_id.as_deref(),
            s.status.as_str(),
            s.config,
            s.created_at,
            s.updated_at
        ],
    )?;
    Ok(())
}

fn get_session(c: &Transaction<'_>, p: &str, id: &str) -> Result<Option<Session>> {
    Ok(c.query_row(
        &q(
            p,
            &format!("SELECT {SESSION_COLS} FROM {{p}}session WHERE id = ?1"),
        ),
        [id],
        session_row,
    )
    .optional()?)
}

/// Updates one session row, bumping `updated_at`.
fn update_session(
    c: &Transaction<'_>,
    p: &str,
    id: &str,
    set: &str,
    v: impl rusqlite::ToSql,
) -> Result<()> {
    let n = c.execute(
        &q(
            p,
            &format!("UPDATE {{p}}session SET {set} = ?2, updated_at = ?3 WHERE id = ?1"),
        ),
        params![id, v, now_ms()],
    )?;
    if n == 0 {
        return Err(StoreError::NotFound("session", id.to_string()));
    }
    Ok(())
}

fn message_idx(c: &Transaction<'_>, p: &str, session: &str, message: &str) -> Result<i64> {
    c.query_row(
        &q(
            p,
            "SELECT idx FROM {p}session_message WHERE session_id = ?1 AND message_id = ?2",
        ),
        [session, message],
        |r| r.get(0),
    )
    .optional()?
    .ok_or_else(|| StoreError::NotFound("message", message.to_string()))
}

fn insert_block(c: &Transaction<'_>, p: &str, message: &str, b: &ContentBlock) -> Result<()> {
    c.execute(
        &q(
            p,
            "INSERT INTO {p}message_content (id, message_id, idx, type, content_json, created_at)
             SELECT ?1, ?2, COALESCE(MAX(idx) + 1, 0), ?3, ?4, ?5
             FROM {p}message_content WHERE message_id = ?2",
        ),
        params![b.id, message, b.r#type, b.content_json, b.created_at],
    )?;
    Ok(())
}

#[async_trait]
impl SessionStore for SqliteStore {
    async fn create_session(&self, s: NewSession) -> Result<Session> {
        let s = new_session(s, None)?;
        self.call(move |c, p| {
            insert_session(c, p, &s)?;
            Ok(s)
        })
        .await
    }

    async fn get_session(&self, id: &SessionId) -> Result<Option<Session>> {
        let id = id.to_string();
        self.call(move |c, p| get_session(c, p, &id)).await
    }

    async fn list_sessions(&self, scope: &str) -> Result<Vec<Session>> {
        let scope = scope.to_owned();
        self.call(move |c, p| {
            let mut st = c.prepare(&q(
                p,
                &format!(
                    "SELECT {SESSION_COLS} FROM {{p}}session WHERE scope = ?1 ORDER BY created_at, id"
                ),
            ))?;
            let rows = st.query_map([scope], session_row)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    async fn set_provider_ref(&self, id: &SessionId, r: Option<&str>) -> Result<()> {
        let (id, r) = (id.to_string(), r.map(str::to_owned));
        self.call(move |c, p| update_session(c, p, &id, "provider_session_ref", r))
            .await
    }

    async fn set_status(&self, id: &SessionId, status: SessionStatus) -> Result<()> {
        let id = id.to_string();
        self.call(move |c, p| update_session(c, p, &id, "status", status.as_str()))
            .await
    }

    async fn patch_config(&self, id: &SessionId, patch: &Value) -> Result<()> {
        let (id, patch) = (id.to_string(), patch.clone());
        self.call(move |c, p| {
            let mut s = get_session(c, p, &id)?
                .ok_or_else(|| StoreError::NotFound("session", id.clone()))?;
            merge_patch(&mut s.config, &patch);
            update_session(c, p, &id, "config_json", s.config)
        })
        .await
    }

    async fn append_message(&self, session: &SessionId, m: NewMessage) -> Result<Message> {
        let m = new_message(session, m);
        self.call(move |c, p| {
            update_session(c, p, &m.origin_session_id, "updated_at", now_ms())?;
            c.execute(
                &q(
                    p,
                    "INSERT INTO {p}message (id, origin_session_id, role, model_id, provider,
                     stream_status, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                ),
                params![
                    m.id.as_str(),
                    m.origin_session_id.as_str(),
                    m.role.as_str(),
                    m.model,
                    m.provider,
                    m.stream_status.as_str(),
                    m.created_at
                ],
            )?;
            c.execute(
                &q(
                    p,
                    "INSERT INTO {p}session_message (session_id, message_id, idx)
                     SELECT ?1, ?2, COALESCE(MAX(idx) + 1, 0)
                     FROM {p}session_message WHERE session_id = ?1",
                ),
                [m.origin_session_id.as_str(), m.id.as_str()],
            )?;
            for b in &m.content {
                insert_block(c, p, &m.id, b)?;
            }
            Ok(m)
        })
        .await
    }

    async fn append_block(&self, message: &MessageId, b: ContentBlock) -> Result<()> {
        let (message, b) = (message.to_string(), stamp(b, now_ms()));
        self.call(move |c, p| {
            let exists = c
                .query_row(
                    &q(p, "SELECT 1 FROM {p}message WHERE id = ?1"),
                    [&message],
                    |_| Ok(()),
                )
                .optional()?;
            if exists.is_none() {
                return Err(StoreError::NotFound("message", message));
            }
            insert_block(c, p, &message, &b)
        })
        .await
    }

    async fn update_block(&self, message: &MessageId, b: ContentBlock) -> Result<()> {
        let message = message.to_string();
        self.call(move |c, p| {
            let n = c.execute(
                &q(
                    p,
                    "UPDATE {p}message_content SET type = ?3, content_json = ?4
                     WHERE message_id = ?1 AND id = ?2",
                ),
                params![message, b.id, b.r#type, b.content_json],
            )?;
            if n == 0 {
                return Err(StoreError::NotFound("block", b.id));
            }
            Ok(())
        })
        .await
    }

    async fn complete_message(&self, message: &MessageId, done: Completion) -> Result<()> {
        let message = message.to_string();
        self.call(move |c, p| {
            let n = c.execute(
                &q(
                    p,
                    "UPDATE {p}message SET stream_status = ?2, input_tokens = ?3,
                     output_tokens = ?4, cache_creation_tokens = ?5, cache_read_tokens = ?6,
                     context_window = ?7, completed_at = ?8, total_input_tokens = ?9,
                     total_output_tokens = ?10, total_cache_creation_tokens = ?11,
                     total_cache_read_tokens = ?12, duration_ms = ?13 WHERE id = ?1",
                ),
                params![
                    message,
                    done.status.as_str(),
                    done.usage.input_tokens,
                    done.usage.output_tokens,
                    done.usage.cache_creation_tokens,
                    done.usage.cache_read_tokens,
                    done.usage.context_window,
                    now_ms(),
                    done.total.input_tokens,
                    done.total.output_tokens,
                    done.total.cache_creation_tokens,
                    done.total.cache_read_tokens,
                    done.duration_ms
                ],
            )?;
            if n == 0 {
                return Err(StoreError::NotFound("message", message));
            }
            Ok(())
        })
        .await
    }

    async fn transcript(&self, session: &SessionId) -> Result<Vec<Message>> {
        let session = session.to_string();
        self.call(move |c, p| {
            if get_session(c, p, &session)?.is_none() {
                return Err(StoreError::NotFound("session", session));
            }
            let mut st = c.prepare(&q(
                p,
                "SELECT m.id, m.origin_session_id, m.role, m.model_id, m.provider,
                        m.stream_status, m.input_tokens, m.output_tokens,
                        m.cache_creation_tokens, m.cache_read_tokens, m.context_window,
                        m.created_at, m.completed_at, m.total_input_tokens,
                        m.total_output_tokens, m.total_cache_creation_tokens,
                        m.total_cache_read_tokens, m.duration_ms
                 FROM {p}session_message sm JOIN {p}message m ON m.id = sm.message_id
                 WHERE sm.session_id = ?1 ORDER BY sm.idx",
            ))?;
            let mut msgs = st
                .query_map([&session], message_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut st = c.prepare(&q(
                p,
                "SELECT c.message_id, c.id, c.type, c.content_json, c.created_at
                 FROM {p}session_message sm JOIN {p}message_content c ON c.message_id = sm.message_id
                 WHERE sm.session_id = ?1 ORDER BY sm.idx, c.idx",
            ))?;
            let blocks = st.query_map([&session], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    ContentBlock {
                        id: r.get(1)?,
                        r#type: r.get(2)?,
                        content_json: r.get(3)?,
                        created_at: r.get(4)?,
                    },
                ))
            })?;
            let mut i = 0;
            for row in blocks {
                let (mid, b) = row?;
                while msgs[i].id.as_str() != mid {
                    i += 1;
                }
                msgs[i].content.push(b);
            }
            Ok(msgs)
        })
        .await
    }

    async fn truncate_after(&self, session: &SessionId, message: &MessageId) -> Result<()> {
        let (session, message) = (session.to_string(), message.to_string());
        self.call(move |c, p| {
            let at = message_idx(c, p, &session, &message)?;
            c.execute(
                &q(
                    p,
                    "DELETE FROM {p}session_message WHERE session_id = ?1 AND idx > ?2",
                ),
                params![session, at],
            )?;
            Ok(())
        })
        .await
    }

    async fn remove_messages(&self, session: &SessionId, messages: &[MessageId]) -> Result<()> {
        let (session, messages) = (session.to_string(), messages.to_vec());
        self.call(move |c, p| {
            if get_session(c, p, &session)?.is_none() {
                return Err(StoreError::NotFound("session", session));
            }
            let mut st = c.prepare(&q(
                p,
                "DELETE FROM {p}session_message WHERE session_id = ?1 AND message_id = ?2",
            ))?;
            for m in &messages {
                st.execute([session.as_str(), m.as_str()])?;
            }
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
        self.call(move |c, p| {
            let at = message_idx(c, p, &session, &at_message)?;
            insert_session(c, p, &s)?;
            c.execute(
                &q(
                    p,
                    "INSERT INTO {p}session_message (session_id, message_id, idx)
                     SELECT ?1, message_id, idx FROM {p}session_message
                     WHERE session_id = ?2 AND idx <= ?3",
                ),
                params![s.id.as_str(), session, at],
            )?;
            Ok(s)
        })
        .await
    }

    async fn delete_session(&self, id: &SessionId) -> Result<()> {
        let id = id.to_string();
        self.call(move |c, p| {
            c.execute(
                &q(p, "DELETE FROM {p}session_message WHERE session_id = ?1"),
                [&id],
            )?;
            c.execute(&q(p, "DELETE FROM {p}session WHERE id = ?1"), [&id])?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Arc<Mutex<Connection>> {
        Arc::new(Mutex::new(Connection::open_in_memory().unwrap()))
    }

    #[tokio::test]
    async fn conformance() {
        let store = SqliteStore::open(conn(), "").await.unwrap();
        crate::conformance::run(&store).await;
    }

    #[tokio::test]
    async fn conformance_with_prefix_and_foreign_keys() {
        let c = conn();
        c.lock()
            .unwrap()
            .execute_batch("PRAGMA foreign_keys = ON")
            .unwrap();
        let store = SqliteStore::open(c, "agent_").await.unwrap();
        crate::conformance::run(&store).await;
    }

    #[tokio::test]
    async fn migrations_run_once_and_shared_db_untouched() {
        let c = conn();
        c.lock()
            .unwrap()
            .execute_batch("CREATE TABLE session (app_col TEXT)")
            .unwrap();
        SqliteStore::open(c.clone(), "sdk_").await.unwrap();
        SqliteStore::open(c.clone(), "sdk_").await.unwrap();
        let g = c.lock().unwrap();
        let v: i64 = g
            .query_row("SELECT COUNT(*) FROM sdk_saddler_migration", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(v, MIGRATIONS.len() as i64);
        g.execute("INSERT INTO session (app_col) VALUES ('x')", [])
            .unwrap();
    }

    #[tokio::test]
    async fn rejects_unsafe_prefix() {
        assert!(matches!(
            SqliteStore::open(conn(), "x; DROP TABLE y; --").await,
            Err(StoreError::Invalid(_))
        ));
    }
}
