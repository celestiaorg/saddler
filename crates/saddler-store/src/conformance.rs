//! The behavior every [`SessionStore`] engine must have. Third-party engines
//! call [`run`] from their own tests on a fresh, empty store; it panics on
//! the first violation.

use saddler_core::{ContentBlock, Message, Role, SessionId, StreamStatus, TokenUsage};
use serde_json::json;

use crate::{Completion, NewMessage, NewSession, SessionStatus, SessionStore, StoreError};

/// Runs every check against `store`, which must start empty. Panics with
/// the failing rule.
pub async fn run(store: &dyn SessionStore) {
    sessions(store).await;
    append_and_order(store).await;
    complete_with_usage(store).await;
    truncate(store).await;
    remove(store).await;
    update_block(store).await;
    fork(store).await;
    provider_ref(store).await;
    delete(store).await;
    unknown_blocks(store).await;
}

fn session(scope: &str) -> NewSession {
    NewSession {
        scope: scope.into(),
        provider: "test".into(),
        ..Default::default()
    }
}

async fn say(store: &dyn SessionStore, session: &SessionId, role: Role, text: &str) -> Message {
    store
        .append_message(
            session,
            NewMessage {
                role,
                content: vec![ContentBlock::text(text)],
                ..Default::default()
            },
        )
        .await
        .expect("append_message")
}

fn texts(t: &[Message]) -> Vec<String> {
    t.iter()
        .map(|m| {
            m.content
                .iter()
                .filter_map(|b| b.as_text().map(|t| t.text))
                .collect::<Vec<_>>()
                .join("+")
        })
        .collect()
}

async fn texts_of(store: &dyn SessionStore, session: &SessionId) -> Vec<String> {
    texts(&store.transcript(session).await.expect("transcript"))
}

async fn sessions(store: &dyn SessionStore) {
    let a = store
        .create_session(NewSession {
            config: json!({"title": "a", "keep": {"x": 1, "y": 2}}),
            ..session("conf-sessions")
        })
        .await
        .expect("create_session");
    assert!(!a.id.is_empty(), "create_session mints an id");
    assert_eq!(a.status, SessionStatus::Idle);
    let b = store
        .create_session(NewSession {
            id: "conf-fixed-id".into(),
            ..session("conf-sessions")
        })
        .await
        .expect("create_session with id");
    assert_eq!(b.id, "conf-fixed-id");
    assert_eq!(b.config, json!({}), "null config is stored as {{}}");
    store
        .create_session(session("conf-other"))
        .await
        .expect("create_session");

    let listed: Vec<SessionId> = store
        .list_sessions("conf-sessions")
        .await
        .expect("list_sessions")
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(
        listed,
        [a.id.clone(), b.id.clone()],
        "list by scope, oldest first"
    );

    store
        .patch_config(
            &a.id,
            &json!({"title": null, "keep": {"y": 3}, "new": true}),
        )
        .await
        .expect("patch_config");
    store
        .set_status(&a.id, SessionStatus::Streaming)
        .await
        .expect("set_status");
    let got = store.get_session(&a.id).await.unwrap().expect("session");
    assert_eq!(got.config, json!({"keep": {"x": 1, "y": 3}, "new": true}));
    assert_eq!(got.status, SessionStatus::Streaming);
    assert!(got.updated_at >= a.updated_at);

    assert!(
        store
            .get_session(&"conf-missing".into())
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        store
            .set_status(&"conf-missing".into(), SessionStatus::Idle)
            .await,
        Err(StoreError::NotFound(..))
    ));
    assert!(matches!(
        store
            .append_message(&"conf-missing".into(), NewMessage::default())
            .await,
        Err(StoreError::NotFound(..))
    ));
}

async fn append_and_order(store: &dyn SessionStore) {
    let s = store.create_session(session("conf")).await.unwrap();
    let u = say(store, &s.id, Role::User, "hi").await;
    assert_eq!(u.origin_session_id, s.id);
    assert!(!u.content[0].id.is_empty(), "initial blocks get ids");

    let a = store
        .append_message(
            &s.id,
            NewMessage {
                id: "conf-msg-fixed".into(),
                role: Role::Assistant,
                model: "m1".into(),
                provider: "p1".into(),
                stream_status: StreamStatus::Streaming,
                created_at: 42,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(a.id, "conf-msg-fixed");
    for b in [
        ContentBlock::thinking("hmm", "sig", 0),
        ContentBlock::text("one"),
        ContentBlock::tool_use("int-1", "prov-1", "Bash", r#"{"command":"ls"}"#),
    ] {
        store.append_block(&a.id, b).await.expect("append_block");
    }
    say(store, &s.id, Role::User, "next").await;
    assert!(matches!(
        store
            .append_block(&"conf-missing".into(), ContentBlock::text("x"))
            .await,
        Err(StoreError::NotFound(..))
    ));

    let t = store.transcript(&s.id).await.unwrap();
    assert_eq!(
        t.iter().map(|m| m.role).collect::<Vec<_>>(),
        [Role::User, Role::Assistant, Role::User]
    );
    let m = &t[1];
    assert_eq!(
        (m.model.as_str(), m.provider.as_str(), m.created_at),
        ("m1", "p1", 42)
    );
    assert_eq!(m.stream_status, StreamStatus::Streaming);
    assert_eq!(
        m.content
            .iter()
            .map(|b| b.r#type.as_str())
            .collect::<Vec<_>>(),
        ["thinking", "text", "tool_use"]
    );
    let tu = m.content[2].as_tool_use().unwrap();
    assert_eq!(
        (tu.id.as_str(), tu.provider_tool_use_id.as_str()),
        ("int-1", "prov-1")
    );
    assert!(
        m.content
            .iter()
            .all(|b| !b.id.is_empty() && b.created_at > 0)
    );
    assert!(matches!(
        store.transcript(&"conf-missing".into()).await,
        Err(StoreError::NotFound(..))
    ));
}

async fn complete_with_usage(store: &dyn SessionStore) {
    let s = store.create_session(session("conf")).await.unwrap();
    let m = say(store, &s.id, Role::Assistant, "done").await;
    let usage = TokenUsage {
        input_tokens: 10,
        output_tokens: 20,
        cache_creation_tokens: 30,
        cache_read_tokens: 40,
        context_window: 200_000,
    };
    let total = TokenUsage {
        input_tokens: 100,
        output_tokens: 200,
        ..Default::default()
    };
    store
        .complete_message(
            &m.id,
            Completion {
                status: StreamStatus::Complete,
                usage: usage.clone(),
                total: total.clone(),
                duration_ms: 1234,
            },
        )
        .await
        .expect("complete_message");
    let t = store.transcript(&s.id).await.unwrap();
    assert_eq!(t[0].stream_status, StreamStatus::Complete);
    assert_eq!(t[0].usage, usage);
    assert_eq!(t[0].total, total);
    assert_eq!(t[0].duration_ms, 1234);
    assert!(t[0].completed_at > 0);
    assert!(matches!(
        store
            .complete_message(&"conf-missing".into(), Completion::default())
            .await,
        Err(StoreError::NotFound(..))
    ));
}

async fn truncate(store: &dyn SessionStore) {
    let s = store.create_session(session("conf")).await.unwrap();
    let a = say(store, &s.id, Role::User, "a").await;
    say(store, &s.id, Role::Assistant, "b").await;
    say(store, &s.id, Role::User, "c").await;
    store.truncate_after(&s.id, &a.id).await.expect("truncate");
    assert_eq!(texts_of(store, &s.id).await, ["a"]);
    say(store, &s.id, Role::Assistant, "d").await;
    assert_eq!(texts_of(store, &s.id).await, ["a", "d"], "appends follow");
    assert!(matches!(
        store.truncate_after(&s.id, &"conf-missing".into()).await,
        Err(StoreError::NotFound(..))
    ));
}

async fn remove(store: &dyn SessionStore) {
    let s = store.create_session(session("conf")).await.unwrap();
    let mut ids = Vec::new();
    for t in ["a", "b", "c", "d"] {
        ids.push(say(store, &s.id, Role::User, t).await.id);
    }
    let f = store.fork(&s.id, &ids[2], session("conf")).await.unwrap();
    store
        .remove_messages(
            &s.id,
            &[ids[0].clone(), ids[2].clone(), "conf-missing".into()],
        )
        .await
        .expect("remove_messages");
    assert_eq!(
        texts_of(store, &s.id).await,
        ["b", "d"],
        "the first message can go and later ones survive"
    );
    assert_eq!(
        texts_of(store, &f.id).await,
        ["a", "b", "c"],
        "forks keep shared messages"
    );
    say(store, &s.id, Role::User, "e").await;
    assert_eq!(texts_of(store, &s.id).await, ["b", "d", "e"]);
    store.truncate_after(&s.id, &ids[1]).await.unwrap();
    assert_eq!(texts_of(store, &s.id).await, ["b"]);
    store.remove_messages(&s.id, &ids[3..]).await.unwrap();
    store.remove_messages(&s.id, &ids[1..2]).await.unwrap();
    assert!(texts_of(store, &s.id).await.is_empty());
    assert!(matches!(
        store.append_block(&ids[3], ContentBlock::text("x")).await,
        Err(StoreError::NotFound(..))
    ));
    assert!(matches!(
        store.remove_messages(&"conf-missing".into(), &ids).await,
        Err(StoreError::NotFound(..))
    ));
}

async fn update_block(store: &dyn SessionStore) {
    let s = store.create_session(session("conf")).await.unwrap();
    let m = say(store, &s.id, Role::Assistant, "a").await;
    let call = ContentBlock {
        id: format!("{}-call", m.id),
        ..ContentBlock::tool_use("int-2", "prov-2", "q", "{}")
    };
    store.append_block(&m.id, call.clone()).await.unwrap();
    store
        .append_block(&m.id, ContentBlock::text("b"))
        .await
        .unwrap();
    let f = store.fork(&s.id, &m.id, session("conf")).await.unwrap();
    let before = store.transcript(&s.id).await.unwrap();
    store
        .update_block(&m.id, call.clone().with_tool_input(r#"{"q":1}"#))
        .await
        .expect("update_block");
    let after = store.transcript(&s.id).await.unwrap();
    assert_eq!(after[0].content.len(), 3);
    assert_eq!(
        after[0].content[1].as_tool_use().unwrap().input,
        r#"{"q":1}"#
    );
    assert_eq!(
        after[0].content[1].created_at,
        before[0].content[1].created_at
    );
    assert_eq!(
        after[0].content[2], before[0].content[2],
        "others untouched"
    );
    assert_eq!(
        store.transcript(&f.id).await.unwrap()[0].content,
        after[0].content,
        "sharing sessions see it"
    );
    let missing = ContentBlock {
        id: "conf-missing".into(),
        ..call.clone()
    };
    for (m, b) in [(&m.id, missing), (&"conf-missing".into(), call)] {
        assert!(matches!(
            store.update_block(m, b).await,
            Err(StoreError::NotFound(..))
        ));
    }
}

async fn fork(store: &dyn SessionStore) {
    let s = store.create_session(session("conf-fork")).await.unwrap();
    say(store, &s.id, Role::User, "a").await;
    let b = say(store, &s.id, Role::Assistant, "b").await;
    say(store, &s.id, Role::User, "c").await;

    let f = store
        .fork(
            &s.id,
            &b.id,
            NewSession {
                config: json!({"forked": true}),
                ..session("conf-fork")
            },
        )
        .await
        .expect("fork");
    assert_eq!(f.parent_session_id.as_deref(), Some(s.id.as_str()));
    assert_eq!(f.fork_message_id.as_deref(), Some(b.id.as_str()));
    assert_eq!(f.config, json!({"forked": true}));
    assert_eq!(f.provider_ref, None);

    let ft = store.transcript(&f.id).await.unwrap();
    assert_eq!(texts(&ft), ["a", "b"], "shared prefix");
    assert_eq!(ft[1].id, b.id, "prefix messages are shared, not copied");
    assert_eq!(ft[1].origin_session_id, s.id);

    let x = say(store, &f.id, Role::User, "x").await;
    assert_eq!(x.origin_session_id, f.id);
    say(store, &s.id, Role::Assistant, "d").await;
    assert_eq!(texts_of(store, &f.id).await, ["a", "b", "x"]);
    assert_eq!(texts_of(store, &s.id).await, ["a", "b", "c", "d"]);

    store.truncate_after(&s.id, &b.id).await.unwrap();
    store.truncate_after(&f.id, &ft[0].id).await.unwrap();
    assert_eq!(
        texts_of(store, &s.id).await,
        ["a", "b"],
        "fork truncate is local"
    );
    store.delete_session(&s.id).await.unwrap();
    assert_eq!(
        texts_of(store, &f.id).await,
        ["a"],
        "deleting the parent keeps the fork's messages"
    );
    assert!(matches!(
        store.fork(&f.id, &b.id, session("conf-fork")).await,
        Err(StoreError::NotFound(..))
    ));
}

async fn provider_ref(store: &dyn SessionStore) {
    let s = store.create_session(session("conf")).await.unwrap();
    assert_eq!(s.provider_ref, None);
    store
        .set_provider_ref(&s.id, Some("thread-1"))
        .await
        .unwrap();
    let got = store.get_session(&s.id).await.unwrap().unwrap();
    assert_eq!(got.provider_ref.as_deref(), Some("thread-1"));
    store.set_provider_ref(&s.id, None).await.unwrap();
    let got = store.get_session(&s.id).await.unwrap().unwrap();
    assert_eq!(got.provider_ref, None);
    assert!(matches!(
        store
            .set_provider_ref(&"conf-missing".into(), Some("x"))
            .await,
        Err(StoreError::NotFound(..))
    ));
}

async fn delete(store: &dyn SessionStore) {
    let s = store.create_session(session("conf-delete")).await.unwrap();
    let m = say(store, &s.id, Role::User, "a").await;
    store.delete_session(&s.id).await.expect("delete_session");
    assert!(store.get_session(&s.id).await.unwrap().is_none());
    assert!(store.list_sessions("conf-delete").await.unwrap().is_empty());
    assert!(matches!(
        store.append_block(&m.id, ContentBlock::text("x")).await,
        Err(StoreError::NotFound(..))
    ));
    store
        .delete_session(&s.id)
        .await
        .expect("delete is idempotent");
}

async fn unknown_blocks(store: &dyn SessionStore) {
    let s = store.create_session(session("conf")).await.unwrap();
    let odd = ContentBlock::raw("widget", r#"{"x":[1,{"y":null}],"z":"é"}"#);
    let m = store
        .append_message(
            &s.id,
            NewMessage {
                role: Role::System,
                content: vec![odd.clone()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    store
        .append_block(&m.id, ContentBlock::raw("future_kind", "null"))
        .await
        .unwrap();
    let t = store.transcript(&s.id).await.unwrap();
    assert_eq!(t[0].role, Role::System);
    let got: Vec<(&str, &str)> = t[0]
        .content
        .iter()
        .map(|b| (b.r#type.as_str(), b.content_json.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ("widget", odd.content_json.as_str()),
            ("future_kind", "null")
        ]
    );
}
