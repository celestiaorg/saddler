//! `Sessions` against a memory store and fake providers: resume, provider
//! switches, App history, fork, rewind, compaction, retries, native fork and
//! images.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use saddler_core::attach::marker;
use saddler_core::event::COMPACT_DONE;
use saddler_core::testing::ScriptedProvider;
use saddler_core::{
    AgentEvent, Availability, ContentBlock, EventSink, HistoryMode, McpTransports, MessageId,
    ModelChoice, PermissionRoute, Provider, ProviderCaps, ProviderError, ProviderStatus,
    ReadOnlySupport, Role, SessionId, SteerSupport, StreamStatus, ToolStep, ToolTransport,
    TurnContext, TurnRequest, TurnResult, UserImage,
};
use saddler_session::preamble::PREAMBLE_LEAD;
use saddler_session::{Sessions, TurnInput};
use saddler_store::memory::MemoryStore;
use saddler_store::{NewMessage, NewSession, SessionStore};
use tokio_util::sync::CancellationToken;

const CAPS: ProviderCaps = ProviderCaps {
    permission: PermissionRoute::None,
    steer: SteerSupport::None,
    history: HistoryMode::Native,
    tool_transport: ToolTransport::Mcp,
    native_fork: false,
    images: true,
    can_disable_tools: false,
    max_turns: false,
    partials: false,
    user_mcp: McpTransports {
        http: false,
        stdio: false,
    },
    structured_output: false,
    read_only: ReadOnlySupport::None,
    mcp_call_hold: None,
    ..ProviderCaps::BASELINE
};

/// A provider identity with handles: a resumed turn keeps its handle, any
/// other turn (fresh or native fork) mints `<id>-<n>`. It accepts every
/// handle unless `dead`, so only ownership keeps a foreign handle out. The
/// turn itself replays through `ScriptedProvider`.
struct Fake {
    id: &'static str,
    caps: ProviderCaps,
    n: AtomicUsize,
    fail: AtomicBool,
    dead: AtomicBool,
    seen: Mutex<Vec<(TurnRequest, bool)>>,
    roots: Mutex<Vec<Option<std::path::PathBuf>>>,
}

impl Fake {
    fn new(id: &'static str) -> Self {
        Self::with_caps(id, CAPS)
    }

    fn with_caps(id: &'static str, caps: ProviderCaps) -> Self {
        Self {
            id,
            caps,
            n: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            seen: Mutex::default(),
            roots: Mutex::default(),
        }
    }

    fn last(&self) -> TurnRequest {
        self.seen.lock().unwrap().last().unwrap().0.clone()
    }

    fn last_had_history(&self) -> bool {
        self.seen.lock().unwrap().last().unwrap().1
    }
}

#[async_trait::async_trait]
impl Provider for Fake {
    fn id(&self) -> &str {
        self.id
    }
    fn label(&self) -> &str {
        self.id
    }
    fn caps(&self) -> &ProviderCaps {
        &self.caps
    }
    fn availability(&self) -> Availability {
        Availability::Ready
    }
    async fn status(&self) -> ProviderStatus {
        ProviderStatus::default()
    }
    async fn models(&self) -> Result<Vec<ModelChoice>, ProviderError> {
        Ok(Vec::new())
    }
    fn resume_handle_fits(&self, _handle: &str) -> bool {
        !self.dead.load(Ordering::SeqCst)
    }

    async fn run_turn(
        &self,
        req: TurnRequest,
        cx: TurnContext,
    ) -> Result<TurnResult, ProviderError> {
        self.seen
            .lock()
            .unwrap()
            .push((req.clone(), cx.history.is_some()));
        self.roots
            .lock()
            .unwrap()
            .push(cx.history.as_ref().and_then(|h| h.image_root()));
        if self.fail.load(Ordering::SeqCst) {
            return Err(ProviderError::failed("boom"));
        }
        let handle = if req.resume_session.is_empty() || req.fork_session {
            format!("{}-{}", self.id, self.n.fetch_add(1, Ordering::SeqCst) + 1)
        } else {
            req.resume_session.clone()
        };
        let asked = if req.display_text.is_empty() {
            &req.prompt
        } else {
            &req.display_text
        };
        ScriptedProvider::from_events(vec![
            AgentEvent::Init {
                session_id: handle.clone(),
                model: String::new(),
                mcp_servers: Vec::new(),
            },
            AgentEvent::Text {
                text: format!("{} answered {asked}", self.id),
                uuid: String::new(),
                parent: String::new(),
            },
            AgentEvent::TurnEnd(TurnResult {
                session_id: handle,
                subtype: "success".into(),
                ..Default::default()
            }),
        ])
        .run_turn(req, cx)
        .await
    }
}

struct Fx {
    store: Arc<dyn SessionStore>,
    sessions: Sessions,
}

impl Fx {
    fn new() -> Self {
        let store: Arc<dyn SessionStore> = Arc::new(MemoryStore::new());
        Self {
            sessions: Sessions::new(store.clone()).with_image_root("/data"),
            store,
        }
    }

    async fn session(&self) -> SessionId {
        self.store
            .create_session(NewSession::default())
            .await
            .unwrap()
            .id
    }

    async fn send(
        &self,
        session: &SessionId,
        p: &Fake,
        req: TurnRequest,
    ) -> Result<TurnResult, ProviderError> {
        let cx = TurnContext::new(CancellationToken::new(), Arc::new(|_ev: AgentEvent| {}));
        self.sessions.run_turn(session, p, req, cx).await
    }

    async fn turn(&self, session: &SessionId, p: &Fake, prompt: &str) -> TurnRequest {
        self.send(session, p, ask(prompt)).await.unwrap();
        p.last()
    }

    async fn ids(&self, session: &SessionId) -> Vec<MessageId> {
        self.store
            .transcript(session)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect()
    }

    async fn handle(&self, session: &SessionId) -> Option<String> {
        self.store
            .get_session(session)
            .await
            .unwrap()
            .unwrap()
            .provider_ref
    }
}

fn ask(prompt: &str) -> TurnRequest {
    TurnRequest {
        prompt: prompt.into(),
        ..Default::default()
    }
}

fn injected(r: &TurnRequest) -> bool {
    r.prompt.starts_with(PREAMBLE_LEAD)
}

#[tokio::test]
async fn resumes_on_the_same_provider() {
    let fx = Fx::new();
    let s = fx.session().await;
    let a = Fake::new("a");
    let first = fx.turn(&s, &a, "hello").await;
    assert_eq!(first.resume_session, "");
    assert_eq!(first.prompt, "hello");
    assert!(!first.prompt_on_stdin);
    assert_eq!(fx.handle(&s).await.as_deref(), Some("a-1"));
    let second = fx.turn(&s, &a, "again").await;
    assert_eq!(second.resume_session, "a-1");
    assert_eq!(second.prompt, "again");
    assert_eq!(second.session_id, s);
    let t = fx.store.transcript(&s).await.unwrap();
    assert_eq!(t.len(), 4);
    assert_eq!(second.user_message_id, t[2].id);
    assert_eq!(t[3].content[0].as_text().unwrap().text, "a answered again");
}

#[tokio::test]
async fn a_resume_carries_the_injected_prompt_as_its_fallback() {
    let fx = Fx::new();
    let s = fx.session().await;
    let (a, b) = (Fake::new("a"), Fake::new("b"));
    let first = fx.turn(&s, &a, "my name is Ada").await;
    assert_eq!(first.resume_fallback_prompt, "", "nothing to carry yet");

    let resumed = fx.turn(&s, &a, "what's my name?").await;
    assert_eq!(resumed.resume_session, "a-1");
    assert_eq!(resumed.prompt, "what's my name?");
    assert!(!resumed.prompt_on_stdin && resumed.display_text.is_empty());
    let fb = &resumed.resume_fallback_prompt;
    assert!(fb.starts_with(PREAMBLE_LEAD), "{fb}");
    assert!(fb.contains("<text>a answered my name is Ada</text>"));
    assert!(fb.ends_with("</transcript>\n\nwhat's my name?"), "{fb}");

    let on_b = fx.turn(&s, &b, "and now?").await;
    assert!(injected(&on_b));
    assert_eq!(on_b.resume_fallback_prompt, "", "inject sends it already");
}

#[tokio::test]
async fn a_switch_injects_the_transcript_and_back_again() {
    let fx = Fx::new();
    let s = fx.session().await;
    let (a, b) = (Fake::new("a"), Fake::new("b"));
    fx.turn(&s, &a, "my name is Ada").await;

    let on_b = fx.turn(&s, &b, "what's my name?").await;
    assert_eq!(on_b.resume_session, "", "a's handle is not b's");
    assert!(injected(&on_b) && on_b.prompt_on_stdin, "{}", on_b.prompt);
    assert!(on_b.prompt.contains("<text>my name is Ada</text>"));
    assert!(
        on_b.prompt
            .contains("<text>a answered my name is Ada</text>")
    );
    assert!(on_b.prompt.ends_with("</transcript>\n\nwhat's my name?"));
    assert_eq!(on_b.display_text, "what's my name?");
    let t = fx.store.transcript(&s).await.unwrap();
    let row = t[2].content[0].as_text().unwrap();
    assert_eq!(
        row.text, "what's my name?",
        "the stored row has no preamble"
    );
    assert_eq!(t[2].provider, "b");
    assert_eq!(fx.handle(&s).await.as_deref(), Some("b-1"));

    let again = fx.turn(&s, &b, "and now?").await;
    assert_eq!(again.resume_session, "b-1");
    assert!(!injected(&again));

    let back = fx.turn(&s, &a, "back on a").await;
    assert_eq!(back.resume_session, "", "b owns the stored handle");
    assert!(injected(&back));
    assert!(back.prompt.contains("b answered and now?"));
    assert_eq!(back.prompt.matches(PREAMBLE_LEAD).count(), 1);
    assert_eq!(fx.handle(&s).await.as_deref(), Some("a-2"));
    assert_eq!(fx.turn(&s, &a, "still a").await.resume_session, "a-2");
}

#[tokio::test]
async fn switching_back_reuses_a_handle_only_while_it_fits() {
    let fx = Fx::new();
    let s = fx.session().await;
    let (a, b) = (Fake::new("a"), Fake::new("b"));
    fx.turn(&s, &a, "one").await;
    b.fail.store(true, Ordering::SeqCst);
    assert!(fx.send(&s, &b, ask("two")).await.is_err());
    assert!(injected(&b.last()));
    assert_eq!(fx.handle(&s).await.as_deref(), Some("a-1"));

    let back = fx.turn(&s, &a, "three").await;
    assert_eq!(back.resume_session, "a-1", "b never replaced a's handle");
    assert!(!injected(&back));

    a.dead.store(true, Ordering::SeqCst);
    let stale = fx.turn(&s, &a, "four").await;
    assert_eq!(stale.resume_session, "");
    assert!(injected(&stale) && stale.prompt.contains("a answered three"));
}

#[tokio::test]
async fn app_history_providers_get_no_preamble() {
    let fx = Fx::new();
    let s = fx.session().await;
    let a = Fake::new("a");
    let c = Fake::with_caps(
        "c",
        ProviderCaps {
            history: HistoryMode::App,
            ..CAPS
        },
    );
    fx.turn(&s, &a, "one").await;
    let req = fx.turn(&s, &c, "two").await;
    assert_eq!(req.prompt, "two");
    assert!(!req.prompt_on_stdin);
    assert_eq!(req.resume_session, "");
    assert!(c.last_had_history());
    assert_eq!(
        c.roots.lock().unwrap().last().cloned().flatten(),
        Some("/data".into()),
        "the image root reaches app-history providers"
    );
    assert!(!a.last_had_history());
    assert_eq!(req.user_message_id, fx.ids(&s).await[2]);
}

#[tokio::test]
async fn a_fork_injects_up_to_the_fork_point_and_the_parent_resumes() {
    let fx = Fx::new();
    let s = fx.session().await;
    let a = Fake::new("a");
    fx.turn(&s, &a, "one").await;
    fx.turn(&s, &a, "two").await;
    let at = fx.ids(&s).await[1].clone();
    let fork = fx.sessions.fork(&s, &at).await.unwrap();
    assert_eq!(fork.provider_ref, None);
    assert_eq!(fork.parent_session_id.as_deref(), Some(s.as_str()));

    let child = fx.turn(&fork.id, &a, "three").await;
    assert_eq!(child.resume_session, "");
    assert!(injected(&child));
    assert!(child.prompt.contains("a answered one"));
    assert!(!child.prompt.contains("two"), "{}", child.prompt);
    assert_eq!(fx.ids(&fork.id).await.len(), 4);

    let parent = fx.turn(&s, &a, "four").await;
    assert_eq!(parent.resume_session, "a-1");
    assert!(!injected(&parent));
    assert_eq!(fx.ids(&s).await.len(), 6);
}

#[tokio::test]
async fn a_rewind_injects_the_rest() {
    let fx = Fx::new();
    let s = fx.session().await;
    let a = Fake::new("a");
    fx.turn(&s, &a, "one").await;
    fx.turn(&s, &a, "two").await;
    let to = fx.ids(&s).await[1].clone();
    fx.sessions.rewind(&s, &to).await.unwrap();
    assert_eq!(fx.ids(&s).await.len(), 2);
    assert_eq!(fx.handle(&s).await, None);

    let next = fx.turn(&s, &a, "redo").await;
    assert_eq!(next.resume_session, "");
    assert!(injected(&next) && next.prompt.contains("a answered one"));
    assert!(!next.prompt.contains("two"));
    assert_eq!(fx.turn(&s, &a, "after").await.resume_session, "a-2");
}

#[tokio::test]
async fn history_after_id_starts_fresh() {
    let fx = Fx::new();
    let s = fx.session().await;
    let a = Fake::new("a");
    fx.turn(&s, &a, "one").await;
    let cut = fx.ids(&s).await[1].clone();
    let after = |prompt: &str| TurnRequest {
        history_after_id: cut.clone(),
        ..ask(prompt)
    };

    fx.sessions.invalidate_handle(&s).await.unwrap();
    fx.send(&s, &a, after("two")).await.unwrap();
    assert_eq!(a.last().prompt, "two", "nothing left to replay");
    assert_eq!(a.last().resume_session, "");

    fx.send(&s, &a, after("three")).await.unwrap();
    let resumed = a.last();
    assert_eq!(resumed.resume_session, "a-2", "the new handle resumes");
    let fb = &resumed.resume_fallback_prompt;
    assert!(
        fb.contains("a answered two") && !fb.contains("answered one"),
        "{fb}"
    );

    fx.sessions.invalidate_handle(&s).await.unwrap();
    let first = fx.ids(&s).await[0].clone();
    let retry = TurnInput::Retry(first);
    let turn = fx.sessions.prepare(&s, &a, retry, after("one")).await;
    assert_eq!(turn.unwrap().req.prompt, "one", "the cut is past the retry");
}

#[tokio::test]
async fn the_preamble_starts_at_the_compaction_watermark() {
    let fx = Fx::new();
    let s = fx.session().await;
    let rows = [
        (Role::User, vec![ContentBlock::text("ancient prompt")]),
        (
            Role::Assistant,
            vec![
                ContentBlock::text("done with the old file"),
                ContentBlock::compact(COMPACT_DONE, "auto", "a short brief", 800_000),
            ],
        ),
        (Role::User, vec![ContentBlock::text("keep going")]),
        (Role::Assistant, vec![ContentBlock::text("tail reply")]),
    ];
    for (role, content) in rows {
        fx.store
            .append_message(
                &s,
                NewMessage {
                    role,
                    stream_status: StreamStatus::Complete,
                    content,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
    let req = fx.turn(&s, &Fake::new("b"), "next").await;
    let p = &req.prompt;
    assert!(p.contains("a short brief") && p.contains("keep going") && p.contains("tail reply"));
    assert!(!p.contains("ancient prompt") && !p.contains("done with the old file"));
}

#[tokio::test]
async fn a_retry_does_not_inject_twice() {
    let fx = Fx::new();
    let s = fx.session().await;
    let a = Fake::new("a");
    fx.turn(&s, &a, "one").await;
    fx.turn(&s, &a, "two").await;
    let fork = fx
        .sessions
        .fork(&s, &fx.ids(&s).await[1].clone())
        .await
        .unwrap();

    a.fail.store(true, Ordering::SeqCst);
    let req = TurnRequest {
        user_message_id: "u1".into(),
        ..ask("three")
    };
    assert!(fx.send(&fork.id, &a, req.clone()).await.is_err());
    assert!(injected(&a.last()));
    a.fail.store(false, Ordering::SeqCst);
    fx.send(&fork.id, &a, req).await.unwrap();
    let retry = a.last();
    assert_eq!(retry.prompt.matches(PREAMBLE_LEAD).count(), 1);
    assert!(
        !retry.prompt.contains("<text>three</text>"),
        "{}",
        retry.prompt
    );
    let t = fx.store.transcript(&fork.id).await.unwrap();
    assert_eq!(t.len(), 4, "the retried row is reused, not duplicated");
    assert_eq!(t[2].id, "u1");
    assert_eq!(t[3].role, Role::Assistant);
    assert_eq!(t[3].stream_status, StreamStatus::Complete);

    let other = fx
        .sessions
        .fork(&s, &fx.ids(&s).await[1].clone())
        .await
        .unwrap();
    let wired = fx.turn(&other.id, &a, &retry.prompt).await;
    assert_eq!(wired.prompt, retry.prompt, "a wire is not wrapped again");
    assert!(wired.prompt_on_stdin);
}

#[tokio::test]
async fn a_tip_fork_uses_the_native_fork() {
    let fx = Fx::new();
    let s = fx.session().await;
    let caps = ProviderCaps {
        native_fork: true,
        ..CAPS
    };
    let a = Fake::with_caps("a", caps);
    fx.turn(&s, &a, "one").await;
    let tip = fx.ids(&s).await[1].clone();
    let fork = fx.sessions.fork(&s, &tip).await.unwrap();
    assert_eq!(fork.provider_ref.as_deref(), Some("a-1"));

    let child = fx.turn(&fork.id, &a, "two").await;
    assert_eq!(child.resume_session, "a-1");
    assert!(child.fork_session && !injected(&child));
    assert_eq!(fx.handle(&fork.id).await.as_deref(), Some("a-2"));
    let next = fx.turn(&fork.id, &a, "three").await;
    assert_eq!(
        (next.resume_session.as_str(), next.fork_session),
        ("a-2", false)
    );
    let parent = fx.turn(&s, &a, "four").await;
    assert_eq!(
        (parent.resume_session.as_str(), parent.fork_session),
        ("a-1", false)
    );

    // The parent moved on since this fork: its handle now holds more.
    let tip = fx.ids(&s).await[3].clone();
    let late = fx.sessions.fork(&s, &tip).await.unwrap();
    fx.turn(&s, &a, "five").await;
    let req = fx.turn(&late.id, &a, "six").await;
    assert!(req.resume_session.is_empty() && !req.fork_session && injected(&req));
    assert!(req.prompt.contains("four") && !req.prompt.contains("five"));

    // A provider without native fork injects.
    let tip = fx.ids(&s).await[5].clone();
    let plain = fx.sessions.fork(&s, &tip).await.unwrap();
    let no_fork = Fake::new("a");
    let req = fx.turn(&plain.id, &no_fork, "seven").await;
    assert!(req.resume_session.is_empty() && !req.fork_session && injected(&req));
}

#[tokio::test]
async fn images_are_stored_and_referenced_after_a_switch() {
    let fx = Fx::new();
    let s = fx.session().await;
    let (a, b) = (Fake::new("a"), Fake::new("b"));
    let req = TurnRequest {
        images: vec![UserImage {
            id: "img1".into(),
            name: "shot.png".into(),
            mime: "image/png".into(),
            data: "iVBORw0KGgo=".into(),
            path: "att/img1.png".into(),
        }],
        ..ask(&format!("what's wrong here {}", marker("img1")))
    };
    fx.send(&s, &a, req).await.unwrap();
    let row = &fx.store.transcript(&s).await.unwrap()[0];
    let img = row.content.iter().find_map(ContentBlock::as_image).unwrap();
    assert_eq!(
        (img.id.as_str(), img.path.as_str()),
        ("img1", "att/img1.png")
    );

    let on_b = fx.turn(&s, &b, "and now?").await;
    assert!(
        on_b.prompt
            .contains(r#"<image name="shot.png" mime="image/png" path="/data/att/img1.png"/>"#),
        "{}",
        on_b.prompt
    );
    assert!(on_b.images.is_empty() && !on_b.prompt.contains("iVBORw0KGgo="));
}

/// Arguments a provider only reported with the result reach the next
/// provider, both as recorded now and as stored on the result before.
#[tokio::test]
async fn late_tool_arguments_survive_a_switch() {
    use saddler_core::message::{BLOCK_TOOL_RESULT, ToolResultPayload};
    let fx = Fx::new();
    let s = fx.session().await;
    let rec = saddler_store::Recorder::new(fx.store.clone(), &s, "codex", "m");
    rec.emit(AgentEvent::Step(ToolStep {
        id: "c1".into(),
        name: "mcp__host__find".into(),
        ..Default::default()
    }));
    rec.emit(AgentEvent::ToolInput {
        id: "c1".into(),
        input: r#"{"q":"new"}"#.into(),
    });
    rec.finish().await.unwrap();
    let old = ContentBlock::from_payload(
        BLOCK_TOOL_RESULT,
        &ToolResultPayload {
            tool_use_id: "t2".into(),
            result: "ok".into(),
            input: r#"{"q":"old"}"#.into(),
            ..Default::default()
        },
    );
    for (role, block) in [
        (
            Role::Assistant,
            ContentBlock::tool_use("t2", "c2", "mcp__host__find", "{}"),
        ),
        (Role::User, old),
    ] {
        let row = NewMessage {
            role,
            content: vec![block],
            ..Default::default()
        };
        fx.store.append_message(&s, row).await.unwrap();
    }
    let sent = fx.turn(&s, &Fake::new("b"), "go").await;
    assert!(injected(&sent));
    for arg in [r#"{"q":"new"}"#, r#"{"q":"old"}"#] {
        assert!(sent.prompt.contains(arg), "{}", sent.prompt);
    }
}

/// `Continue` changes no row and leaves the original user message in the
/// history; a retry of an unknown message touches nothing.
#[tokio::test]
async fn continue_keeps_every_row() {
    let fx = Fx::new();
    let s = fx.session().await;
    fx.turn(&s, &Fake::new("a"), "original ask").await;
    let before = fx.ids(&s).await;

    let b = Fake::new("b");
    let turn = fx
        .sessions
        .prepare(&s, &b, TurnInput::Continue, ask("go on"))
        .await
        .unwrap();
    assert!(turn.req.user_message_id.is_empty());
    assert!(turn.req.prompt.contains("original ask"));
    assert!(turn.req.prompt.ends_with("go on"));
    assert!(turn.history.is_none(), "a native provider keeps its own");
    let retry = TurnInput::Retry("nope".into());
    assert!(fx.sessions.prepare(&s, &b, retry, ask("x")).await.is_err());
    assert_eq!(fx.ids(&s).await, before);

    let result = TurnResult {
        session_id: "b-9".into(),
        ..Default::default()
    };
    fx.sessions.complete(&turn, &result).await.unwrap();
    assert_eq!(fx.turn(&s, &b, "next").await.resume_session, "b-9");
}

/// A chat from before the app used `Sessions` resumes on the provider that
/// ran it, whatever the session's own `provider` says by now.
#[tokio::test]
async fn an_adopted_handle_resumes_until_invalidated() {
    let fx = Fx::new();
    let new = NewSession {
        provider: "selected-since".into(),
        ..Default::default()
    };
    let s = fx.store.create_session(new).await.unwrap().id;
    let row = NewMessage {
        role: Role::User,
        content: vec![ContentBlock::text("old chat")],
        ..Default::default()
    };
    fx.store.append_message(&s, row).await.unwrap();
    fx.sessions.adopt_handle(&s, "a", "a-old").await.unwrap();
    let a = Fake::new("a");
    let sent = fx.turn(&s, &a, "hi").await;
    assert_eq!(
        (sent.resume_session.as_str(), injected(&sent)),
        ("a-old", false)
    );

    fx.sessions.invalidate_handle(&s).await.unwrap();
    let sent = fx.turn(&s, &a, "hi").await;
    assert_eq!((sent.resume_session.as_str(), injected(&sent)), ("", true));
    assert!(sent.prompt.contains("old chat"));
}
