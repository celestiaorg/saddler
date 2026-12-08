//! Cursor tool vocabulary tests: the mapping and display cases. Fixtures
//! are VERBATIM args/results from a live bridge. The frame-fold cases live in
//! `turn/tests.rs`; the transcript and session-broadcast cases
//! (`flattenTranscript`, `sessionBroadcast`) belong to the engine's turn
//! pipeline.

use serde_json::{Value, json};

use crate::display::{create_plan_body, summarize_tool_input};

use super::*;

pub(crate) const ARGS_SHELL: &str = r#"{"command":"echo hi","timeout":30000}"#;
pub(crate) const ARGS_READ: &str = r#"{"path":"/wt/hello.txt"}"#;
pub(crate) const ARGS_EDIT: &str = r#"{"path":"/wt/hello.txt"}"#;
pub(crate) const ARGS_GLOB: &str = r#"{"globPattern":"*.md","targetDirectory":"/wt"}"#;
pub(crate) const ARGS_GREP: &str = r#"{"offset":0,"path":"/wt","pattern":"bravo"}"#;
pub(crate) const ARGS_DELETE: &str = r#"{"path":"/wt/out.txt"}"#;
pub(crate) const ARGS_PLAN: &str = r#"{"plan":"Summary: touch work.txt.\n\nSteps:\n1. Write the marker\n\nDefinition of done: work.txt exists."}"#;
pub(crate) const ARGS_PLAN_EMPTY: &str = r#"{"plan":""}"#;
pub(crate) const RES_SHELL: &str = r#"{"status":"success","value":{"executionTime":467,"exitCode":0,"signal":"","stderr":"","stdout":"hi\n"}}"#;
pub(crate) const RES_PLAN: &str = r#"{"status":"success","value":{}}"#;
const RES_SHELL_E: &str =
    r#"{"status":"success","value":{"exitCode":2,"stderr":"boom","stdout":"partial\n"}}"#;
pub(crate) const RES_READ: &str = r#"{"status":"success","value":{"content":"alpha\nbravo\ncharlie\n","fileSize":20,"totalLines":4}}"#;
pub(crate) const RES_EDIT: &str = r#"{"status":"success","value":{"diffString":"--- a/hello.txt\n+++ b/hello.txt\n@@ -1,3 +1,3 @@\n alpha\n-bravo\n+BRAVO\n charlie","linesAdded":1,"linesRemoved":1}}"#;
pub(crate) const RES_GLOB: &str = r#"{"status":"success","value":{"clientTruncated":false,"files":["./notes.md","./hello.txt"],"totalFiles":2}}"#;
const RES_GREP: &str = r#"{"status":"success","value":{"workspaceResults":{"/wt":{"output":{"matches":[{"file":"./hello.txt"}],"totalMatches":0},"type":"content"}}}}"#;
pub(crate) const RES_MCP: &str = r#"{"status":"success","value":{"content":[{"text":{"text":"The magic number is 4271."}}],"isError":false}}"#;
const ARGS_TASK: &str = r#"{"description":"Explore provider error surfacing","prompt":"Find how provider errors are surfaced in the chat UI.","subagent_type":"explore"}"#;
const RES_TASK: &str =
    r#"{"status":"success","value":{"text":"Errors land in the tool card banner."}}"#;

fn obj(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or_else(|e| panic!("decode {s}: {e}"))
}

#[test]
fn canonical_names() {
    for (input, want) in [
        ("shell", "Bash"),
        ("read", "Read"),
        ("edit", "Edit"),
        ("write", "Write"),
        ("glob", "Glob"),
        ("grep", "Grep"),
        ("delete", "Delete"),
        ("updateTodos", "TodoWrite"),
        ("task", "Task"),
        ("createPlan", "CreatePlan"),
        // A tool Cursor adds later passes through.
        ("somethingNew", "somethingNew"),
    ] {
        assert_eq!(canonical_tool(input), want);
    }
}

#[test]
fn tool_input_is_canonical() {
    for (name, args, want) in [
        ("shell", ARGS_SHELL, json!({"command": "echo hi"})),
        ("read", ARGS_READ, json!({"file_path": "/wt/hello.txt"})),
        ("edit", ARGS_EDIT, json!({"file_path": "/wt/hello.txt"})),
        ("delete", ARGS_DELETE, json!({"file_path": "/wt/out.txt"})),
        ("glob", ARGS_GLOB, json!({"pattern": "*.md", "path": "/wt"})),
        (
            "grep",
            ARGS_GREP,
            json!({"pattern": "bravo", "path": "/wt"}),
        ),
    ] {
        // Cursor plumbing (timeout, offset) stays out of the card.
        assert_eq!(obj(&cursor_tool_input(name, args)), want, "{name}");
    }
}

#[test]
fn input_feeds_claude_summarizer() {
    for (tool, args, want) in [
        ("shell", ARGS_SHELL, "echo hi"),
        ("read", ARGS_READ, "/wt/hello.txt"),
        ("edit", ARGS_EDIT, "/wt/hello.txt"),
        ("delete", ARGS_DELETE, "/wt/out.txt"),
        ("glob", ARGS_GLOB, "*.md"),
    ] {
        let got = summarize_tool_input(canonical_tool(tool), &cursor_tool_input(tool, args));
        assert_eq!(got, want, "{tool}");
    }
}

#[test]
fn tool_input_passes_unknown_through() {
    assert!(cursor_tool_input("brandNew", r#"{"foo":"bar"}"#).contains(r#""foo""#));
}

#[test]
fn tool_result_text() {
    for (tool, result, want) in [
        ("shell", RES_SHELL, "hi\n"),
        ("read", RES_READ, "alpha\nbravo\ncharlie\n"),
        ("glob", RES_GLOB, "./notes.md\n./hello.txt"),
        ("grep", RES_GREP, "./hello.txt"),
        (
            crate::cursor::events::TOOL_NAME_MCP,
            RES_MCP,
            "The magic number is 4271.",
        ),
    ] {
        assert_eq!(cursor_tool_result_text(tool, result), want, "{tool}");
    }
}

#[test]
fn shell_result_includes_stderr_and_exit() {
    let got = cursor_tool_result_text("shell", RES_SHELL_E);
    for want in ["partial", "boom", "exit 2"] {
        assert!(got.contains(want), "{got:?} missing {want}");
    }
}

#[test]
fn edit_result_carries_diff() {
    let got = cursor_tool_result_text("edit", RES_EDIT);
    assert!(got.contains("-bravo") && got.contains("+BRAVO"), "{got:?}");
}

#[test]
fn result_empty_inputs() {
    assert_eq!(cursor_tool_result_text("shell", ""), "");
    assert_eq!(cursor_tool_result_text("shell", "not json"), "");
}

#[test]
fn display_renders_common_vocabulary() {
    let d = display_tool("shell", ARGS_SHELL);
    assert_eq!(d.name, "Bash");
    assert!(d.input.contains(r#""command":"echo hi""#), "{}", d.input);
    assert!(!d.input.contains("timeout"));
    assert_eq!(cursor_tool_result_text("shell", RES_SHELL), "hi\n");
}

#[test]
fn mcp_display() {
    let args = r#"{"providerIdentifier":"app","toolName":"done","args":{"summary":"all done"}}"#;
    let d = display_tool("mcp", args);
    assert_eq!(d.name, "mcp__app__done");
    assert!(
        d.input.contains(r#""summary""#) && !d.input.contains("providerIdentifier"),
        "{}",
        d.input
    );
    assert_eq!(
        cursor_tool_result_text("mcp", RES_MCP),
        "The magic number is 4271."
    );
    // Unparseable routing keeps the raw call.
    let raw = display_tool("mcp", "not json");
    assert_eq!((raw.name.as_str(), raw.input.as_str()), ("mcp", "not json"));
}

#[test]
fn todo_statuses_normalized() {
    let args = r#"{"todos":[
        {"content":"Define CLI requirements","status":"completed"},
        {"content":"Set up scaffolding","status":"inProgress"},
        {"content":"Implement handlers","status":"pending"}
    ]}"#;
    let got = obj(&cursor_tool_input("updateTodos", args));
    let statuses: Vec<&str> = got["todos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["status"].as_str().unwrap())
        .collect();
    assert_eq!(statuses, ["completed", "in_progress", "pending"]);
    assert_eq!(got["todos"][0]["content"], "Define CLI requirements");
}

#[test]
fn todo_unknown_status_passes_through() {
    assert!(
        cursor_tool_input(
            "updateTodos",
            r#"{"todos":[{"content":"x","status":"blocked"}]}"#
        )
        .contains(r#""blocked""#)
    );
}

#[test]
fn todo_malformed_is_safe() {
    assert!(cursor_tool_input("updateTodos", r#"{"todos":"nope"}"#).contains(r#""nope""#));
}

#[test]
fn summarize_handles_todo_write() {
    let raw = cursor_tool_input(
        "updateTodos",
        r#"{"todos":[{"content":"first","status":"completed"},{"content":"second","status":"inProgress"}]}"#,
    );
    let got = summarize_tool_input(canonical_tool("updateTodos"), &raw);
    assert!(got.starts_with("1/2") && got.contains("second"), "{got}");
    let readable = summarize_tool_input(
        "TodoWrite",
        r#"{"todos":[{"content":"Define requirements","status":"completed"},{"content":"Set up scaffolding","status":"in_progress"},{"content":"Implement handlers","status":"pending"}]}"#,
    );
    assert!(
        readable.starts_with("1/3") && readable.contains("Set up scaffolding"),
        "{readable}"
    );
    assert!(
        !readable.contains('{') && !readable.contains('"'),
        "{readable}"
    );
    assert_eq!(
        summarize_tool_input(
            "TodoWrite",
            r#"{"todos":[{"content":"a","status":"completed"},{"content":"b","status":"pending"}]}"#
        ),
        "1/2"
    );
}

#[test]
fn task_maps_to_canonical() {
    assert_eq!(canonical_tool("task"), "Task");
    let got = obj(&cursor_tool_input("task", ARGS_TASK));
    assert_eq!(got["description"], "Explore provider error surfacing");
    assert_ne!(got["prompt"], "");
    assert_eq!(got["subagent_type"], "explore");
}

#[test]
fn task_result_text() {
    assert_eq!(
        cursor_tool_result_text("task", RES_TASK),
        "Errors land in the tool card banner."
    );
}

#[test]
fn summarize_handles_task() {
    let got = summarize_tool_input(
        canonical_tool("task"),
        &cursor_tool_input("task", ARGS_TASK),
    );
    assert_eq!(got, "explore");
    let raw2 = cursor_tool_input(
        "task",
        r#"{"description":"Check diffs","prompt":"Review the open PR diff for regressions in tool cards."}"#,
    );
    let got2 = summarize_tool_input("Task", &raw2);
    assert!(
        !got2.is_empty() && !got2.contains('{') && !got2.contains("Check diffs"),
        "{got2}"
    );
}

#[test]
fn summarize_handles_task_create_and_update() {
    let raw = r#"{"subject":"Guard theme re-apply (registry + host)","description":"setActiveTheme memoize; applyColorMap no-op on identical maps.","activeForm":"Guarding theme re-apply"}"#;
    assert_eq!(
        summarize_tool_input("TaskCreate", raw),
        "Guard theme re-apply (registry + host)"
    );
    assert_eq!(
        summarize_tool_input("TaskUpdate", r#"{"taskId":"1","status":"in_progress"}"#),
        "#1 → in_progress"
    );
}

#[test]
fn create_plan_body_and_mapping() {
    assert!(create_plan_body(ARGS_PLAN).contains("touch work.txt"));
    assert_eq!(create_plan_body(ARGS_PLAN_EMPTY), "");
    let raw = cursor_tool_input("createPlan", ARGS_PLAN);
    assert!(
        obj(&raw)["plan"].as_str().is_some_and(|p| !p.is_empty()),
        "{raw}"
    );
    assert_eq!(
        cursor_tool_result_text("createPlan", RES_PLAN),
        "",
        "createPlan result is an empty ack"
    );
    let sum = summarize_tool_input(canonical_tool("createPlan"), &raw);
    assert!(sum.contains("Summary:") && !sum.contains('\n'), "{sum}");
}
