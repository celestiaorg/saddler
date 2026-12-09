//! saddler-session: conversations that outlive a provider session.
//!
//! [`Sessions`] runs turns against a [`SessionStore`] session and decides,
//! per turn, how the provider gets the conversation so far:
//!
//! - **Resume** when the session's `provider_ref` belongs to this provider
//!   (it produced the handle and [`Provider::resume_handle_fits`]). The
//!   turn also carries the injected prompt as
//!   [`TurnRequest::resume_fallback_prompt`], for when the harness no
//!   longer knows the session and starts a fresh one.
//! - **Inject** when a [`HistoryMode::Native`] provider has no usable handle:
//!   the first turn after a provider switch, a [`Sessions::fork`] or a
//!   [`Sessions::rewind`]. The stored transcript goes in front of the prompt
//!   as a [`preamble`] (on stdin), and the provider's new handle is kept
//!   from then on.
//! - **App history**: [`HistoryMode::App`] providers get
//!   [`StoreHistory`] as `cx.history` and rebuild their input from the
//!   transcript themselves.
//!
//! Switching providers needs no call: run the next turn with another
//! provider. Every turn writes the user row and records events through a
//! [`saddler_store::Recorder`].
//!
//! ```
//! use std::sync::Arc;
//!
//! use saddler_core::testing::ScriptedProvider;
//! use saddler_core::{AgentEvent, TurnContext, TurnRequest, TurnResult};
//! use saddler_session::Sessions;
//! use saddler_store::memory::MemoryStore;
//! use saddler_store::{NewSession, SessionStore};
//! use tokio_util::sync::CancellationToken;
//!
//! fn reply(text: &str, handle: &str) -> ScriptedProvider {
//!     ScriptedProvider::from_events(vec![
//!         AgentEvent::Text { text: text.into(), uuid: String::new(), parent: String::new() },
//!         AgentEvent::TurnEnd(TurnResult { session_id: handle.into(), ..Default::default() }),
//!     ])
//! }
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let store: Arc<dyn SessionStore> = Arc::new(MemoryStore::new());
//! let sessions = Sessions::new(store.clone());
//! let session = store.create_session(NewSession::default()).await?.id;
//! let ask = |prompt: &str| {
//!     let req = TurnRequest { prompt: prompt.into(), ..Default::default() };
//!     let cx = TurnContext::new(CancellationToken::new(), Arc::new(|_ev: AgentEvent| {}));
//!     (req, cx)
//! };
//!
//! let agent = reply("Noted.", "thread-1");
//! for prompt in ["My name is Ada.", "I like tea."] {
//!     let (req, cx) = ask(prompt);
//!     sessions.run_turn(&session, &agent, req, cx).await?;
//! }
//!
//! // Fork after the first reply (message 1) and keep going there: the fork's
//! // first turn carries the transcript up to that point.
//! let fork = sessions.fork(&session, &store.transcript(&session).await?[1].id).await?;
//! let (req, cx) = ask("What's my name?");
//! sessions.run_turn(&fork.id, &reply("Ada.", "thread-2"), req, cx).await?;
//!
//! assert_eq!(store.transcript(&fork.id).await?.len(), 4);
//! assert_eq!(store.get_session(&fork.id).await?.unwrap().provider_ref.as_deref(), Some("thread-2"));
//! # Ok(())
//! # }
//! ```

pub mod preamble;
pub mod transcript;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use saddler_core::attach::user_content_blocks;
use saddler_core::{
    AgentEvent, EventSink, HistoryMode, Message, MessageId, Provider, ProviderError, Role,
    SessionId, StreamStatus, TurnContext, TurnRequest, TurnResult,
};
use saddler_store::{NewMessage, NewSession, Session, SessionStore, StoreError, StoreHistory};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::preamble::{PREAMBLE_LEAD, history_preamble};

/// The session `config` key holding this crate's state.
pub const CONFIG_KEY: &str = "saddler";

/// What [`Sessions`] keeps under [`CONFIG_KEY`].
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct State {
    /// The provider id that produced `provider_ref`; empty = the session's
    /// `provider`.
    provider: String,
    /// `provider_ref` is the parent's handle, to be forked natively on the
    /// next turn.
    fork: bool,
}

impl State {
    fn of(s: &Session) -> Self {
        s.config
            .get(CONFIG_KEY)
            .and_then(|v| Self::deserialize(v).ok())
            .unwrap_or_default()
    }

    fn owner<'a>(&'a self, s: &'a Session) -> &'a str {
        if self.provider.is_empty() {
            &s.provider
        } else {
            &self.provider
        }
    }
}

/// Runs turns on stored sessions, carrying the conversation across
/// providers, forks and rewinds. Run one turn per session at a time.
#[derive(Clone)]
pub struct Sessions {
    store: Arc<dyn SessionStore>,
    image_root: Option<PathBuf>,
}

impl Sessions {
    /// Sessions over `store`.
    pub fn new(store: Arc<dyn SessionStore>) -> Self {
        Self {
            store,
            image_root: None,
        }
    }

    /// The directory where the app keeps attachment bytes: relative paths in
    /// stored `image` blocks resolve under it, both in an injected
    /// transcript (so the agent can open the files; bytes are never re-sent)
    /// and in history rebuilt for app-history providers.
    #[must_use]
    pub fn with_image_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.image_root = Some(root.into());
        self
    }

    /// The store.
    pub fn store(&self) -> &Arc<dyn SessionStore> {
        &self.store
    }

    /// Runs one turn on `session_id`.
    ///
    /// Writes the user row (`prompt`, `display_text` and `images` through
    /// [`user_content_blocks`]) unless `req.user_message_id` names a message
    /// already in the session: then that row is reused, everything after it
    /// is dropped, and the turn is a retry of it. Sets `req.session_id`,
    /// `user_message_id`, `resume_session` and `fork_session`; when it
    /// injects, prepends the preamble to `prompt` and sets `prompt_on_stdin`
    /// (`display_text` defaults to the bare prompt). When it resumes, it sets
    /// `resume_fallback_prompt` to that same preamble + prompt, so a harness
    /// that lost the session still gets the conversation. Events go to `cx.sink`
    /// and the store. The new provider handle is stored as the session's
    /// `provider_ref`, owned by `provider`.
    ///
    /// # Errors
    ///
    /// The provider's [`ProviderError`]. Store failures (an unknown
    /// session, a failed write) come back as
    /// [`saddler_core::ErrorKind::Failed`], carrying the turn's result when
    /// it ran.
    pub async fn run_turn(
        &self,
        session_id: &SessionId,
        provider: &dyn Provider,
        mut req: TurnRequest,
        mut cx: TurnContext,
    ) -> Result<TurnResult, ProviderError> {
        let store = &self.store;
        let s = store
            .get_session(session_id)
            .await
            .map_err(store_err)?
            .ok_or_else(|| store_err(StoreError::NotFound("session", session_id.to_string())))?;
        let st = State::of(&s);
        let msgs = store.transcript(session_id).await.map_err(store_err)?;
        let prior = self.user_row(session_id, provider, &mut req, &msgs).await?;

        let held = s.provider_ref.clone().unwrap_or_default();
        let owned =
            !held.is_empty() && st.owner(&s) == provider.id() && provider.resume_handle_fits(&held);
        let native_fork =
            owned && st.fork && provider.caps().native_fork && self.parent_at_fork(&s).await;
        let resume = owned && (!st.fork || native_fork);
        req.session_id = session_id.clone();
        req.resume_session = if resume { held.clone() } else { String::new() };
        req.fork_session = native_fork;
        match provider.caps().history {
            HistoryMode::App => {
                if cx.history.is_none() {
                    let mut h = StoreHistory::new(store.clone());
                    if let Some(root) = &self.image_root {
                        h = h.with_image_root(root);
                    }
                    cx.history = Some(Arc::new(h));
                }
            }
            _ if !resume => self.inject(&mut req, prior),
            _ => req.resume_fallback_prompt = self.with_preamble(&req.prompt, prior),
        }

        let rec = Arc::new(saddler_store::Recorder::new(
            store.clone(),
            session_id,
            provider.id(),
            &req.model,
        ));
        let (tee, app) = (rec.clone(), cx.sink.clone());
        cx.sink = Arc::new(move |ev: AgentEvent| {
            tee.emit(ev.clone());
            app.emit(ev);
        });
        let out = provider.run_turn(req, cx).await;
        let recorded = match &out {
            Ok(_) => rec.finish().await,
            Err(_) => rec.finish_failed().await,
        };
        let r = match &out {
            Ok(r) => r,
            Err(e) => &e.partial,
        };
        let kept = self.keep_ref(session_id, provider, &held, r).await;
        match out {
            Ok(r) => match recorded.and(kept) {
                Ok(()) => Ok(r),
                Err(e) => Err(store_err(e).with_partial(r)),
            },
            Err(e) => Err(e),
        }
    }

    /// Writes (or, on a retry, reuses) the turn's user row; returns the
    /// messages before it.
    async fn user_row<'a>(
        &self,
        session_id: &SessionId,
        provider: &dyn Provider,
        req: &mut TurnRequest,
        msgs: &'a [Message],
    ) -> Result<&'a [Message], ProviderError> {
        let reuse = (!req.user_message_id.is_empty())
            .then(|| msgs.iter().position(|m| m.id == req.user_message_id))
            .flatten();
        if let Some(i) = reuse {
            if i + 1 < msgs.len() {
                self.store
                    .truncate_after(session_id, &msgs[i].id)
                    .await
                    .map_err(store_err)?;
            }
            return Ok(&msgs[..i]);
        }
        let row = self
            .store
            .append_message(
                session_id,
                NewMessage {
                    id: req.user_message_id.clone(),
                    role: Role::User,
                    provider: provider.id().to_owned(),
                    stream_status: StreamStatus::Complete,
                    content: user_content_blocks(&req.prompt, &req.display_text, &req.images),
                    ..Default::default()
                },
            )
            .await
            .map_err(store_err)?;
        req.user_message_id = row.id;
        Ok(msgs)
    }

    /// Prepends the preamble for `prior`. A prompt that already starts with
    /// one (a retry that re-sent the wire) is not wrapped again.
    fn inject(&self, req: &mut TurnRequest, prior: &[Message]) {
        if req.prompt.starts_with(PREAMBLE_LEAD) {
            req.prompt_on_stdin = true;
            return;
        }
        let wrapped = self.with_preamble(&req.prompt, prior);
        if wrapped.is_empty() {
            return;
        }
        if req.display_text.is_empty() {
            req.display_text = req.prompt.clone();
        }
        req.prompt = wrapped;
        req.prompt_on_stdin = true;
    }

    /// `prompt` behind the preamble for `prior`; empty when there is no
    /// preamble or `prompt` already carries one.
    fn with_preamble(&self, prompt: &str, prior: &[Message]) -> String {
        if prompt.starts_with(PREAMBLE_LEAD) {
            return String::new();
        }
        let root = self
            .image_root
            .as_deref()
            .map(Path::to_string_lossy)
            .unwrap_or_default();
        let preamble = history_preamble(prior, &root);
        if preamble.is_empty() {
            return String::new();
        }
        format!("{preamble}{prompt}")
    }

    /// Whether the fork's parent still ends at the fork point, so its
    /// handle forks the same conversation (a later parent turn may have
    /// grown the provider session).
    async fn parent_at_fork(&self, s: &Session) -> bool {
        let (Some(parent), Some(at)) = (&s.parent_session_id, &s.fork_message_id) else {
            return false;
        };
        self.store
            .transcript(parent)
            .await
            .ok()
            .and_then(|t| t.last().map(|m| &m.id == at))
            .unwrap_or(false)
    }

    /// Stores a new handle from the turn and marks `provider` as its owner.
    async fn keep_ref(
        &self,
        session_id: &SessionId,
        provider: &dyn Provider,
        held: &str,
        r: &TurnResult,
    ) -> saddler_store::Result<()> {
        let stored = self
            .store
            .get_session(session_id)
            .await?
            .and_then(|s| s.provider_ref)
            .unwrap_or_default();
        let latest = if r.session_id.is_empty() {
            stored.clone()
        } else {
            r.session_id.clone()
        };
        if latest.is_empty() || latest == held {
            return Ok(());
        }
        if latest != stored {
            self.store
                .set_provider_ref(session_id, Some(&latest))
                .await?;
        }
        self.store
            .patch_config(
                session_id,
                &json!({CONFIG_KEY: {"provider": provider.id(), "fork": null}}),
            )
            .await
    }

    /// A new session sharing `session_id`'s messages through `at_message`.
    /// Its next turn injects the shared transcript, except when the fork is
    /// at the latest message and the parent holds a handle: then a provider
    /// with [`saddler_core::ProviderCaps::native_fork`] that owns the handle
    /// forks its own session instead (as long as the parent has not moved
    /// on). App config fields are copied.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] for an unknown session or a message not in
    /// it, else the store's own failure.
    pub async fn fork(
        &self,
        session_id: &SessionId,
        at_message: &MessageId,
    ) -> saddler_store::Result<Session> {
        let parent = self
            .store
            .get_session(session_id)
            .await?
            .ok_or_else(|| StoreError::NotFound("session", session_id.to_string()))?;
        let st = State::of(&parent);
        let tip = self.store.transcript(session_id).await?.pop().map(|m| m.id);
        let handle = parent.provider_ref.clone().filter(|r| !r.is_empty());
        let native = handle.is_some() && !st.fork && tip.as_deref() == Some(at_message);
        let mut config = parent.config.clone();
        if let Value::Object(m) = &mut config {
            m.remove(CONFIG_KEY);
            if native {
                m.insert(
                    CONFIG_KEY.into(),
                    json!({"provider": st.owner(&parent), "fork": true}),
                );
            }
        }
        let mut child = self
            .store
            .fork(
                session_id,
                at_message,
                NewSession {
                    scope: parent.scope.clone(),
                    provider: parent.provider.clone(),
                    config,
                    ..Default::default()
                },
            )
            .await?;
        if native {
            self.store
                .set_provider_ref(&child.id, handle.as_deref())
                .await?;
            child.provider_ref = handle;
        }
        Ok(child)
    }

    /// Drops every message after `to_message` and the provider handle, so
    /// the next turn starts a fresh provider session from the remaining
    /// transcript.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] for an unknown session or a message not in
    /// it, else the store's own failure.
    pub async fn rewind(
        &self,
        session_id: &SessionId,
        to_message: &MessageId,
    ) -> saddler_store::Result<()> {
        self.store.truncate_after(session_id, to_message).await?;
        self.store.set_provider_ref(session_id, None).await?;
        self.store
            .patch_config(session_id, &json!({CONFIG_KEY: {"fork": null}}))
            .await
    }
}

fn store_err(e: StoreError) -> ProviderError {
    ProviderError::failed(format!("session store: {e}"))
}
