//! Harness tests: instructions, repo rules and history cases.

use std::path::PathBuf;

use saddler_core::ContentBlock;

use saddler_core::message::ToolResultPayload;

use super::*;

fn msg(id: &str, role: &str, blocks: Vec<ContentBlock>) -> Message {
    Message {
        id: id.into(),
        role: Role::parse(role).unwrap(),
        stream_status: StreamStatus::Complete,
        content: blocks,
        ..Default::default()
    }
}

fn encoded(items: &[InputItem]) -> String {
    serde_json::to_string(items).unwrap()
}

#[test]
fn turn_context_rides_the_user_message() {
    assert_eq!(harness_instructions(&TurnRequest::default(), true), "");
    let req = TurnRequest {
        system_prompt: "role identity".into(),
        prompt: "why is it slow?".into(),
        turn_append_prompt: "on the billing PR".into(),
        ..Default::default()
    };
    assert_eq!(harness_instructions(&req, true), "role identity");
    let items = serde_json::to_value(harness_history(&[], &req, None)).unwrap();
    let last = items.as_array().unwrap().last().unwrap().to_string();
    assert!(
        last.contains("why is it slow?\\n\\non the billing PR"),
        "{last}"
    );
}

#[test]
fn instructions_include_env_and_repo_rules() {
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().to_string_lossy().into_owned();
    let req = TurnRequest {
        cwd: PathBuf::from(&wt),
        ..Default::default()
    };
    std::fs::write(dir.path().join("CLAUDE.md"), "claude rules").unwrap();
    let got = harness_instructions(&req, true);
    assert!(got.contains(&format!("Working directory: {wt}")), "{got}");
    assert!(got.contains("claude rules"), "{got}");

    std::fs::write(dir.path().join("AGENTS.md"), "agents rules").unwrap();
    let got = harness_instructions(&req, true);
    assert!(
        got.contains("agents rules") && !got.contains("claude rules"),
        "{got}"
    );
    let bare = TurnRequest {
        system_prompt: "## Env\nmine".into(),
        ..req.clone()
    };
    assert_eq!(harness_instructions(&bare, false), "## Env\nmine");

    let other = tempfile::tempdir().unwrap();
    let secret = other.path().join("secret");
    std::fs::write(&secret, "hunter2").unwrap();
    std::fs::remove_file(dir.path().join("AGENTS.md")).unwrap();
    std::fs::remove_file(dir.path().join("CLAUDE.md")).unwrap();
    std::os::unix::fs::symlink(&secret, dir.path().join("AGENTS.md")).unwrap();
    assert!(!harness_instructions(&req, true).contains("hunter2"));
}

#[test]
fn history_skips_current_user_and_keeps_call_ids() {
    let msgs = vec![
        msg("u1", "user", vec![ContentBlock::text("hello")]),
        msg(
            "a1",
            "assistant",
            vec![ContentBlock::tool_use(
                "internal-1",
                "call_abc",
                "Read",
                r#"{"file_path":"a.go"}"#,
            )],
        ),
        msg(
            "r1",
            "user",
            vec![ContentBlock::tool_result("internal-1", "ok", false)],
        ),
        msg("u2", "user", vec![ContentBlock::text("again")]),
    ];
    let req = TurnRequest {
        prompt: "again".into(),
        user_message_id: "u2".into(),
        ..Default::default()
    };
    let s = encoded(&harness_history(&msgs, &req, None));
    assert_eq!(s.matches("\"again\"").count(), 1, "{s}");
    assert!(s.contains("\"call_abc\""), "{s}");
    assert!(!s.contains("internal-1"), "{s}");
}

/// A continuation turn (its prompt only a continue note) leaves
/// `user_message_id` empty, so the original request stays in input.
#[test]
fn history_keeps_original_on_continuation() {
    let orig = "plan this screenshot";
    let msgs = vec![
        msg("u1", "user", vec![ContentBlock::text(orig)]),
        msg("a1", "assistant", vec![ContentBlock::text("switching")]),
    ];
    let s = encoded(&harness_history(
        &msgs,
        &TurnRequest {
            prompt: "Continue from where you left off.".into(),
            ..Default::default()
        },
        None,
    ));
    assert!(s.contains(orig) && s.contains("left off"), "{s}");
}

/// Arguments stored on the result are sent on the call, and a call the turn
/// never answered gets an output.
#[test]
fn history_completes_tool_calls() {
    let late = ContentBlock::from_payload(
        BLOCK_TOOL_RESULT,
        &ToolResultPayload {
            tool_use_id: "i1".into(),
            result: "found".into(),
            input: r#"{"q":1}"#.into(),
            ..Default::default()
        },
    );
    let msgs = vec![
        msg(
            "a1",
            "assistant",
            vec![
                ContentBlock::tool_use("i1", "c1", "find", "{}"),
                ContentBlock::tool_use("i2", "c2", "Bash", r#"{"command":"ls"}"#),
            ],
        ),
        msg("r1", "user", vec![late]),
    ];
    let items = harness_history(&msgs, &TurnRequest::default(), None);
    assert_eq!(items[0].arguments, r#"{"q":1}"#);
    let shape: Vec<_> = items[..4]
        .iter()
        .map(|i| (i.r#type.as_str(), i.call_id.as_str()))
        .collect();
    assert_eq!(
        shape,
        [
            ("function_call", "c1"),
            ("function_call", "c2"),
            ("function_call_output", "c2"),
            ("function_call_output", "c1"),
        ]
    );
}

#[test]
fn history_keeps_empty_tool_result() {
    let wire = serde_json::to_string(&function_output_item("call_1", "")).unwrap();
    assert!(
        wire.contains("\"type\":\"function_call_output\"") && wire.contains("\"output\":\"\""),
        "{wire}"
    );
    let msgs = vec![
        msg(
            "a1",
            "assistant",
            vec![ContentBlock::tool_use("internal-1", "call_1", "Read", "{}")],
        ),
        msg(
            "r1",
            "user",
            vec![ContentBlock::tool_result("internal-1", "", false)],
        ),
    ];
    let s = encoded(&harness_history(
        &msgs,
        &TurnRequest {
            prompt: "next".into(),
            ..Default::default()
        },
        None,
    ));
    assert!(
        s.contains("\"type\":\"function_call_output\"") && s.contains("\"output\":\"\""),
        "{s}"
    );
}

#[test]
fn history_respects_fresh_session_cutoff() {
    let msgs = vec![
        msg(
            "old-u",
            "user",
            vec![ContentBlock::text("hello from last week")],
        ),
        msg("old-a", "assistant", vec![ContentBlock::text("ok")]),
        msg(
            "cut",
            "assistant",
            vec![ContentBlock::text("end of prior session")],
        ),
        msg("new-u", "user", vec![ContentBlock::text("WIRE")]),
    ];
    let s = encoded(&harness_history(
        &msgs,
        &TurnRequest {
            prompt: "WIRE".into(),
            user_message_id: "new-u".into(),
            history_after_id: "cut".into(),
            ..Default::default()
        },
        None,
    ));
    assert!(
        !s.contains("hello from last week") && !s.contains("end of prior session"),
        "{s}"
    );
    assert_eq!(s.matches("WIRE").count(), 1, "{s}");
}

#[test]
fn cap_history_keeps_call_output_pair() {
    let items = [
        function_call_item("c1", "Read", &"x".repeat(100)),
        function_output_item("c1", &"y".repeat(100)),
        user_text("latest"),
    ];
    assert_eq!(next_history_group(&items[..2]), 2);
    assert_eq!(next_history_group(&items[1..2]), 1);
}

#[test]
fn cap_history_keeps_parallel_call_batch() {
    let mark = "latest-user-keep";
    let mk = |n: usize| {
        let pad = "x".repeat(n);
        vec![
            function_call_item("c1", "Read", "{}"),
            function_call_item("c2", "Glob", "{}"),
            function_output_item("c1", &pad),
            function_output_item("c2", &pad),
            user_text(mark),
        ]
    };
    assert_eq!(next_history_group(&mk(8)[..4]), 4);
    let skel = encoded(&mk(0)).len();
    // Two outputs grow by n each: the full input is just over the cap while
    // dropping only call(c1) would still fit (the split this guards against).
    let n = ((MAX_HISTORY_BYTES - skel) / 2 + 1).max(1);
    let items = mk(n);
    assert!(encoded(&items).len() > MAX_HISTORY_BYTES);
    assert!(encoded(&items[1..]).len() <= MAX_HISTORY_BYTES);
    let got = cap_history(items);
    let calls = got.iter().filter(|i| i.r#type == "function_call").count();
    let outs = got
        .iter()
        .filter(|i| i.r#type == "function_call_output")
        .count();
    assert!(
        got.iter().any(|i| i.role == "user"),
        "dropped the latest user item"
    );
    assert!(
        calls == outs && (calls == 0 || calls == 2),
        "{calls}/{outs}"
    );
}

#[test]
fn cap_history_sheds_tool_images_before_messages() {
    let shot = |mb: usize| {
        tool_images_item(&[ToolImage {
            mime: "image/png".into(),
            data: "A".repeat(mb << 20),
        }])
        .unwrap()
    };
    let shown = |items: &[InputItem]| -> Vec<bool> {
        [2, 5].iter().map(|&i| items[i].content.len() > 1).collect()
    };
    for (old, new, want) in [(5, 5, [false, true]), (1, 9, [false, false])] {
        let items = vec![
            function_call_item("c1", "Read", "{}"),
            function_output_item("c1", "one"),
            shot(old),
            function_call_item("c2", "Read", "{}"),
            function_output_item("c2", "two"),
            shot(new),
            user_text("latest"),
        ];
        let got = cap_history(items);
        assert_eq!(got.len(), 7, "a message was dropped for an image");
        assert_eq!(shown(&got), want);
        assert!(encoded(&got).len() <= MAX_HISTORY_BYTES);
    }
}

#[test]
fn stored_tool_images_replay_after_the_outputs() {
    let result = |id: &str| {
        ContentBlock::from_payload(
            BLOCK_TOOL_RESULT,
            &ToolResultPayload {
                tool_use_id: id.into(),
                images: vec![ToolImage {
                    mime: "image/png".into(),
                    data: "AQID".into(),
                }],
                ..Default::default()
            },
        )
    };
    let msgs = vec![
        msg(
            "a1",
            "assistant",
            vec![
                ContentBlock::tool_use("i1", "c1", "Read", "{}"),
                ContentBlock::tool_use("i2", "c2", "Read", "{}"),
            ],
        ),
        msg("r1", "user", vec![result("i1"), result("i2")]),
    ];
    let mut items = harness_history(&msgs, &TurnRequest::default(), None);
    let outputs: Vec<_> = items[2..4].iter().map(|i| i.r#type.as_str()).collect();
    assert_eq!(outputs, ["function_call_output"; 2]);
    let urls = |i: &InputItem| i.content.iter().filter(|c| !c.image_url.is_empty()).count();
    assert_eq!(urls(&items[4]), 2, "{:?}", items[4]);
    assert!(drop_tool_images(&mut items));
    assert_eq!(urls(&items[4]), 0);
    assert!(!drop_tool_images(&mut items));
}

#[test]
fn stored_images_replay_from_the_data_root() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("w")).unwrap();
    std::fs::write(root.path().join("w/a.png"), [1u8, 2, 3]).unwrap();
    let p = ImagePayload {
        id: "i".into(),
        mime: String::new(),
        path: "w/a.png".into(),
        ..Default::default()
    };
    let img = user_image_from_stored(&p, Some(root.path())).unwrap();
    assert_eq!(img.data, "AQID");
    assert!(user_image_from_stored(&p, None).is_none());
    let missing = ImagePayload {
        path: "w/b.png".into(),
        ..p
    };
    assert!(user_image_from_stored(&missing, Some(root.path())).is_none());
    std::fs::write(root.path().join("secret.png"), [1u8]).unwrap();
    for path in ["../secret.png", "/etc/hosts"] {
        let outside = ImagePayload {
            path: path.into(),
            ..missing.clone()
        };
        assert!(
            user_image_from_stored(&outside, Some(&root.path().join("w"))).is_none(),
            "{path}"
        );
    }
}
