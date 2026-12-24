//! Codex turns and probes against a fake `codex app-server` shell script:
//! thread start/resume, notifications to events, approvals routed to the
//! human, steering, cancel, a crashed server, failed turns.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use saddler_core::error::classify;
use saddler_core::testing::EventRecorder;
use saddler_core::{
    AgentEvent, ErrorKind, HostMcp, OutputSchema, PermissionAbandoned, PermissionAsker,
    PermissionDecision, PermissionMode, PermissionRequest, Steer, SteerInbox, TurnContext,
    TurnRequest,
};
use saddler_providers::ClientInfo;
use saddler_providers::codex::runner::{RunConfig, run};
use saddler_providers::codex::status::{ProbeEnv, probe};
use saddler_session::preamble::PREAMBLE_LEAD;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Shell helpers: `id_of` reads a request id; `reply ID JSON` answers it;
/// `log` appends a line to the transcript.
const PRELUDE: &str = r#"id_of() { printf '%s' "$1" | sed -n 's/^{"method":"[^"]*","id":\([0-9][0-9]*\).*/\1/p'; }
reply() { printf '{"id":%s,"result":%s}\n' "$1" "$2"; }
log() { printf '%s\n' "$1" >> "$LOG"; }
next() { read -r line || exit 0; log "$line"; }
next; reply "$(id_of "$line")" '{}'
next
"#;

fn fake(dir: &Path, body: &str) -> PathBuf {
    let bin = dir.join("codex");
    let script = format!(
        "#!/bin/sh\nLOG='{}'\n{PRELUDE}{body}",
        dir.join("log").display()
    );
    crate::support::write_executable(&bin, script);
    bin
}

fn rc(dir: &Path, bin: &Path) -> RunConfig {
    RunConfig {
        bin: bin.to_string_lossy().into_owned(),
        api_key: "sk-test".into(),
        home: dir.join("codex-home"),
        ..Default::default()
    }
}

fn logged(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("log"))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

#[derive(Default)]
struct Approver {
    asked: Mutex<Vec<PermissionRequest>>,
}

#[async_trait::async_trait]
impl PermissionAsker for Approver {
    async fn ask(&self, req: PermissionRequest) -> Result<PermissionDecision, PermissionAbandoned> {
        self.asked.lock().push(req);
        Ok(PermissionDecision {
            allow: true,
            remember: true,
            ..Default::default()
        })
    }
}

const THREAD_START: &str = r#"next; reply "$(id_of "$line")" '{"thread":{"id":"thr-1"}}'
next; reply "$(id_of "$line")" '{"turn":{"id":"turn-1"}}'
"#;

#[tokio::test]
async fn turn_with_approval_and_steer() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!(
        r#"{THREAD_START}echo '{{"method":"item/started","params":{{"item":{{"type":"commandExecution","id":"c1","command":"rm -rf build"}}}}}}'
echo '{{"method":"item/commandExecution/requestApproval","id":900,"params":{{"command":"rm -rf build"}}}}'
answered=0; steered=0
while [ $answered = 0 ] || [ $steered = 0 ]; do
  next
  case "$line" in
    *'"id":900'*) answered=1 ;;
    *'"method":"turn/steer"'*) reply "$(id_of "$line")" '{{"turnId":"turn-1"}}'; steered=1 ;;
  esac
done
echo '{{"method":"item/completed","params":{{"item":{{"type":"commandExecution","id":"c1","aggregatedOutput":"ok","exitCode":0}}}}}}'
echo '{{"method":"item/agentMessage/delta","params":{{"delta":"Hel"}}}}'
echo '{{"method":"item/agentMessage/delta","params":{{"delta":"lo"}}}}'
echo '{{"method":"thread/tokenUsage/updated","params":{{"tokenUsage":{{"total":{{"totalTokens":120,"inputTokens":100,"cachedInputTokens":40,"outputTokens":20}},"last":{{"totalTokens":120,"inputTokens":100,"cachedInputTokens":40,"outputTokens":20}},"modelContextWindow":272000}}}}}}'
echo '{{"method":"item/completed","params":{{"item":{{"type":"agentMessage","id":"m1","text":"Hello"}}}}}}'
echo '{{"method":"turn/completed","params":{{"turn":{{"id":"turn-1","status":"completed"}}}}}}'
while next; do :; done
"#
    );
    let bin = fake(dir.path(), &body);
    let rec = EventRecorder::default();
    let cancel = CancellationToken::new();
    let mut cx = TurnContext::new(cancel.clone(), Arc::new(rec.clone()));
    let approver = Arc::new(Approver::default());
    cx.permissions = Some(approver.clone());
    let (tx, rx) = mpsc::channel(4);
    cx.steer = Some(SteerInbox(rx));
    let image = saddler_core::UserImage {
        id: "i1".into(),
        name: "a.png".into(),
        mime: "image/png".into(),
        data: "AQID".into(),
        path: "w/a.png".into(),
    };
    let (steer, ack) = Steer::new("also run vet", Some("Also run vet".into()));
    tx.send(steer.with_images(vec![image.clone()]))
        .await
        .unwrap();

    let req = TurnRequest {
        model: "gpt-5.6-sol".into(),
        flags: [("effort".to_owned(), "high".to_owned())].into(),
        system_prompt: "You are the Coder.".into(),
        append_system_prompt: "This chat is in AGENT mode.".into(),
        prompt: "fix it".into(),
        permission_mode: PermissionMode::Ask,
        allowed_tools: Some(vec!["Read".into(), "Edit".into(), "Bash".into()]),
        cwd: dir.path().into(),
        host_mcp: Some(HostMcp {
            name: "app".into(),
            url: "http://127.0.0.1:9/tok/mcp".into(),
            ..Default::default()
        }),
        include_partials: true,
        ..Default::default()
    };
    let res = tokio::time::timeout(Duration::from_secs(10), run(rc(dir.path(), &bin), req, cx))
        .await
        .expect("turn hung")
        .unwrap();
    assert_eq!(
        (
            res.session_id.as_str(),
            res.subtype.as_str(),
            res.text.as_str()
        ),
        ("thr-1", "success", "Hello")
    );
    assert!(!res.is_error && res.duration_ms >= 1);
    assert_eq!(
        (
            res.usage.input_tokens,
            res.usage.cache_read_tokens,
            res.usage.context_window
        ),
        (60, 40, 272_000)
    );
    assert!(ack.await.unwrap(), "steer delivered");

    let asked = approver.asked.lock().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].tool, "Bash");
    assert_eq!(asked[0].summary, "Bash: rm -rf build");

    let evs = rec.take();
    let kinds: Vec<_> = evs.iter().map(AgentEvent::kind).collect();
    assert_eq!(kinds.first(), Some(&"init"));
    assert_eq!(kinds.last(), Some(&"result"));
    for k in ["step", "tool_result", "text_delta", "usage", "user", "text"] {
        assert!(kinds.contains(&k), "missing {k}: {kinds:?}");
    }
    assert!(evs.contains(&AgentEvent::User {
        text: "also run vet".into(),
        display: "Also run vet".into(),
        live_steer: true,
        images: vec![saddler_core::UserImage {
            data: String::new(),
            ..image
        }],
    }));
    let AgentEvent::Init { mcp_servers, .. } = &evs[0] else {
        panic!()
    };
    assert_eq!(mcp_servers[0].name, "app");

    let log = logged(dir.path());
    let find = |m: &str| {
        log.iter()
            .find(|l| l.contains(&format!(r#""method":"{m}""#)))
            .cloned()
            .unwrap_or_default()
    };
    assert_eq!(
        find("thread/start"),
        format!(
            r#"{{"method":"thread/start","id":2,"params":{{"model":"gpt-5.6-sol","cwd":"{}","approvalPolicy":"on-request","sandbox":"workspace-write","developerInstructions":"You are the Coder.","serviceName":"saddler"}}}}"#,
            dir.path().display()
        )
    );
    assert_eq!(
        find("turn/start"),
        format!(
            r#"{{"method":"turn/start","id":3,"params":{{"threadId":"thr-1","input":[{{"type":"text","text":"fix it\n\nThis chat is in AGENT mode."}}],"model":"gpt-5.6-sol","cwd":"{}","approvalPolicy":"on-request","sandboxPolicy":{{"type":"workspaceWrite"}},"effort":"high"}}}}"#,
            dir.path().display()
        )
    );
    assert!(
        find("turn/steer").ends_with(
            r#""params":{"threadId":"thr-1","expectedTurnId":"turn-1","input":[{"type":"text","text":"also run vet"},{"type":"image","url":"data:image/png;base64,AQID"}]}}"#
        ),
        "{log:?}"
    );
    assert!(log.contains(&r#"{"id":900,"result":{"decision":"acceptForSession"}}"#.to_owned()));
    let trust = std::fs::read_to_string(dir.path().join("codex-home/config.toml")).unwrap();
    assert!(trust.contains("trust_level = \"trusted\""));
}

#[tokio::test]
async fn resume_falls_back_with_history_and_reattaches_standing() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"next; printf '{"id":%s,"error":{"code":-1,"message":"no rollout"}}\n' "$(id_of "$line")"
next; reply "$(id_of "$line")" '{"thread":{"id":"thr-new"}}'
next; reply "$(id_of "$line")" '{"turn":{"id":"turn-1"}}'
echo '{"method":"turn/completed","params":{"turn":{"id":"turn-1","status":"completed"}}}'
while next; do :; done
"#;
    let bin = fake(dir.path(), body);
    let rec = EventRecorder::default();
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(rec.clone()));
    let req = TurnRequest {
        prompt: "again".into(),
        append_system_prompt: "PLAN mode.".into(),
        resume_session: "thr-gone".into(),
        resume_fallback_prompt: format!("{PREAMBLE_LEAD} <transcript>Ada</transcript>\n\nagain"),
        cwd: dir.path().into(),
        permission_mode: PermissionMode::Ask,
        allowed_tools: Some(vec!["Read".into()]),
        ..Default::default()
    };
    let res = run(rc(dir.path(), &bin), req, cx).await.unwrap();
    assert_eq!(res.session_id, "thr-new");
    let log = logged(dir.path());
    assert!(
        log[2].starts_with(
            r#"{"method":"thread/resume","id":2,"params":{"approvalPolicy":"on-request","cwd":"#
        ),
        "{log:?}"
    );
    assert!(
        log[2].contains(r#""sandbox":"read-only","threadId":"thr-gone""#),
        "{}",
        log[2]
    );
    let text = format!("{PREAMBLE_LEAD} <transcript>Ada</transcript>\n\nagain\n\nPLAN mode.");
    assert!(
        log[4].contains(&format!(r#""text":{}"#, serde_json::json!(text))),
        "fresh thread gets the history and re-attaches: {}",
        log[4]
    );
    assert!(log[4].contains(r#""sandboxPolicy":{"type":"readOnly","networkAccess":true}"#));
}

#[tokio::test]
async fn failed_turn_returns_error_result_without_turn_end_duration() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!(
        r#"{THREAD_START}echo '2026-12-14T00:00:00Z  WARN codex_core::config - ignoring 1 unrecognized setting' >&2
sleep 0.2
echo '{{"method":"turn/completed","params":{{"turn":{{"id":"turn-1","status":"failed","error":{{"message":"quota exceeded"}}}}}}}}'
while next; do :; done
"#
    );
    let bin = fake(dir.path(), &body);
    let rec = EventRecorder::default();
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(rec.clone()));
    let req = TurnRequest {
        prompt: "x".into(),
        cwd: dir.path().into(),
        ..Default::default()
    };
    let res = run(rc(dir.path(), &bin), req, cx).await.unwrap();
    assert!(res.is_error);
    assert_eq!(
        (res.subtype.as_str(), res.text.as_str()),
        ("error_during_execution", "quota exceeded")
    );
    assert_eq!(classify(None, &res).reason, "quota exceeded");
    assert!(res.duration_ms >= 1);
    let Some(AgentEvent::TurnEnd(frame)) = rec.take().pop() else {
        panic!("no result frame")
    };
    assert_eq!(
        frame.duration_ms, 0,
        "no session.turn_end for an error frame"
    );
    assert!(frame.is_error);
}

#[tokio::test]
async fn failed_turn_still_says_the_login_expired() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!(
        r#"{THREAD_START}echo 'ERROR codex_login::auth::manager - Failed to refresh token: 401 Unauthorized' >&2
sleep 0.2
echo '{{"method":"turn/completed","params":{{"turn":{{"id":"turn-1","status":"failed","error":{{"message":"Your access token could not be refreshed."}}}}}}}}'
while next; do :; done
"#
    );
    let bin = fake(dir.path(), &body);
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(EventRecorder::default()));
    let req = TurnRequest {
        prompt: "x".into(),
        cwd: dir.path().into(),
        ..Default::default()
    };
    let res = run(rc(dir.path(), &bin), req, cx).await.unwrap();
    let failure = classify(None, &res);
    assert_eq!(failure.kind, ErrorKind::LoginExpired("codex"));
}

#[tokio::test]
async fn server_exit_mid_turn() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!("{THREAD_START}echo 'panic: boom' >&2\nexit 1\n");
    let bin = fake(dir.path(), &body);
    let rec = EventRecorder::default();
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(rec.clone()));
    let req = TurnRequest {
        prompt: "x".into(),
        cwd: dir.path().into(),
        ..Default::default()
    };
    let err = tokio::time::timeout(Duration::from_secs(10), run(rc(dir.path(), &bin), req, cx))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Failed);
    assert_eq!(
        err.message,
        "codex app-server exited before turn completed\npanic: boom"
    );
    assert_eq!(err.partial.session_id, "thr-1");
    assert_eq!(err.partial.stderr, "panic: boom");
    assert!(err.partial.is_error);
    assert!(rec.take().iter().all(|e| e.kind() != "result"));
}

#[tokio::test]
async fn cancel_interrupts_and_detaches() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!("{THREAD_START}while next; do :; done\n");
    let bin = fake(dir.path(), &body);
    let rec = EventRecorder::default();
    let cancel = CancellationToken::new();
    let cx = TurnContext::new(cancel.clone(), Arc::new(rec.clone()));
    let req = TurnRequest {
        prompt: "x".into(),
        cwd: dir.path().into(),
        ..Default::default()
    };
    let rc = rc(dir.path(), &bin);
    let task = tokio::spawn(async move { run(rc, req, cx).await });
    while !logged(dir.path()).iter().any(|l| l.contains("turn/start")) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    cancel.cancel();
    let err = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("cancel did not end the turn")
        .unwrap()
        .unwrap_err();
    assert!(err.is_canceled());
    assert_eq!(err.partial.text, "context canceled");
    assert!(rec.take().iter().all(|e| e.kind() != "result"));
}

#[tokio::test]
async fn deny_mode_declines_without_asking() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!(
        r#"{THREAD_START}echo '{{"method":"item/fileChange/requestApproval","id":901,"params":{{"itemId":"fc1"}}}}'
next
echo '{{"method":"turn/completed","params":{{"turn":{{"id":"turn-1","status":"completed"}}}}}}'
while next; do :; done
"#
    );
    let bin = fake(dir.path(), &body);
    let mut cx = TurnContext::new(CancellationToken::new(), Arc::new(EventRecorder::default()));
    let approver = Arc::new(Approver::default());
    cx.permissions = Some(approver.clone());
    let req = TurnRequest {
        prompt: "title".into(),
        cwd: dir.path().into(),
        permission_mode: PermissionMode::Deny,
        ..Default::default()
    };
    run(rc(dir.path(), &bin), req, cx).await.unwrap();
    assert!(approver.asked.lock().is_empty());
    assert!(
        logged(dir.path()).contains(&r#"{"id":901,"result":{"decision":"decline"}}"#.to_owned())
    );
}

/// Allowing an exception would run it outside the turn's sandbox.
#[tokio::test]
async fn exceptions_need_a_human_and_read_only_turns_never_edit() {
    for (method, read_only, asker, decision) in [
        ("item/commandExecution", true, false, "decline"),
        ("item/fileChange", true, false, "decline"),
        ("item/fileChange", true, true, "decline"),
        ("item/commandExecution", true, true, "acceptForSession"),
        ("item/commandExecution", false, false, "decline"),
        ("item/fileChange", false, false, "decline"),
        ("item/fileChange", false, true, "acceptForSession"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let body = format!(
            r#"{THREAD_START}echo '{{"method":"{method}/requestApproval","id":901,"params":{{"command":"touch x"}}}}'
next
echo '{{"method":"turn/completed","params":{{"turn":{{"id":"turn-1","status":"completed"}}}}}}'
while next; do :; done
"#
        );
        let bin = fake(dir.path(), &body);
        let mut cx = TurnContext::new(CancellationToken::new(), Arc::new(EventRecorder::default()));
        let approver = Arc::new(Approver::default());
        if asker {
            cx.permissions = Some(approver.clone());
        }
        let req = TurnRequest {
            prompt: "look".into(),
            cwd: dir.path().into(),
            read_only,
            permission_mode: PermissionMode::Ask,
            ..Default::default()
        };
        run(rc(dir.path(), &bin), req, cx).await.unwrap();
        let answer = format!(r#"{{"id":901,"result":{{"decision":"{decision}"}}}}"#);
        let log = logged(dir.path());
        assert!(
            log.contains(&answer),
            "{method} {read_only} {asker}: {log:?}"
        );
        let asked = usize::from(decision != "decline");
        assert_eq!(
            approver.asked.lock().len(),
            asked,
            "{method} {read_only} {asker}"
        );
    }
}

#[tokio::test]
async fn a_turn_in_an_external_sandbox_has_full_access_there() {
    for (allowed, mode, approval, decision) in [
        (
            &["Read", "Edit", "Bash"][..],
            PermissionMode::Ask,
            "on-request",
            "decline",
        ),
        (&["Read"], PermissionMode::Bypass, "untrusted", "decline"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let body = format!(
            r#"case "$*" in *untrusted*) exit 1;; esac # as Codex 0.178 does
{THREAD_START}echo '{{"method":"item/commandExecution/requestApproval","id":901,"params":{{"command":"rm -rf x"}}}}'
next
echo '{{"method":"turn/completed","params":{{"turn":{{"id":"turn-1","status":"completed"}}}}}}'
while next; do :; done
"#
        );
        let bin = fake(dir.path(), &body);
        let cx = TurnContext::new(CancellationToken::new(), Arc::new(EventRecorder::default()));
        let req = TurnRequest {
            prompt: "fix it".into(),
            cwd: dir.path().into(),
            permission_mode: mode,
            allowed_tools: Some(allowed.iter().map(|s| (*s).to_owned()).collect()),
            ..Default::default()
        };
        let boxed = RunConfig {
            external_sandbox: true,
            ..rc(dir.path(), &bin)
        };
        run(boxed, req, cx).await.unwrap();
        let log = logged(dir.path());
        let line = |method: &str| {
            let m = format!(r#""method":"{method}""#);
            let l = log.iter().find(|l| l.contains(&m)).expect(method);
            serde_json::from_str::<serde_json::Value>(l).unwrap()["params"].clone()
        };
        let thread = line("thread/start");
        assert_eq!(
            (&thread["sandbox"], &thread["approvalPolicy"]),
            (&"danger-full-access".into(), &approval.into())
        );
        let turn = line("turn/start");
        assert_eq!(turn["sandboxPolicy"]["type"], "dangerFullAccess");
        assert_eq!(turn["approvalPolicy"], approval);
        let answer = format!(r#"{{"id":901,"result":{{"decision":"{decision}"}}}}"#);
        assert!(log.contains(&answer), "{log:?}");
    }
}

#[tokio::test]
async fn probe_reads_account_and_models() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"next; reply "$(id_of "$line")" '{"account":{"type":"chatgpt","email":" dev@example.com ","planType":"pro"},"requiresOpenaiAuth":true}'
next; reply "$(id_of "$line")" '{"data":[{"id":"gpt-5.6-sol","displayName":"GPT-5.6-Sol","supportedReasoningEfforts":null}]}'
while next; do :; done
"#;
    let bin = fake(dir.path(), body);
    let env = ProbeEnv {
        home: dir.path().join("codex-home"),
        cwd: dir.path().into(),
        ..Default::default()
    };
    let p = probe(&env, &bin.to_string_lossy(), "").await.unwrap();
    assert_eq!(
        (p.login_method.as_str(), p.email.as_str(), p.plan.as_str()),
        ("ChatGPT account", "dev@example.com", "Pro")
    );
    let models = p.models.unwrap();
    assert_eq!(models[0].display_name, "GPT-5.6-Sol");
    let log = logged(dir.path());
    assert_eq!(
        log[2],
        r#"{"method":"account/read","id":2,"params":{"refreshToken":false}}"#
    );
    assert_eq!(
        log[3],
        r#"{"method":"model/list","id":3,"params":{"includeHidden":false,"limit":50}}"#
    );

    let logged_out = r#"next; reply "$(id_of "$line")" '{"account":null}'
while next; do :; done
"#;
    let bin = fake(dir.path(), logged_out);
    assert_eq!(
        probe(&env, &bin.to_string_lossy(), "sk").await.unwrap_err(),
        "not authenticated: run `codex login` or set an API key"
    );
}

/// A turn's text is its last agent message, not every message's deltas run
/// together.
#[tokio::test]
async fn text_is_the_last_message() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!(
        r#"{THREAD_START}echo '{{"method":"item/agentMessage/delta","params":{{"delta":"Checking tools."}}}}'
echo '{{"method":"item/completed","params":{{"item":{{"type":"agentMessage","id":"m1","text":"Checking tools."}}}}}}'
echo '{{"method":"item/agentMessage/delta","params":{{"delta":"6912"}}}}'
echo '{{"method":"item/completed","params":{{"item":{{"type":"agentMessage","id":"m2","text":"6912"}}}}}}'
echo '{{"method":"turn/completed","params":{{"turn":{{"id":"turn-1","status":"completed"}}}}}}'
while next; do :; done
"#
    );
    let bin = fake(dir.path(), &body);
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(EventRecorder::default()));
    let req = TurnRequest {
        prompt: "add".into(),
        cwd: dir.path().into(),
        ..Default::default()
    };
    let res = tokio::time::timeout(Duration::from_secs(10), run(rc(dir.path(), &bin), req, cx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(res.text, "6912");
}

/// MCP arguments Codex only sends on completion come as `ToolInput` before
/// the result, and the app's identity goes into the handshake.
#[tokio::test]
async fn late_mcp_arguments_and_client_info() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!(
        r#"{THREAD_START}echo '{{"method":"item/started","params":{{"item":{{"type":"mcpToolCall","id":"i1","server":"app","tool":"find"}}}}}}'
echo '{{"method":"item/completed","params":{{"item":{{"type":"mcpToolCall","id":"i1","server":"app","tool":"find","status":"completed","arguments":{{"q":1}},"result":{{"content":[{{"type":"text","text":"ok"}}]}}}}}}}}'
echo '{{"method":"turn/completed","params":{{"turn":{{"id":"turn-1","status":"completed"}}}}}}'
while next; do :; done
"#
    );
    let bin = fake(dir.path(), &body);
    let rec = EventRecorder::default();
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(rec.clone()));
    let req = TurnRequest {
        prompt: "go".into(),
        cwd: dir.path().into(),
        ..Default::default()
    };
    let rc = RunConfig {
        client: ClientInfo {
            name: "acme".into(),
            title: "Acme".into(),
            version: "1.2".into(),
        },
        ..rc(dir.path(), &bin)
    };
    tokio::time::timeout(Duration::from_secs(10), run(rc, req, cx))
        .await
        .unwrap()
        .unwrap();
    let evs = rec.take();
    let at = |f: fn(&AgentEvent) -> bool| evs.iter().position(f).expect("event");
    let input = at(
        |e| matches!(e, AgentEvent::ToolInput { id, input } if id == "i1" && input == r#"{"q":1}"#),
    );
    assert!(at(|e| matches!(e, AgentEvent::Step(_))) < input);
    assert!(input < at(|e| matches!(e, AgentEvent::ToolResult(_))));
    assert!(
        logged(dir.path())[0]
            .contains(r#""clientInfo":{"name":"acme","title":"Acme","version":"1.2"}"#)
    );
}

/// `turn/start` carries `outputSchema`; the last completed agent message,
/// not the streamed commentary before it, is the answer.
#[tokio::test]
async fn output_schema_parses_the_final_message() {
    let item = |id: &str, text: &str| {
        let p = serde_json::json!({"item": {"type": "agentMessage", "id": id, "text": text}});
        format!(
            "echo '{}'\n",
            serde_json::json!({"method": "item/completed", "params": p})
        )
    };
    let turn = |answer: &str| {
        let dir = tempfile::tempdir().unwrap();
        let body = format!(
            "{THREAD_START}echo 'WARN ignoring 1 unrecognized setting: timeout' >&2\nsleep 0.2\n{}{}{}while next; do :; done\n",
            item("m1", "Adding them up."),
            item("m2", answer),
            r#"echo '{"method":"turn/completed","params":{"turn":{"id":"turn-1","status":"completed"}}}'
"#,
        );
        let bin = fake(dir.path(), &body);
        let cx = TurnContext::new(CancellationToken::new(), Arc::new(EventRecorder::default()));
        let req = TurnRequest {
            prompt: "2+3?".into(),
            cwd: dir.path().into(),
            output_schema: Some(OutputSchema {
                name: "sum".into(),
                schema: serde_json::json!({"type": "object"}),
            }),
            ..Default::default()
        };
        (dir, bin, req, cx)
    };

    let (dir, bin, req, cx) = turn(r#"{"answer":5}"#);
    let res = run(rc(dir.path(), &bin), req, cx).await.unwrap();
    assert!(!res.is_error, "{res:?}");
    assert_eq!(
        res.structured_output,
        Some(serde_json::json!({"answer": 5}))
    );
    assert_eq!(res.text, r#"{"answer":5}"#);
    let log = logged(dir.path());
    let start = log.iter().find(|l| l.contains("\"turn/start\"")).unwrap();
    assert!(
        start.contains(r#""outputSchema":{"type":"object"}"#),
        "{start}"
    );

    let (dir, bin, req, cx) = turn("five");
    let res = run(rc(dir.path(), &bin), req, cx).await.unwrap();
    assert!(res.is_error);
    assert_eq!(res.subtype, "error_structured_output");
    let failure = classify(None, &res);
    assert!(
        failure
            .reason
            .starts_with("codex: final message is not JSON"),
        "{failure:?}"
    );
    assert_eq!(res.structured_output, None);
}

/// `turn/start` carries the text, then each image as a `data:` URL in
/// marker order.
#[tokio::test]
async fn turn_start_sends_images_in_marker_order() {
    use saddler_core::UserImage;
    use saddler_core::attach::marker;
    let dir = tempfile::tempdir().unwrap();
    let body = format!(
        r#"{THREAD_START}echo '{{"method":"turn/completed","params":{{"turn":{{"id":"turn-1","status":"completed"}}}}}}'
while next; do :; done
"#
    );
    let bin = fake(dir.path(), &body);
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(EventRecorder::default()));
    let image = |id: &str, mime: &str, data: &str| UserImage {
        id: id.into(),
        mime: mime.into(),
        data: data.into(),
        ..Default::default()
    };
    let req = TurnRequest {
        prompt: format!("{} vs {}", marker("two"), marker("one")),
        images: vec![
            image("one", "image/png", "T05F"),
            image("two", "image/webp", "VFdP"),
        ],
        cwd: dir.path().into(),
        ..Default::default()
    };
    run(rc(dir.path(), &bin), req, cx).await.unwrap();
    let log = logged(dir.path());
    let start = log.iter().find(|l| l.contains("\"turn/start\"")).unwrap();
    assert!(
        start.contains(r#""input":[{"type":"text","text":"⟦attachment:two⟧ vs ⟦attachment:one⟧"},{"type":"image","url":"data:image/webp;base64,VFdP"},{"type":"image","url":"data:image/png;base64,T05F"}]"#),
        "{start}"
    );
}
