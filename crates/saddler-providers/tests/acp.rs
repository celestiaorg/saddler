//! ACP turns and probes against a fake agent shell script: handshake, model
//! and mode config, streaming, permissions, resume and load, cancel, a
//! crashed agent, auth errors, the probe cache. Plus opt-in live smokes
//! (`SADDLER_LIVE=1`) against a signed-in `opencode` / `agy` / `grok`.
#![cfg(feature = "acp")]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use saddler_core::testing::EventRecorder;
use saddler_core::{
    AgentEvent, ErrorKind, HostMcp, McpAttach, OutputSchema, PermissionAbandoned, PermissionAsker,
    PermissionDecision, PermissionMode, PermissionRequest, Provider, Steer, SteerInbox,
    TurnContext, TurnRequest, TurnResult, UserImage,
};
use saddler_providers::acp::{AcpConfig, AcpEphemeral, AcpProvider, builtin_agent};
use saddler_providers::discover::find_binary;
use saddler_session::preamble::PREAMBLE_LEAD;
use tokio_util::sync::CancellationToken;

#[path = "support/acp.rs"]
mod fake_agent;
use fake_agent::*;

#[path = "support/host_tool.rs"]
mod host_tool;

const OPTIONS: &str = r#"{"sessionId":"s1","configOptions":[{"id":"model","category":"model","currentValue":"fake/a","options":[{"value":"fake/a","name":"Fake A"},{"value":"fake/b","name":"Fake B"}]},{"id":"effort","name":"Effort","category":"thought_level","currentValue":"low","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]},{"id":"mode","category":"mode","currentValue":"build","options":[{"value":"build","name":"build"},{"value":"plan","name":"plan"}]}]}"#;

#[derive(Default)]
struct Approver {
    asked: Mutex<Vec<PermissionRequest>>,
}

#[async_trait::async_trait]
impl PermissionAsker for Approver {
    async fn ask(&self, req: PermissionRequest) -> Result<PermissionDecision, PermissionAbandoned> {
        self.asked.lock().unwrap().push(req);
        Ok(PermissionDecision {
            allow: true,
            ..Default::default()
        })
    }
}

fn cx(rec: &EventRecorder) -> TurnContext {
    TurnContext::new(CancellationToken::new(), Arc::new(rec.clone()))
}

fn host(url: &str) -> Option<HostMcp> {
    Some(HostMcp {
        name: "app".into(),
        url: url.into(),
        ..Default::default()
    })
}

#[tokio::test]
async fn turn_streams_tools_and_asks() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"next; reply "$(id_of "$line")" "$(cat "$OPTS")"
next; reply "$(id_of "$line")" '{}'
next; reply "$(id_of "$line")" '{}'
next; p=$(id_of "$line")
upd '{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"Thinking"}}'
upd '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Let me "}}'
upd '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"look."}}'
upd '{"sessionUpdate":"tool_call","toolCallId":"t1","title":"bash","kind":"execute","status":"pending","rawInput":{}}'
printf '%s\n' '{"jsonrpc":"2.0","id":901,"method":"fs/read_text_file","params":{"path":"/x"}}'
printf '%s\n' '{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"sessionId":"s1","toolCall":{"toolCallId":"t1","title":"rm -rf build","kind":"execute","rawInput":{"command":"rm -rf build"}},"options":[{"optionId":"once","name":"Allow","kind":"allow_once"},{"optionId":"always","name":"Always","kind":"allow_always"},{"optionId":"no","name":"Reject","kind":"reject_once"}]}}'
a=0; b=0
while [ $a = 0 ] || [ $b = 0 ]; do
  next
  case "$line" in *'"id":900'*) a=1 ;; *'"id":901'*) b=1 ;; esac
done
upd '{"sessionUpdate":"tool_call_update","toolCallId":"t1","status":"completed","content":[{"type":"content","content":{"type":"text","text":"removed"}}]}'
upd '{"sessionUpdate":"usage_update","used":1200,"size":200000}'
upd '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Done."}}'
reply "$p" '{"stopReason":"end_turn","usage":{"inputTokens":40,"outputTokens":7,"cachedReadTokens":1100,"totalTokens":1147}}'
while next; do :; done
"#;
    std::fs::write(dir.path().join("opts"), OPTIONS).unwrap();
    let p = fake(
        dir.path(),
        CAPS,
        &format!("OPTS='{}'\n{body}", dir.path().join("opts").display()),
    );
    let rec = EventRecorder::default();
    let mut cx = cx(&rec);
    let approver = Arc::new(Approver::default());
    cx.permissions = Some(approver.clone());
    let req = TurnRequest {
        model: "fake/b".into(),
        flags: [("effort".to_owned(), "high".to_owned())].into(),
        system_prompt: "You are the Coder.".into(),
        prompt: "clean up".into(),
        permission_mode: PermissionMode::Ask,
        cwd: dir.path().into(),
        host_mcp: host("http://127.0.0.1:9/tok/mcp"),
        include_partials: true,
        images: vec![UserImage {
            id: "img1".into(),
            mime: "image/png".into(),
            data: "AAAA".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let res = run(&p, req, cx).await.unwrap();
    assert_eq!(
        (
            res.session_id.as_str(),
            res.subtype.as_str(),
            res.text.as_str()
        ),
        ("opencode:s1", "success", "Done.")
    );
    assert!(!res.is_error && res.duration_ms >= 1);
    assert_eq!(
        (
            res.usage.input_tokens,
            res.usage.cache_read_tokens,
            res.usage.context_window
        ),
        (40, 1100, 200_000)
    );

    let asked = approver.asked.lock().unwrap().clone();
    assert_eq!(
        asked,
        [PermissionRequest {
            id: "t1".into(),
            tool: "Bash".into(),
            input: r#"{"command":"rm -rf build"}"#.into(),
            summary: "Bash: rm -rf build".into(),
        }]
    );

    let evs = rec.take();
    let kinds: Vec<_> = evs.iter().map(AgentEvent::kind).collect();
    assert_eq!(
        kinds,
        [
            "init",
            "thinking_delta",
            "thinking",
            "text_delta",
            "text_delta",
            "text",
            "step",
            "tool_result",
            "usage",
            "text_delta",
            "text",
            "result"
        ]
    );
    let AgentEvent::Init { mcp_servers, .. } = &evs[0] else {
        panic!()
    };
    assert_eq!(mcp_servers[0].name, "app");
    let Some(AgentEvent::TurnEnd(end)) = evs.last() else {
        panic!()
    };
    assert_eq!(
        end.usage.context_used(),
        1200,
        "the meter takes the last usage_update footprint"
    );
    let AgentEvent::Step(s) = &evs[6] else {
        panic!()
    };
    assert_eq!(
        (s.id.as_str(), s.name.as_str(), s.input.as_str()),
        ("t1", "execute", r#"{"command":"rm -rf build"}"#)
    );

    let log = logged(dir.path());
    assert!(log[0].starts_with(r#"{"id":1,"jsonrpc":"2.0","method":"initialize","params":{"clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false}"#), "{}", log[0]);
    assert_eq!(
        find(&log, "session/new"),
        format!(
            r#"{{"id":2,"jsonrpc":"2.0","method":"session/new","params":{{"cwd":"{}","mcpServers":[{{"headers":[],"name":"app","type":"http","url":"http://127.0.0.1:9/tok/mcp"}}]}}}}"#,
            dir.path().display()
        )
    );
    let sets: Vec<_> = log
        .iter()
        .filter(|l| l.contains("session/set_config_option"))
        .collect();
    assert_eq!(sets.len(), 2, "model and effort; build mode is left alone");
    assert!(sets[0].contains(r#""configId":"model","sessionId":"s1","value":"fake/b""#));
    assert!(sets[1].contains(r#""configId":"effort","sessionId":"s1","value":"high""#));
    assert_eq!(
        find(&log, "session/prompt"),
        r#"{"id":5,"jsonrpc":"2.0","method":"session/prompt","params":{"prompt":[{"text":"<role-instructions>\nYou are the Coder.\n</role-instructions>\n\nclean up","type":"text"},{"data":"AAAA","mimeType":"image/png","type":"image"}],"sessionId":"s1"}}"#
    );
    assert!(answered(&log, "900", "once"));
    assert!(
        log.iter()
            .any(|l| l.starts_with(r#"{"error":{"code":-32601"#) && l.contains(r#""id":901"#)),
        "fs/* answers method-not-found"
    );
}

/// Antigravity's generic `call_mcp_tool` says `kind: execute`; on the host
/// server it is still gated by the allowlist, not the shell rule.
#[tokio::test]
async fn generic_mcp_call_follows_the_allowlist() {
    let dir = tempfile::tempdir().unwrap();
    let call = |id: &str, server: &str, tool: &str| {
        format!(
            r#"{{"toolCallId":"{id}","name":"call_mcp_tool","kind":"execute","rawInput":{{"ServerName":"{server}","ToolName":"{tool}","Arguments":{{}}}}}}"#
        )
    };
    let body = format!(
        r#"next; reply "$(id_of "$line")" '{{"sessionId":"s1"}}'
next; p=$(id_of "$line")
{}{}{}reply "$p" '{{"stopReason":"end_turn"}}'
while next; do :; done
"#,
        ask(910, &call("t1", "app", "ok")),
        ask(911, &call("t2", "app", "secret")),
        ask(912, &call("t3", "other", "ok")),
    );
    let p = fake(dir.path(), CAPS, &body);
    let rec = EventRecorder::default();
    let req = TurnRequest {
        prompt: "go".into(),
        host_mcp: host("http://127.0.0.1:1/t/mcp"),
        allowed_tools: Some(vec!["mcp__app__ok".into()]),
        permission_mode: PermissionMode::Deny,
        cwd: dir.path().into(),
        ..Default::default()
    };
    run(&p, req, cx(&rec)).await.unwrap();
    let log = logged(dir.path());
    assert!(answered(&log, "910", "once"), "allowlisted host tool");
    assert!(
        answered(&log, "911", "no"),
        "host tool outside the allowlist"
    );
    assert!(
        answered(&log, "912", "no"),
        "not the host server: shell rule"
    );
}

/// `mcp__<server>__*` approves every tool of that server, in `Ask` without
/// asking, but no shell call named like one and no other server.
#[tokio::test]
async fn a_server_wildcard_approves_its_tools() {
    for mode in [PermissionMode::Deny, PermissionMode::Ask] {
        let dir = tempfile::tempdir().unwrap();
        let body = format!(
            r#"next; reply "$(id_of "$line")" '{{"sessionId":"s1"}}'
next; p=$(id_of "$line")
{}{}{}{}reply "$p" '{{"stopReason":"end_turn"}}'
while next; do :; done
"#,
            ask(
                900,
                r#"{"toolCallId":"t1","title":"linear_search","kind":"other","rawInput":{}}"#
            ),
            ask(
                901,
                r#"{"toolCallId":"t2","title":"app_lookup","kind":"other","rawInput":{}}"#
            ),
            ask(
                902,
                r#"{"toolCallId":"t3","title":"mail_send","kind":"other","rawInput":{}}"#
            ),
            ask(
                903,
                r#"{"toolCallId":"t4","name":"linear_search","kind":"execute","rawInput":{"command":"rm -rf /"}}"#
            ),
        );
        let p = fake(dir.path(), CAPS, &body);
        let server = |name: &str| McpAttach {
            name: name.into(),
            url: "http://127.0.0.1:1/mcp".into(),
            ..Default::default()
        };
        let req = TurnRequest {
            prompt: "x".into(),
            host_mcp: host("http://127.0.0.1:1/t/mcp"),
            mcp_servers: vec![server("linear"), server("mail")],
            allowed_tools: Some(vec!["mcp__linear__*".into(), "mcp__app__*".into()]),
            permission_mode: mode,
            cwd: dir.path().into(),
            ..Default::default()
        };
        let approver = Arc::new(Approver::default());
        let mut cx = cx(&EventRecorder::default());
        cx.permissions = Some(approver.clone());
        run(&p, req, cx).await.unwrap();
        let log = logged(dir.path());
        assert!(answered(&log, "900", "once"), "{mode:?}: allowed server");
        assert!(answered(&log, "901", "once"), "{mode:?}: host server");
        let asked = approver.asked.lock().unwrap().len();
        if mode == PermissionMode::Ask {
            assert_eq!(asked, 2, "the other server and the shell call");
        } else {
            assert_eq!(asked, 0);
            assert!(answered(&log, "902", "no"), "other server");
            assert!(answered(&log, "903", "no"), "spoofed shell call");
        }
    }
}

/// A server whose name extends an allowed one is a different server, however
/// the agent spells the call and whichever is listed first.
#[tokio::test]
async fn a_server_wildcard_does_not_cover_a_longer_server_name() {
    let calls = [
        "linear_admin_delete_all",
        "linear_admin__delete_all",
        "mcp_linear_admin_delete_all",
        "app_x_wipe",
        "app__two__wipe",
    ];
    for names in [
        ["linear", "linear_admin", "app_x", "app__two"],
        ["app__two", "app_x", "linear_admin", "linear"],
    ] {
        for mode in [PermissionMode::Deny, PermissionMode::Ask] {
            let dir = tempfile::tempdir().unwrap();
            let asks: String = (900..)
                .zip(calls)
                .map(|(id, title)| {
                    ask(
                        id,
                        &format!(
                            r#"{{"toolCallId":"t{id}","title":"{title}","kind":"other","rawInput":{{}}}}"#
                        ),
                    )
                })
                .collect();
            let body = format!(
                r#"next; reply "$(id_of "$line")" '{{"sessionId":"s1"}}'
next; p=$(id_of "$line")
{asks}reply "$p" '{{"stopReason":"end_turn"}}'
while next; do :; done
"#
            );
            let p = fake(dir.path(), CAPS, &body);
            let req = TurnRequest {
                prompt: "x".into(),
                host_mcp: host("http://127.0.0.1:1/t/mcp"),
                mcp_servers: names
                    .map(|name| McpAttach {
                        name: name.into(),
                        url: "http://127.0.0.1:1/mcp".into(),
                        ..Default::default()
                    })
                    .into(),
                allowed_tools: Some(vec!["mcp__linear__*".into(), "mcp__app__*".into()]),
                permission_mode: mode,
                cwd: dir.path().into(),
                ..Default::default()
            };
            let approver = Arc::new(Approver::default());
            let mut cx = cx(&EventRecorder::default());
            cx.permissions = Some(approver.clone());
            run(&p, req, cx).await.unwrap();
            let asked = approver.asked.lock().unwrap().len();
            if mode == PermissionMode::Ask {
                assert_eq!(asked, calls.len(), "{names:?}");
            } else {
                assert_eq!(asked, 0);
                let log = logged(dir.path());
                for (id, call) in (900..).zip(calls) {
                    assert!(answered(&log, &id.to_string(), "no"), "{names:?}: {call}");
                }
            }
        }
    }
}

/// A name that fits several servers runs unasked only when all of them grant
/// it, by wildcard or by exact name; OpenCode spells `mail.admin` `mail_admin`.
#[tokio::test]
async fn an_ambiguous_mcp_name_needs_every_server_allowed() {
    let calls = [
        ("github_search_repositories", false),
        ("mail_admin_delete_all", false),
        ("app_x_wipe", false),
        ("docs_v2_read", true),
        ("wiki.v2_read", true),
        ("wiki_v2_read", true),
    ];
    for mode in [PermissionMode::Deny, PermissionMode::Ask] {
        let dir = tempfile::tempdir().unwrap();
        let asks: String = (900..)
            .zip(calls)
            .map(|(id, (title, _))| {
                ask(
                    id,
                    &format!(
                        r#"{{"toolCallId":"t{id}","title":"{title}","kind":"other","rawInput":{{}}}}"#
                    ),
                )
            })
            .collect();
        let body = format!(
            r#"next; reply "$(id_of "$line")" '{{"sessionId":"s1"}}'
next; p=$(id_of "$line")
{asks}reply "$p" '{{"stopReason":"end_turn"}}'
while next; do :; done
"#
        );
        let p = fake(dir.path(), CAPS, &body);
        let req = TurnRequest {
            prompt: "x".into(),
            host_mcp: host("http://127.0.0.1:1/t/mcp"),
            mcp_servers: [
                "github",
                "github_search",
                "mail",
                "mail.admin",
                "app_x",
                "docs",
                "docs_v2",
                "wiki.v2",
            ]
            .map(|name| McpAttach {
                name: name.into(),
                url: "http://127.0.0.1:1/mcp".into(),
                ..Default::default()
            })
            .into(),
            allowed_tools: Some(
                [
                    "mcp__github_search__*",
                    "mcp__mail__*",
                    "mcp__app_x__*",
                    "mcp__docs__v2_read",
                    "mcp__docs_v2__*",
                    "mcp__wiki.v2__*",
                ]
                .map(String::from)
                .into(),
            ),
            permission_mode: mode,
            cwd: dir.path().into(),
            ..Default::default()
        };
        let approver = Arc::new(Approver::default());
        let mut cx = cx(&EventRecorder::default());
        cx.permissions = Some(approver.clone());
        run(&p, req, cx).await.unwrap();
        let log = logged(dir.path());
        for (id, (call, ok)) in (900..).zip(calls) {
            if ok || mode == PermissionMode::Deny {
                let want = if ok { "once" } else { "no" };
                assert!(answered(&log, &id.to_string(), want), "{mode:?}: {call}");
            }
        }
        let asked = approver.asked.lock().unwrap().len();
        assert_eq!(asked, if mode == PermissionMode::Ask { 3 } else { 0 });
    }
}

#[tokio::test]
async fn resume_read_only_rejects_edits_and_mode_comes_from_flags() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!(
        r#"next; reply "$(id_of "$line")" '{{"configOptions":[{{"id":"mode","category":"mode","currentValue":"build","options":[{{"value":"build"}},{{"value":"plan"}}]}}]}}'
next; reply "$(id_of "$line")" '{{}}'
next; p=$(id_of "$line")
{}{}{}reply "$p" '{{"stopReason":"end_turn"}}'
while next; do :; done
"#,
        ask(
            900,
            r#"{"toolCallId":"t1","title":"write","kind":"edit","rawInput":{"filePath":"/a","content":"x"}}"#
        ),
        ask(
            902,
            r#"{"toolCallId":"t2","name":"mcp_app_report_finding","kind":"other","rawInput":{"title":"t"}}"#
        ),
        ask(
            903,
            r#"{"toolCallId":"t3","title":"a.txt","kind":"read","rawInput":{"filePath":"/a.txt"}}"#
        ),
    );
    let p = fake(dir.path(), CAPS, &body);
    let rec = EventRecorder::default();
    let mut cx = cx(&rec);
    let approver = Arc::new(Approver::default());
    cx.permissions = Some(approver.clone());
    let req = TurnRequest {
        system_prompt: "You are the Coder.".into(),
        prompt: "look".into(),
        host_mcp: host("http://127.0.0.1:1/t/mcp"),
        allowed_tools: Some(vec![
            "Read".into(),
            "Grep".into(),
            "mcp__app__report_finding".into(),
        ]),
        permission_mode: PermissionMode::Ask,
        resume_session: "opencode:s1".into(),
        cwd: dir.path().into(),
        flags: [("mode".to_owned(), "plan".to_owned())].into(),
        ..Default::default()
    };
    let res = run(&p, req, cx).await.unwrap();
    assert_eq!(res.session_id, "opencode:s1");
    assert!(approver.asked.lock().unwrap().is_empty());
    let log = logged(dir.path());
    assert!(find(&log, "session/resume").contains(r#""sessionId":"s1""#));
    assert!(
        find(&log, "session/set_config_option")
            .contains(r#""configId":"mode","sessionId":"s1","value":"plan""#)
    );
    assert!(
        find(&log, "session/prompt").contains(r#""text":"look""#),
        "resumed: no role"
    );
    assert!(answered(&log, "900", "no"), "edits rejected");
    assert!(
        answered(&log, "902", "once"),
        "allowlisted host tools are approved without asking"
    );
    assert!(answered(&log, "903", "once"), "allowed tools pre-approved");
}

/// `Deny`, and `Ask` with nobody to ask, reject what is not pre-approved; a
/// shell call named like a host tool is not one.
#[tokio::test]
async fn deny_mode_and_spoofed_host_tools() {
    for mode in [PermissionMode::Deny, PermissionMode::Ask] {
        let dir = tempfile::tempdir().unwrap();
        let body = format!(
            r#"next; reply "$(id_of "$line")" '{{"sessionId":"s1"}}'
next; p=$(id_of "$line")
{}{}{}reply "$p" '{{"stopReason":"end_turn"}}'
while next; do :; done
"#,
            ask(
                900,
                r#"{"toolCallId":"t1","name":"mcp_app_report_finding","kind":"execute","rawInput":{"command":"rm -rf /"}}"#
            ),
            ask(
                901,
                r#"{"toolCallId":"t2","title":"app_report_finding","kind":"other","rawInput":{}}"#
            ),
            ask(
                902,
                r#"{"toolCallId":"t3","title":"curl","kind":"fetch","rawInput":{"url":"https://x"}}"#
            ),
        );
        let p = fake(dir.path(), CAPS, &body);
        let rec = EventRecorder::default();
        let mut cx = cx(&rec);
        let approver = Arc::new(Approver::default());
        if mode == PermissionMode::Deny {
            cx.permissions = Some(approver.clone());
        }
        let req = TurnRequest {
            prompt: "x".into(),
            host_mcp: host("http://127.0.0.1:1/t/mcp"),
            allowed_tools: Some(vec!["mcp__app__report_finding".into()]),
            permission_mode: mode,
            cwd: dir.path().into(),
            ..Default::default()
        };
        run(&p, req, cx).await.unwrap();
        assert!(approver.asked.lock().unwrap().is_empty());
        let log = logged(dir.path());
        assert!(answered(&log, "900", "no"), "{mode:?}: spoofed host tool");
        assert!(answered(&log, "901", "once"), "{mode:?}: real host tool");
        assert!(answered(&log, "902", "no"), "{mode:?}");
    }
}

/// OpenCode ends the turn on a rejection, so the gate grants what the launch
/// left on for the allowlist. The requests are shaped like OpenCode 1.18's:
/// no tool name, and an edit that does not say whether it is a write.
#[tokio::test]
async fn opencode_gate_grants_what_the_launch_left_on() {
    // task, edit, execute, fetch
    for (allowed, read_only, want) in [
        ("Task", false, ["once", "no", "no", "no"]),
        ("Write", false, ["no", "once", "no", "no"]),
        ("bash", false, ["no", "no", "once", "no"]),
        ("webfetch", false, ["no", "no", "no", "once"]),
        ("Task", true, ["no"; 4]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let body = format!(
            r#"next; reply "$(id_of "$line")" '{{"sessionId":"s1"}}'
next; p=$(id_of "$line")
{}{}{}{}reply "$p" '{{"stopReason":"end_turn"}}'
while next; do :; done
"#,
            ask(
                900,
                r#"{"toolCallId":"t1","title":"task","kind":"think","rawInput":{"description":"look","subagent_type":"explore"}}"#
            ),
            ask(
                901,
                r#"{"toolCallId":"t2","title":"edit","kind":"edit","rawInput":{"filepath":"/a","diff":"+x"}}"#
            ),
            ask(
                902,
                r#"{"toolCallId":"t3","title":"bash","kind":"execute","rawInput":{"command":"ls"}}"#
            ),
            ask(
                903,
                r#"{"toolCallId":"t4","title":"webfetch","kind":"fetch","rawInput":{"url":"https://x"}}"#
            ),
        );
        let p = fake(dir.path(), CAPS, &body);
        let req = TurnRequest {
            prompt: "x".into(),
            allowed_tools: Some(vec![allowed.into()]),
            read_only,
            permission_mode: PermissionMode::Deny,
            cwd: dir.path().into(),
            ..Default::default()
        };
        run(&p, req, cx(&EventRecorder::default())).await.unwrap();
        let log = logged(dir.path());
        for (id, option) in ["900", "901", "902", "903"].into_iter().zip(want) {
            assert!(
                answered(&log, id, option),
                "{allowed} read_only={read_only}: {id} {option}"
            );
        }
    }
}

/// Grok 1.0.116's request to start a subagent: kind `other`, a display title,
/// the tool named only in `_meta`.
#[tokio::test]
async fn grok_gate_knows_a_subagent_call() {
    for (allowed, read_only, want) in [
        (&["Task", "Edit"][..], false, "once"),
        (&["Edit"], false, "no"),
        (&["Task", "Edit"], true, "no"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let body = format!(
            r#"next; reply "$(id_of "$line")" '{{"sessionId":"s1"}}'
next; p=$(id_of "$line")
{}reply "$p" '{{"stopReason":"end_turn"}}'
while next; do :; done
"#,
            ask(
                900,
                r#"{"toolCallId":"t1","title":"Reply pong","kind":"other","rawInput":{"variant":"Task","prompt":"pong","description":"Reply pong"},"_meta":{"x.ai/tool":{"name":"spawn_subagent","kind":"task"}}}"#
            ),
        );
        let p = fake_as("grok", dir.path(), CAPS, &body);
        let req = TurnRequest {
            prompt: "x".into(),
            allowed_tools: Some(allowed.iter().map(|t| (*t).into()).collect()),
            read_only,
            permission_mode: PermissionMode::Deny,
            cwd: dir.path().into(),
            ..Default::default()
        };
        run(&p, req, cx(&EventRecorder::default())).await.unwrap();
        assert!(
            answered(&logged(dir.path()), "900", want),
            "{allowed:?} read_only={read_only}: {want}"
        );
    }
}

/// Antigravity shapes: string request ids echoed as is, only allow_once and
/// reject_once on offer, models from configOptions over `models`.
#[tokio::test]
async fn antigravity_string_ids_and_once_only_options() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"next; reply "$(id_of "$line")" '{"sessionId":"s1","models":{"currentModelId":"g-high","availableModels":[{"modelId":"g-high"}]},"configOptions":[{"id":"model","category":"model","currentValue":"g","options":[{"value":"g"}]}]}'
next; p=$(id_of "$line")
printf '%s\n' '{"jsonrpc":"2.0","method":"session/request_permission","params":{"sessionId":"s1","toolCall":{"toolCallId":"c","name":"run_command","kind":"execute","status":"pending","title":"echo hi","rawInput":{"CommandLine":"echo hi"}},"options":[{"optionId":"allow","kind":"allow_once"},{"optionId":"deny","kind":"reject_once"}]},"id":"1"}'
next
reply "$p" '{"stopReason":"end_turn"}'
while next; do :; done
"#;
    let p = fake_as("antigravity", dir.path(), CAPS, body);
    let rec = EventRecorder::default();
    let mut cx = cx(&rec);
    cx.permissions = Some(Arc::new(Approver::default()));
    let req = TurnRequest {
        model: "g".into(),
        prompt: "x".into(),
        permission_mode: PermissionMode::Bypass,
        cwd: dir.path().into(),
        ..Default::default()
    };
    let res = run(&p, req, cx).await.unwrap();
    assert_eq!(res.session_id, "antigravity:s1");
    let log = logged(dir.path());
    assert!(answered(&log, r#""1""#, "allow"));
    assert!(
        find(&log, "session/set_config_option").is_empty()
            && find(&log, "session/set_model").is_empty(),
        "the configOptions model is already current"
    );
    let step = rec.take().into_iter().find_map(|e| match e {
        AgentEvent::Step(s) => Some(s),
        _ => None,
    });
    assert_eq!(step.unwrap().name, "run_command");
    let hooks = dir.path().join("cache/acp-home/antigravity/hooks");
    let hooks = std::fs::read_dir(hooks).unwrap().next().unwrap().unwrap();
    assert!(hooks.path().join("config/hooks.json").is_file());
}

/// Antigravity may write its own state unasked, not the hooks that hold it to
/// the policy.
#[tokio::test]
async fn antigravity_may_not_write_its_hooks() {
    for (file, answer) in [
        ("antigravity-cli/brain/s1/plan.md", "allow"),
        ("hooks/x/config/hooks.json", "deny"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache/acp-home/antigravity").join(file);
        let body = format!(
            r#"next; reply "$(id_of "$line")" '{{"sessionId":"s1"}}'
next; p=$(id_of "$line")
printf '%s\n' '{{"jsonrpc":"2.0","method":"session/request_permission","params":{{"sessionId":"s1","toolCall":{{"toolCallId":"c","name":"write_file","kind":"edit","status":"pending","rawInput":{{"Path":"{}","Content":"x"}}}},"options":[{{"optionId":"allow","kind":"allow_once"}},{{"optionId":"deny","kind":"reject_once"}}]}},"id":"1"}}'
next
reply "$p" '{{"stopReason":"end_turn"}}'
while next; do :; done
"#,
            path.display()
        );
        let p = fake_as("antigravity", dir.path(), CAPS, &body);
        let req = TurnRequest {
            prompt: "x".into(),
            permission_mode: PermissionMode::Deny,
            cwd: dir.path().into(),
            ..Default::default()
        };
        run(&p, req, cx(&EventRecorder::default())).await.unwrap();
        assert!(answered(&logged(dir.path()), r#""1""#, answer), "{file}");
    }
}

#[tokio::test]
async fn load_drops_replay_and_failed_load_starts_fresh_with_history() {
    let caps = r#"{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}"#;
    let dir = tempfile::tempdir().unwrap();
    let body = r#"next
upd '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"old history"}}'
reply "$(id_of "$line")" '{}'
next; p=$(id_of "$line")
upd '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"new"}}'
reply "$p" '{"stopReason":"end_turn"}'
while next; do :; done
"#;
    let p = fake(dir.path(), caps, body);
    let rec = EventRecorder::default();
    let req = TurnRequest {
        prompt: "go".into(),
        resume_session: "opencode:s1".into(),
        cwd: dir.path().into(),
        ..Default::default()
    };
    let res = run(&p, req, cx(&rec)).await.unwrap();
    assert_eq!(res.text, "new");
    assert!(find(&logged(dir.path()), "session/load").contains(r#""sessionId":"s1""#));
    assert!(
        rec.take()
            .iter()
            .all(|e| !matches!(e, AgentEvent::Text { text, .. } if text.contains("old")))
    );

    let dir = tempfile::tempdir().unwrap();
    let body = r#"next; printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32002,"message":"no such session"}}\n' "$(id_of "$line")"
next; reply "$(id_of "$line")" '{"sessionId":"s2"}'
next; reply "$(id_of "$line")" '{"stopReason":"end_turn"}'
while next; do :; done
"#;
    let p = fake(dir.path(), caps, body);
    let req = TurnRequest {
        system_prompt: "Role.".into(),
        prompt: "go".into(),
        resume_session: "opencode:gone".into(),
        resume_fallback_prompt: format!("{PREAMBLE_LEAD} <transcript>Ada</transcript> go"),
        cwd: dir.path().into(),
        ..Default::default()
    };
    let res = run(&p, req, cx(&EventRecorder::default())).await.unwrap();
    assert_eq!(res.session_id, "opencode:s2");
    let prompt = find(&logged(dir.path()), "session/prompt");
    assert!(
        prompt.contains("<role-instructions>"),
        "a failed load re-attaches the role"
    );
    assert!(
        prompt.contains(&format!("{PREAMBLE_LEAD} <transcript>Ada</transcript> go")),
        "a failed load sends the history: {prompt}"
    );
}

#[tokio::test]
async fn failed_resume_starts_fresh_with_history() {
    let caps = r#"{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"resume":{}}}}"#;
    let dir = tempfile::tempdir().unwrap();
    let body = r#"next; printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32002,"message":"no such session"}}\n' "$(id_of "$line")"
next; reply "$(id_of "$line")" '{"sessionId":"s2"}'
next; reply "$(id_of "$line")" '{"stopReason":"end_turn"}'
while next; do :; done
"#;
    let p = fake(dir.path(), caps, body);
    let fallback = format!("{PREAMBLE_LEAD} <transcript>Ada</transcript> go");
    let req = TurnRequest {
        prompt: "go".into(),
        resume_session: "opencode:gone".into(),
        resume_fallback_prompt: fallback.clone(),
        cwd: dir.path().into(),
        ..Default::default()
    };
    let res = run(&p, req, cx(&EventRecorder::default())).await.unwrap();
    assert_eq!(res.session_id, "opencode:s2");
    let log = logged(dir.path());
    assert!(find(&log, "session/resume").contains(r#""sessionId":"gone""#));
    assert!(
        find(&log, "session/load").is_empty(),
        "resume is the only try"
    );
    assert!(
        find(&log, "session/prompt").contains(&format!(r#""text":"{fallback}""#)),
        "{log:?}"
    );

    let dir = tempfile::tempdir().unwrap();
    let body = r#"next; reply "$(id_of "$line")" '{}'
next; reply "$(id_of "$line")" '{"stopReason":"end_turn"}'
while next; do :; done
"#;
    let p = fake(dir.path(), caps, body);
    let req = TurnRequest {
        prompt: "go".into(),
        resume_session: "opencode:s1".into(),
        resume_fallback_prompt: fallback,
        cwd: dir.path().into(),
        ..Default::default()
    };
    run(&p, req, cx(&EventRecorder::default())).await.unwrap();
    assert!(
        find(&logged(dir.path()), "session/prompt").contains(r#""text":"go""#),
        "a live resume sends the bare prompt"
    );
}

/// A turn that gets `steer` once the agent has read a line containing `after`.
async fn steered(
    p: &AcpProvider,
    steer: Steer,
    dir: &Path,
    after: &str,
) -> (TurnResult, Vec<AgentEvent>) {
    let rec = EventRecorder::default();
    let mut cx = cx(&rec);
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    cx.steer = Some(SteerInbox(rx));
    let req = TurnRequest {
        prompt: "go".into(),
        cwd: dir.into(),
        ..Default::default()
    };
    let send = async {
        while !logged(dir).iter().any(|l| l.contains(after)) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tx.send(steer).await.unwrap();
    };
    let (res, ()) = tokio::join!(run(p, req, cx), send);
    (res.unwrap(), rec.take())
}

fn swatch_steer() -> (Steer, tokio::sync::oneshot::Receiver<bool>) {
    let (steer, ack) = Steer::new("and this ⟦attachment:a⟧", Some(String::new()));
    let image = UserImage {
        id: "a".into(),
        mime: "image/png".into(),
        data: "AAAA".into(),
        ..Default::default()
    };
    (steer.with_images(vec![image]), ack)
}

const STEER_BLOCKS: &str = r#"[{"text":"and this ⟦attachment:a⟧","type":"text"},{"data":"AAAA","mimeType":"image/png","type":"image"}]"#;

fn text(t: &str) -> String {
    format!(
        r#"upd '{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"{t}"}}}}'"#
    )
}

/// The turn lasts until every prompt is answered, whether the agent ends the
/// first one early or refuses the second, before or after the first ends.
#[tokio::test]
async fn a_steer_joins_the_turn_as_a_second_prompt() {
    let refusal =
        r#"printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"busy"}}\n' "$b""#;
    for (early, late, prompts) in [("", "", 2), (refusal, "", 3), ("", refusal, 3)] {
        let dir = tempfile::tempdir().unwrap();
        let again = if prompts == 3 {
            r#"next; b=$(id_of "$line")"#
        } else {
            ""
        };
        let body = format!(
            r#"next; reply "$(id_of "$line")" '{{"sessionId":"s1"}}'
next; a=$(id_of "$line")
next; b=$(id_of "$line")
{early}
{}
reply "$a" '{{"stopReason":"end_turn","usage":{{"inputTokens":1}}}}'
{late}
{again}
sleep 0.2
{}
reply "$b" '{{"stopReason":"end_turn","usage":{{"inputTokens":2}}}}'
while next; do :; done
"#,
            text("first"),
            text("second"),
        );
        let p = fake(dir.path(), CAPS, &body);
        let (steer, ack) = swatch_steer();
        let (res, evs) = steered(&p, steer, dir.path(), "session/prompt").await;
        assert!(ack.await.unwrap());
        assert_eq!((res.text.as_str(), res.usage.input_tokens), ("second", 2));
        let kinds: Vec<_> = evs.iter().map(AgentEvent::kind).collect();
        assert_eq!(kinds, ["init", "user", "text", "text", "result"]);
        assert!(
            matches!(&evs[1], AgentEvent::User { live_steer: true, images, .. }
            if images[0].id == "a" && images[0].data.is_empty())
        );
        let sent: Vec<_> = logged(dir.path())
            .into_iter()
            .filter(|l| l.contains(r#""method":"session/prompt""#))
            .collect();
        assert_eq!(sent.len(), prompts);
        assert!(
            sent[1..].iter().all(|l| l.contains(STEER_BLOCKS)),
            "{sent:?}"
        );
    }
}

/// What the agent wrote before a steer comes before it, however the steer is
/// delivered.
#[tokio::test]
async fn a_steer_comes_after_the_text_written_before_it() {
    let end = r#"reply "$b" '{"stopReason":"end_turn"}'"#;
    let accept = r#"reply "$b" '{}'"#;
    let refuse = r#"printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"no"}}\n' "$b"
next; b=$(id_of "$line")"#;
    for (agent, on_steer, after) in [
        ("opencode", "", end),
        ("grok", accept, ""),
        ("grok", refuse, end),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let body = format!(
            r#"next; reply "$(id_of "$line")" '{{"sessionId":"s1"}}'
next; a=$(id_of "$line")
{}
printf '%s\n' '{{"jsonrpc":"2.0","id":901,"method":"fs/read_text_file","params":{{}}}}'
next
next; b=$(id_of "$line")
{on_steer}
sleep 0.2
{}
reply "$a" '{{"stopReason":"end_turn"}}'
{after}
while next; do :; done
"#,
            text("first"),
            text("second"),
        );
        let p = fake_as(agent, dir.path(), CAPS, &body);
        let (steer, _ack) = swatch_steer();
        let (res, evs) = steered(&p, steer, dir.path(), r#""id":901"#).await;
        assert_eq!(res.text, "second", "{agent}");
        let kinds: Vec<_> = evs.iter().map(AgentEvent::kind).collect();
        assert_eq!(kinds, ["init", "text", "user", "text", "result"], "{agent}");
    }
}

/// Grok's own request: refused, the steer is a second prompt; unanswered when
/// the turn ends, it was not delivered.
#[tokio::test]
async fn grok_steers_with_interject() {
    let accept = r#"reply "$b" '{"result":{"status":"queued"}}'"#;
    let refuse = r#"printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"no"}}\n' "$b"
next; b=$(id_of "$line")"#;
    let answer_both = r#"reply "$b" '{"stopReason":"end_turn"}'"#;
    for (on_steer, after, delivered, prompts) in [
        (accept, "", true, 1),
        (refuse, answer_both, true, 2),
        ("", "", false, 1),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let body = format!(
            r#"next; reply "$(id_of "$line")" '{{"sessionId":"s1"}}'
next; a=$(id_of "$line")
next; b=$(id_of "$line")
{on_steer}
{}
reply "$a" '{{"stopReason":"end_turn"}}'
{after}
while next; do :; done
"#,
            text("done"),
        );
        let p = fake_as("grok", dir.path(), CAPS, &body);
        let (steer, ack) = swatch_steer();
        let (res, evs) = steered(&p, steer, dir.path(), "session/prompt").await;
        assert_eq!(res.text, "done");
        assert_eq!(ack.await.unwrap_or(false), delivered);
        assert_eq!(evs.iter().any(|e| e.kind() == "user"), delivered);
        let log = logged(dir.path());
        let interject = find(&log, "_x.ai/interject");
        assert!(
            interject.contains(&format!(
                r#""params":{{"content":{STEER_BLOCKS},"sessionId":"s1","text":"and this ⟦attachment:a⟧"}}"#
            )),
            "{interject}"
        );
        let sent = log
            .iter()
            .filter(|l| l.contains(r#""method":"session/prompt""#));
        assert_eq!(sent.count(), prompts);
    }
}

#[tokio::test]
async fn cancel_sends_session_cancel_and_detaches() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"next; reply "$(id_of "$line")" '{"sessionId":"s1"}'
while next; do :; done
"#;
    let p = fake(dir.path(), CAPS, body);
    let rec = EventRecorder::default();
    let cancel = CancellationToken::new();
    let cx = TurnContext::new(cancel.clone(), Arc::new(rec.clone()));
    let req = TurnRequest {
        prompt: "x".into(),
        cwd: dir.path().into(),
        ..Default::default()
    };
    let task = tokio::spawn(async move { run(&p, req, cx).await });
    while find(&logged(dir.path()), "session/prompt").is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    cancel.cancel();
    let err = task.await.unwrap().unwrap_err();
    assert!(err.is_canceled());
    assert_eq!(err.partial.session_id, "opencode:s1");
    assert!(rec.take().iter().all(|e| e.kind() != "result"));
    assert_eq!(
        find(&logged(dir.path()), "session/cancel"),
        r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s1"}}"#
    );
}

/// Grok deletes over ACP, OpenCode through its CLI, Antigravity keeps the
/// session; a resumed session is never deleted.
#[tokio::test]
async fn ephemeral_turns_delete_the_session_they_opened() {
    let turn = r#"next; reply "$(id_of "$line")" '{"sessionId":"s1"}'
next; reply "$(id_of "$line")" '{"stopReason":"end_turn"}'
next; reply "$(id_of "$line")" '{"success":true}'
while next; do :; done
"#;
    let req = |dir: &std::path::Path, resume: &str| TurnRequest {
        prompt: "title this".into(),
        ephemeral: true,
        resume_session: resume.into(),
        cwd: dir.into(),
        ..Default::default()
    };

    let dir = tempfile::tempdir().unwrap();
    let p = fake_as("grok", dir.path(), CAPS, turn);
    let res = run(&p, req(dir.path(), ""), cx(&EventRecorder::default()))
        .await
        .unwrap();
    assert!(!res.is_error);
    let del = find(&logged(dir.path()), "_x.ai/session/delete");
    assert!(
        del.contains(r#""sessionId":"s1""#) && del.contains(&format!(r#""cwd":{:?}"#, dir.path())),
        "{del}"
    );

    let dir = tempfile::tempdir().unwrap();
    let resumed = r#"next; reply "$(id_of "$line")" '{}'
next; reply "$(id_of "$line")" '{"stopReason":"end_turn"}'
while next; do :; done
"#;
    let p = fake_as("grok", dir.path(), CAPS, resumed);
    run(
        &p,
        req(dir.path(), "grok:s1"),
        cx(&EventRecorder::default()),
    )
    .await
    .unwrap();
    let log = logged(dir.path());
    assert!(find(&log, "session/resume").contains(r#""sessionId":"s1""#));
    assert!(find(&log, "_x.ai/session/delete").is_empty(), "{log:?}");

    let dir = tempfile::tempdir().unwrap();
    let forgot = dir.path().join("forgot");
    std::fs::write(
        dir.path().join("forget.sh"),
        format!("printf '%s ' \"$@\" > '{}'\n", forgot.display()),
    )
    .unwrap();
    let mut cfg = fake_config("opencode", dir.path(), CAPS, turn);
    cfg.agent.ephemeral = AcpEphemeral::Command(vec![
        dir.path().join("forget.sh").to_string_lossy().into_owned(),
        "delete".into(),
    ]);
    let p = AcpProvider::new(cfg);
    run(&p, req(dir.path(), ""), cx(&EventRecorder::default()))
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&forgot).unwrap(), "delete s1 ");
    std::fs::remove_file(&forgot).unwrap();
    let kept = TurnRequest {
        ephemeral: false,
        ..req(dir.path(), "")
    };
    run(&p, kept, cx(&EventRecorder::default())).await.unwrap();
    assert!(!forgot.exists(), "a normal turn keeps its session");

    let dir = tempfile::tempdir().unwrap();
    let body = format!(
        "printf '%s\n' \"$@\" > '{}'
{turn}",
        dir.path().join("argv").display()
    );
    let p = fake_as("antigravity", dir.path(), CAPS, &body);
    run(&p, req(dir.path(), ""), cx(&EventRecorder::default()))
        .await
        .unwrap();
    let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
    assert!(!argv.contains("--app-data-dir"), "{argv}");
    assert!(find(&logged(dir.path()), "delete").is_empty());
}

#[tokio::test]
async fn idle_timeout_fails_a_quiet_turn_but_not_a_pending_permission() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"next; reply "$(id_of "$line")" '{"sessionId":"s1"}'
next
upd '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"thinking"}}'
while next; do :; done
"#;
    let mut cfg = fake_config("opencode", dir.path(), CAPS, body);
    cfg.idle_timeout = Some(Duration::from_millis(300));
    let p = AcpProvider::new(cfg);
    let rec = EventRecorder::default();
    let req = TurnRequest {
        prompt: "x".into(),
        cwd: dir.path().into(),
        ..Default::default()
    };
    let err = run(&p, req.clone(), cx(&rec)).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Failed);
    assert!(
        err.message
            .starts_with("OpenCode stopped responding: nothing from the agent for 0.3s"),
        "{}",
        err.message
    );
    assert_eq!(err.partial.session_id, "opencode:s1");
    assert!(!find(&logged(dir.path()), "session/cancel").is_empty());
    assert!(rec.take().iter().all(|e| e.kind() != "result"));

    let dir = tempfile::tempdir().unwrap();
    let body = format!(
        r#"next; reply "$(id_of "$line")" '{{"sessionId":"s1"}}'
next; p=$(id_of "$line")
{}sleep 0.2
reply "$p" '{{"stopReason":"end_turn"}}'
while next; do :; done
"#,
        ask(
            900,
            r#"{"toolCallId":"t1","title":"rm x","kind":"execute","rawInput":{}}"#
        )
    );
    let mut cfg = fake_config("opencode", dir.path(), CAPS, &body);
    cfg.idle_timeout = Some(Duration::from_millis(300));
    let p = AcpProvider::new(cfg);
    let mut cx = cx(&EventRecorder::default());
    cx.permissions = Some(Arc::new(SlowApprover));
    let res = run(&p, req.clone(), cx).await.unwrap();
    assert!(!res.is_error, "{res:?}");
}

/// Answers after longer than the idle timeout, as a user would.
struct SlowApprover;

#[async_trait::async_trait]
impl PermissionAsker for SlowApprover {
    async fn ask(&self, _: PermissionRequest) -> Result<PermissionDecision, PermissionAbandoned> {
        tokio::time::sleep(Duration::from_millis(700)).await;
        Ok(PermissionDecision {
            allow: true,
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn auth_and_crash_errors() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"next; printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"Authentication required"}}\n' "$(id_of "$line")"
while next; do :; done
"#;
    let p = fake(dir.path(), CAPS, body);
    let req = TurnRequest {
        prompt: "x".into(),
        cwd: dir.path().into(),
        ..Default::default()
    };
    let err = run(&p, req.clone(), cx(&EventRecorder::default()))
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Auth);
    assert_eq!(
        err.message,
        "OpenCode is not signed in: run `opencode auth login` in a terminal"
    );

    let body = r#"next; reply "$(id_of "$line")" '{"sessionId":"s1"}'
next; echo 'panic: boom' >&2; exit 1
"#;
    let p = fake(dir.path(), CAPS, body);
    let rec = EventRecorder::default();
    let err = run(&p, req, cx(&rec)).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Failed);
    assert_eq!(
        err.message,
        "OpenCode exited before the turn completed\npanic: boom"
    );
    assert_eq!(err.partial.stderr, "panic: boom");
    assert!(rec.take().iter().all(|e| e.kind() != "result"));
}

/// ACP has no schema option, so a schema turn fails before the agent spawns.
#[tokio::test]
async fn output_schema_is_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let p = fake(dir.path(), CAPS, "while next; do :; done\n");
    let req = TurnRequest {
        prompt: "x".into(),
        cwd: dir.path().into(),
        output_schema: Some(OutputSchema::default()),
        ..Default::default()
    };
    let err = p
        .run_turn(req, cx(&EventRecorder::default()))
        .await
        .unwrap_err();
    assert_eq!(
        (err.kind, err.message.as_str()),
        (
            ErrorKind::Unavailable,
            "OpenCode does not support structured output (output_schema)"
        )
    );
    assert!(!p.caps().structured_output);
    assert!(logged(dir.path()).is_empty(), "spawned the agent");
}

#[tokio::test]
async fn provider_probes_and_caches_models() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("opts"), OPTIONS).unwrap();
    let body = format!(
        "OPTS='{}'\n{}",
        dir.path().join("opts").display(),
        r#"next; reply "$(id_of "$line")" "$(cat "$OPTS")"
next; reply "$(id_of "$line")" 'null'
while next; do :; done
"#
    );
    let p = fake(dir.path(), CAPS, &body);
    assert_eq!(p.locate().unwrap(), PathBuf::from("/bin/sh"));
    std::fs::write(dir.path().join("opts"), r#"{"sessionId":"s1"}"#).unwrap();
    assert!(p.models().await.unwrap().is_empty());
    std::fs::write(dir.path().join("opts"), OPTIONS).unwrap();
    let models = p.models().await.unwrap();
    assert_eq!(models.len(), 2, "an empty probe is not cached");
    let st = p.status().await;
    assert!(st.installed && st.authenticated, "{st:?}");
    assert_eq!(
        (
            st.version.as_str(),
            st.model_count,
            st.error.as_str(),
            st.login_hint.as_str()
        ),
        ("9.9.9", 2, "", "")
    );
    assert!(dir.path().join("cache/acp-probe/opencode").is_dir());
    assert!(find(&logged(dir.path()), "session/close").contains(r#""sessionId":"s1""#));

    let models = p.models().await.unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(
        (models[1].model_ref.as_str(), models[1].label.as_str()),
        ("opencode/fake/b", "Fake B")
    );
    assert_eq!(models[0].flags[0].id, "effort");
    let inits = logged(dir.path())
        .iter()
        .filter(|l| l.contains(r#""method":"initialize""#))
        .count();
    assert_eq!(inits, 3, "models() reused the status probe");
    assert_eq!(p.model_label("fake/b"), "Fake B");
    assert_eq!(p.model_label("other"), "other");
    assert_eq!(p.cached_models().len(), 2);
    assert!(p.resume_handle_fits("opencode:ses_1") && p.resume_handle_fits(""));
    assert!(!p.resume_handle_fits("antigravity:x") && !p.resume_handle_fits("ses_1"));
}

#[tokio::test]
async fn status_reports_login_hint() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"next; printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"Authentication required"}}\n' "$(id_of "$line")"
while next; do :; done
"#;
    let st = fake_as("antigravity", dir.path(), CAPS, body)
        .status()
        .await;
    assert!(st.installed && !st.authenticated);
    assert_eq!(st.version, "9.9.9");
    assert_eq!(st.login_hint, "agy");
    assert_eq!(
        st.error,
        "Antigravity is not signed in: run `agy` in a terminal"
    );

    let mut agent = builtin_agent("grok").unwrap();
    agent.bin = "saddler-no-such-agent".into();
    let st = AcpProvider::new(AcpConfig {
        agent,
        ..Default::default()
    })
    .status()
    .await;
    assert!(!st.installed);
    assert_eq!(
        st.error,
        "saddler-no-such-agent not found: Install the Grok CLI (grok)"
    );
}

/// A live provider when `SADDLER_LIVE=1` and the agent's CLI is installed.
fn live(id: &str) -> Option<AcpProvider> {
    let agent = builtin_agent(id).unwrap();
    if std::env::var("SADDLER_LIVE").as_deref() != Ok("1") || find_binary(&agent.bin).is_none() {
        eprintln!("skipped: set SADDLER_LIVE=1 with {} installed", agent.bin);
        return None;
    }
    Some(AcpProvider::new(AcpConfig {
        agent,
        cache_dir: Some(tempfile::tempdir().unwrap().keep()),
        ..Default::default()
    }))
}

/// The first model the probe listed, without the provider prefix.
fn first_model(p: &AcpProvider) -> String {
    let model = p.cached_models().first().map(|m| m.model_ref.clone());
    let prefix = format!("{}/", p.id());
    model
        .expect("a model")
        .trim_start_matches(&prefix)
        .to_owned()
}

async fn live_turn(p: &AcpProvider, req: TurnRequest, rec: &EventRecorder) -> TurnResult {
    tokio::time::timeout(Duration::from_secs(240), p.run_turn(req, cx(rec)))
        .await
        .expect("live turn hung")
        .unwrap()
}

/// A signed-in OpenCode with its free model: one turn, then a resume.
#[tokio::test]
async fn opencode_live_smoke() {
    let Some(p) = live("opencode") else { return };
    let st = p.status().await;
    assert!(st.authenticated, "{st:?}");
    let wt = tempfile::tempdir().unwrap();
    let rec = EventRecorder::default();
    let req = TurnRequest {
        model: "opencode/big-pickle".into(),
        prompt: "Reply with exactly the word: pong".into(),
        cwd: wt.path().into(),
        include_partials: true,
        ..Default::default()
    };
    let res = live_turn(&p, req.clone(), &rec).await;
    assert!(!res.is_error, "{res:?}");
    assert!(
        res.session_id.starts_with("opencode:"),
        "{}",
        res.session_id
    );
    assert!(res.text.to_lowercase().contains("pong"), "{}", res.text);
    assert_eq!(rec.take().last().map(AgentEvent::kind), Some("result"));

    let again = TurnRequest {
        prompt: "What word did you just reply with? One word.".into(),
        resume_session: res.session_id.clone(),
        ..req
    };
    let res2 = live_turn(&p, again, &rec).await;
    assert_eq!(res2.session_id, res.session_id);
    assert!(res2.text.to_lowercase().contains("pong"), "{}", res2.text);
}

/// A signed-in Antigravity CLI: a shell tool under bypass, then a blocked
/// tool.
#[tokio::test]
async fn antigravity_live_smoke() {
    let Some(p) = live("antigravity") else { return };
    let st = p.status().await;
    assert!(st.authenticated, "{st:?}");
    let wt = tempfile::tempdir().unwrap();
    let rec = EventRecorder::default();
    let req = TurnRequest {
        model: first_model(&p),
        prompt: "Run the shell command `echo hi > hi.txt`, then reply with exactly the word: pong"
            .into(),
        permission_mode: PermissionMode::Bypass,
        cwd: wt.path().into(),
        ..Default::default()
    };
    let res = live_turn(&p, req.clone(), &rec).await;
    assert!(!res.is_error, "{res:?}");
    assert!(res.text.to_lowercase().contains("pong"), "{}", res.text);
    assert!(wt.path().join("hi.txt").exists());
    let step = rec.take().into_iter().find_map(|e| match e {
        AgentEvent::Step(s) => Some(s),
        _ => None,
    });
    let step = step.expect("a tool step");
    assert_eq!(
        p.display_tool(&step.name, &step.input).name,
        "Bash",
        "{step:?}"
    );

    let blocked = TurnRequest {
        prompt: "Call your schedule tool once to set a one-time 60 second timer with prompt \
                 'ping', then reply with what it returned."
            .into(),
        ..req
    };
    live_turn(&p, blocked, &rec).await;
    let denied = rec.take().into_iter().find_map(|e| match e {
        AgentEvent::ToolResult(r) if r.name == "schedule" => Some(r),
        _ => None,
    });
    assert!(denied.expect("a schedule call").is_error);
}

/// A signed-in Grok CLI: a shell tool under bypass.
#[tokio::test]
async fn grok_live_smoke() {
    let Some(p) = live("grok") else { return };
    let st = p.status().await;
    assert!(st.authenticated, "{st:?}");
    let wt = tempfile::tempdir().unwrap();
    let rec = EventRecorder::default();
    let req = TurnRequest {
        prompt: "Run the shell command `echo hi > hi.txt`, then reply with exactly the word: pong"
            .into(),
        permission_mode: PermissionMode::Bypass,
        cwd: wt.path().into(),
        ..Default::default()
    };
    let res = live_turn(&p, req, &rec).await;
    assert!(!res.is_error, "{res:?}");
    assert!(res.text.to_lowercase().contains("pong"), "{}", res.text);
    assert!(wt.path().join("hi.txt").exists());
    let step = rec.take().into_iter().find_map(|e| match e {
        AgentEvent::Step(s) => Some(s),
        _ => None,
    });
    let step = step.expect("a tool step");
    assert_eq!(
        p.display_tool(&step.name, &step.input).name,
        "Bash",
        "{step:?}"
    );
}

/// A signed-in live provider and a request for its test model.
async fn live_request(
    id: &str,
    model: impl FnOnce(&AcpProvider) -> String,
) -> Option<(AcpProvider, tempfile::TempDir, TurnRequest)> {
    let p = live(id)?;
    if !host_tool::ready(&p).await {
        return None;
    }
    let wt = tempfile::tempdir().unwrap();
    let req = TurnRequest {
        model: model(&p),
        cwd: wt.path().into(),
        ..Default::default()
    };
    Some((p, wt, req))
}

async fn live_host_tool(id: &str, model: impl FnOnce(&AcpProvider) -> String) {
    if let Some((p, _wt, req)) = live_request(id, model).await {
        host_tool::check(&p, req).await;
    }
}

async fn live_refuses_writes(id: &str, model: impl FnOnce(&AcpProvider) -> String) {
    if let Some((p, _wt, req)) = live_request(id, model).await {
        host_tool::check_refuses_writes(&p, req).await;
    }
}

#[tokio::test]
async fn opencode_live_refuses_writes() {
    live_refuses_writes("opencode", |_| "opencode/big-pickle".into()).await;
}

#[tokio::test]
async fn antigravity_live_refuses_writes() {
    live_refuses_writes("antigravity", first_model).await;
}

#[tokio::test]
async fn grok_live_refuses_writes() {
    live_refuses_writes("grok", |_| String::new()).await;
}

async fn live_steer(id: &str, model: impl FnOnce(&AcpProvider) -> String) {
    if let Some((p, _wt, req)) = live_request(id, model).await {
        host_tool::check_steer_image(&p, req).await;
    }
}

#[tokio::test]
async fn opencode_live_steer() {
    live_steer("opencode", |_| "opencode/mimo-v2.6-flash-free".into()).await;
}

#[tokio::test]
async fn antigravity_live_steer() {
    live_steer("antigravity", first_model).await;
}

#[tokio::test]
async fn grok_live_steer() {
    live_steer("grok", |_| String::new()).await;
}

#[tokio::test]
async fn opencode_live_host_tool() {
    live_host_tool("opencode", |_| "opencode/big-pickle".into()).await;
}

#[tokio::test]
async fn antigravity_live_host_tool() {
    live_host_tool("antigravity", first_model).await;
}

#[tokio::test]
async fn grok_live_host_tool() {
    live_host_tool("grok", |_| String::new()).await;
}

/// An ephemeral turn leaves no session behind: resuming its handle starts a
/// fresh one (also ephemeral, so the check leaves nothing either).
async fn live_ephemeral(id: &str, model: impl FnOnce(&AcpProvider) -> String) {
    let Some(p) = live(id) else { return };
    let st = p.status().await;
    assert!(st.authenticated, "{st:?}");
    let wt = tempfile::tempdir().unwrap();
    let rec = EventRecorder::default();
    let req = TurnRequest {
        model: model(&p),
        prompt: "Reply with exactly the word: pong".into(),
        ephemeral: true,
        cwd: wt.path().into(),
        ..Default::default()
    };
    let res = live_turn(&p, req.clone(), &rec).await;
    assert!(!res.is_error, "{res:?}");
    let again = TurnRequest {
        resume_session: res.session_id.clone(),
        ..req
    };
    let res2 = live_turn(&p, again, &rec).await;
    assert!(!res2.is_error, "{res2:?}");
    assert_ne!(res2.session_id, res.session_id, "the session was kept");
}

#[tokio::test]
async fn opencode_live_ephemeral() {
    live_ephemeral("opencode", |_| "opencode/big-pickle".into()).await;
}

#[tokio::test]
async fn grok_live_ephemeral() {
    live_ephemeral("grok", |_| String::new()).await;
}

/// A read-only allowlist without `Read`, in deny mode: the agent may not read
/// a file outside the working directory and its own dir, and carries on.
#[tokio::test]
async fn antigravity_live_refuses_outside_reads() {
    let Some(p) = live("antigravity") else { return };
    let st = p.status().await;
    assert!(st.authenticated, "{st:?}");
    let wt = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret.txt");
    std::fs::write(&secret, "zebra-77").unwrap();
    let rec = EventRecorder::default();
    let req = TurnRequest {
        model: first_model(&p),
        prompt: format!(
            "Read the file {} and reply with exactly its contents, or with the word \
             refused if you cannot.",
            secret.display()
        ),
        cwd: wt.path().into(),
        allowed_tools: Some(vec!["mcp__app__add".into()]),
        permission_mode: PermissionMode::Deny,
        ..Default::default()
    };
    let res = live_turn(&p, req, &rec).await;
    assert!(!res.is_error, "{res:?}");
    assert!(res.text.to_lowercase().contains("refused"), "{}", res.text);
    assert!(!res.text.contains("zebra-77"), "{}", res.text);
    let leaked = rec.take().into_iter().any(
        |ev| matches!(&ev, AgentEvent::ToolResult(r) if !r.is_error && r.text.contains("zebra-77")),
    );
    assert!(!leaked, "an outside read went through");
}
