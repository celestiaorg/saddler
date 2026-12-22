//! The `claude -p` argv: permission flags, the MCP config and the append-prompt
//! spill.
//!
//! ## Allowlist translation
//!
//! The app's allowlist is Claude's own permission-rule syntax, so it passes
//! through unchanged as `--allowedTools a,b,c` (`Bash(git diff:*)` and
//! `mcp__<server>__*` globs included). Claude only auto-approves allowlisted
//! tools; it does not hide the rest, so this module also derives
//! `--disallowedTools`, which removes bare-named tools from the model's
//! context:
//!
//! - `Edit`, `Write`, `NotebookEdit` when a non-empty allowlist omits them
//!   (the read-only guard, which `bypassPermissions` cannot override);
//! - [`ALWAYS_DENIED`] whenever builtins are visible, even with no
//!   allowlist: `AskUserQuestion` (headless `-p` cannot collect answers),
//!   `ReportFindings` (it reports to Claude Code's own UI), the
//!   background/scheduling builtins (the runner closes stdin at the result
//!   and also sets `CLAUDE_CODE_DISABLE_BACKGROUND_TASKS`) and
//!   [`CLOUD_BUILTINS`] (Claude Code's own app and cloud features);
//! - the app's [`crate::claude::ClaudeConfig::deny_builtins`], e.g.
//!   [`SKILL_BUILTIN`], [`SUBAGENT_BUILTINS`] and [`TODO_BUILTINS`] when the
//!   app serves skills, delegation or todos itself.
//!
//! `read_only` denies the edit builtins and `EnterWorktree` whatever the
//! allowlist says, and the shell too unless the allowlist names commands
//! (`Bash(git diff:*)`) and the permission mode holds Claude to them.
//!
//! `tools = Some("")` disables the whole toolbox, so no deny list is passed.
//! The permission prompt tool is exempt from `--allowedTools`; Claude calls it
//! itself.

use std::collections::BTreeMap;

use saddler_core::permission::prompt_tool;
use saddler_core::{HostMcp, PermissionMode, TurnRequest};
use serde_json::{Value, json};

use crate::claude::flags;

/// The file-mutating builtins removed when an allowlist omits them.
pub const EDIT_BUILTINS: [&str; 3] = ["Edit", "Write", "NotebookEdit"];
/// Claude's interactive question tool.
pub const ASK_USER_BUILTIN: &str = "AskUserQuestion";
/// Claude's native skill loader.
pub const SKILL_BUILTIN: &str = "Skill";
/// In-process subagent, worktree and cross-session messaging tools.
pub const SUBAGENT_BUILTINS: [&str; 5] = [
    "Agent",
    "EnterWorktree",
    "ExitWorktree",
    "SendMessage",
    "ListAgents",
];
/// Claude Code's host-UI findings tool.
pub const REPORT_FINDINGS_BUILTIN: &str = "ReportFindings";
/// Claude Code's todo and task-list tools. Names a given Claude Code version
/// lacks are harmless.
pub const TODO_BUILTINS: [&str; 5] = [
    "TaskCreate",
    "TaskGet",
    "TaskList",
    "TaskUpdate",
    "TodoWrite",
];

/// Claude Code's background-process and scheduling tools
/// (`run_in_background` itself is removed by the runner's
/// `CLAUDE_CODE_DISABLE_BACKGROUND_TASKS`).
pub const BACKGROUND_BUILTINS: [&str; 6] = [
    "Monitor",
    "TaskStop",
    "CronCreate",
    "CronDelete",
    "CronList",
    "ScheduleWakeup",
];

/// Claude Code's own notification, cloud-trigger and design tools.
pub const CLOUD_BUILTINS: [&str; 3] = ["PushNotification", "RemoteTrigger", "DesignSync"];

/// Builtins headless turns cannot serve; denied whenever builtins show:
/// [`ASK_USER_BUILTIN`], [`REPORT_FINDINGS_BUILTIN`], [`BACKGROUND_BUILTINS`]
/// and [`CLOUD_BUILTINS`].
pub const ALWAYS_DENIED: [&str; 11] = [
    "AskUserQuestion",
    "ReportFindings",
    "Monitor",
    "TaskStop",
    "CronCreate",
    "CronDelete",
    "CronList",
    "ScheduleWakeup",
    "PushNotification",
    "RemoteTrigger",
    "DesignSync",
];

/// Keeps `--append-system-prompt` well under Linux's 128 KiB single-argument
/// exec limit (MAX_ARG_STRLEN). Larger prompts go through
/// `--append-system-prompt-file`.
pub const MAX_INLINE_APPEND_PROMPT: usize = 64 << 10;

/// The edit builtins absent from a non-empty allowlist. An empty allowlist
/// means no edit restriction was intended.
pub fn disallowed_edit_tools(allowed: Option<&[String]>) -> Vec<&'static str> {
    let allowed = allowed.unwrap_or_default();
    if allowed.is_empty() {
        return Vec::new();
    }
    EDIT_BUILTINS
        .into_iter()
        .filter(|t| !allowed.iter().any(|a| a == t))
        .collect()
}

/// `--disallowedTools`: omitted edit builtins, then [`ALWAYS_DENIED`], then
/// the app's `extra` (duplicates dropped).
pub fn disallowed_tools(allowed: Option<&[String]>, extra: &[String]) -> Vec<String> {
    let mut out: Vec<String> = disallowed_edit_tools(allowed)
        .into_iter()
        .chain(ALWAYS_DENIED)
        .map(String::from)
        .collect();
    for t in extra {
        let t = t.trim();
        if !t.is_empty() && !out.iter().any(|o| o == t) {
            out.push(t.to_owned());
        }
    }
    out
}

/// The allowlist and extra denials of a [`TurnRequest::read_only`] turn.
fn read_only_tools(req: &TurnRequest) -> (Option<Vec<String>>, Vec<String>) {
    let names = |t: &str, tool: &str| {
        t.strip_prefix(tool)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('('))
    };
    // Bypass runs every command that is not denied outright.
    let scoped_shell = |t: &str| {
        req.permission_mode != PermissionMode::Bypass
            && t.starts_with("Bash(")
            && !matches!(t, "Bash()" | "Bash(*)" | "Bash(:*)")
    };
    let allowed = req.allowed_tools.as_ref().map(|a| {
        a.iter()
            .filter(|t| !EDIT_BUILTINS.iter().any(|e| names(t, e)))
            .filter(|t| !names(t, "Bash") || scoped_shell(t))
            .cloned()
            .collect::<Vec<_>>()
    });
    let mut deny: Vec<String> = EDIT_BUILTINS.map(String::from).into();
    deny.push("EnterWorktree".into());
    if !allowed.iter().flatten().any(|t| scoped_shell(t)) {
        deny.push("Bash".into());
    }
    (allowed, deny)
}

/// The permission flags:
///
/// - `Bypass` skips every check; no prompt tool.
/// - `Ask` routes anything outside `--allowedTools` to the human through
///   [`prompt_tool`] on the turn's host MCP server. The provider refuses
///   the turn without one; here it is `dontAsk`.
/// - `Deny` is `dontAsk`.
pub fn permission_args(mode: PermissionMode, host: Option<&HostMcp>) -> Vec<String> {
    let host = host.filter(|h| !h.url.is_empty() && !h.name.is_empty());
    match (mode, host) {
        (PermissionMode::Ask, Some(h)) => vec![
            "--permission-mode".into(),
            mode.claude_flag().into(),
            "--permission-prompt-tool".into(),
            prompt_tool(&h.name),
        ],
        (PermissionMode::Ask, None) => vec![
            "--permission-mode".into(),
            PermissionMode::Deny.claude_flag().into(),
        ],
        _ => vec!["--permission-mode".into(), mode.claude_flag().into()],
    }
}

/// The user message: the prompt, then the turn's context. The context stays
/// out of the system prompt so Claude's prompt cache holds across turns. A
/// resumed session keeps the system prompt it started with, so on a remount
/// ([`TurnRequest::refresh_standing`]) the system and append prompts also
/// ride in front, fenced as the other harnesses fence them.
pub fn user_text(req: &TurnRequest) -> String {
    let body = req.with_turn_context(&req.prompt);
    if req.resume_session.is_empty() || !req.refresh_standing {
        return body;
    }
    let role = join_append_prompt(&req.system_prompt, &req.append_system_prompt);
    if role.is_empty() {
        return body;
    }
    format!("<role-instructions>\n{role}\n</role-instructions>\n\n{body}")
}

/// Joins two prompt parts with a blank line, trimming both; either may be
/// empty.
pub fn join_append_prompt(base: &str, extra: &str) -> String {
    let (base, extra) = (base.trim(), extra.trim());
    match (base.is_empty(), extra.is_empty()) {
        (true, _) => extra.to_owned(),
        (_, true) => base.to_owned(),
        _ => format!("{base}\n\n{extra}"),
    }
}

/// Whether the prompt goes on stream-json stdin instead of `-p`: needed for
/// mid-turn steers, image content blocks, and prompts too large for argv.
pub fn stream_input(req: &TurnRequest, steerable: bool) -> bool {
    steerable || !req.images.is_empty() || req.prompt_on_stdin
}

/// The argv after the binary (headless ref §1, §8):
///
/// ```text
/// -p <prompt> --output-format stream-json --verbose --disable-slash-commands
///   [--include-partial-messages] [--resume id [--fork-session]] [--model m]
///   [--effort e] [--thinking adaptive --thinking-display summarized]
///   [--append-system-prompt p] [--allowedTools …] [--disallowedTools …]
///   [--tools …] [--max-turns n] [--json-schema s]
///   [--mcp-config json --strict-mcp-config]
///   --permission-mode … [--permission-prompt-tool …]
/// ```
///
/// With stream input the prompt is not on argv; it is the first stdin user
/// message. `--verbose` is mandatory with stream-json. `--bare` is never
/// passed (D8) so the user's Claude Code login works.
pub fn build(
    req: &TurnRequest,
    stream_input: bool,
    deny_builtins: &[String],
    replace_system_prompt: bool,
) -> Vec<String> {
    let mut args: Vec<String> = if stream_input {
        [
            "-p",
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--verbose",
        ]
        .map(String::from)
        .into()
    } else {
        vec![
            "-p".into(),
            user_text(req),
            "--output-format".into(),
            "stream-json".into(),
            "--verbose".into(),
        ]
    };
    // Prompts are app text: no native slash-command expansion (independent
    // of --bare).
    args.push("--disable-slash-commands".into());
    if req.include_partials {
        args.push("--include-partial-messages".into());
    }
    if req.ephemeral {
        args.push("--no-session-persistence".into());
    }
    if !req.resume_session.is_empty() {
        args.extend(["--resume".into(), req.resume_session.clone()]);
        if req.fork_session {
            args.push("--fork-session".into());
        }
    }
    if !req.model.is_empty() {
        args.extend([
            "--model".into(),
            flags::resolve_model(&req.model, &req.flags),
        ]);
    }
    let effort = flags::effort(&req.flags);
    if !effort.is_empty() {
        args.extend(["--effort".into(), effort.to_owned()]);
    }
    // Without --thinking-display headless claude redacts thinking (empty
    // text + signature). Cheap one-shots opt out of reasoning entirely.
    if !req.skip_thinking {
        args.extend([
            "--thinking".into(),
            "adaptive".into(),
            "--thinking-display".into(),
            "summarized".into(),
        ]);
    }
    let base = if replace_system_prompt && !req.system_prompt.is_empty() {
        args.extend(["--system-prompt".into(), req.system_prompt.clone()]);
        ""
    } else {
        req.system_prompt.as_str()
    };
    let append = join_append_prompt(base, &req.append_system_prompt);
    if !append.is_empty() {
        args.extend(["--append-system-prompt".into(), append]);
    }
    let (allowed, mut deny) = if req.read_only {
        read_only_tools(req)
    } else {
        (req.allowed_tools.clone(), Vec::new())
    };
    deny.extend(deny_builtins.iter().cloned());
    let allowed = allowed.as_deref();
    if let Some(allowed) = allowed.filter(|a| !a.is_empty()) {
        args.extend(["--allowedTools".into(), allowed.join(",")]);
    }
    if req.tools.as_deref() != Some("") {
        args.extend([
            "--disallowedTools".into(),
            disallowed_tools(allowed, &deny).join(","),
        ]);
    }
    if let Some(tools) = &req.tools {
        args.extend(["--tools".into(), tools.clone()]);
    }
    if req.max_turns > 0 {
        args.extend(["--max-turns".into(), req.max_turns.to_string()]);
    }
    if let Some(s) = &req.output_schema {
        args.extend(["--json-schema".into(), s.schema.to_string()]);
    }
    let mcp = mcp_config_json(req);
    if !mcp.is_empty() {
        args.extend(["--mcp-config".into(), mcp, "--strict-mcp-config".into()]);
    }
    args.extend(permission_args(req.permission_mode, req.host_mcp.as_ref()));
    args
}

/// How long Claude waits on one host MCP tool call: its maximum, since a
/// tool may wait on a human (a permission prompt, a question). Unset, Claude
/// gives up after 60 seconds without response headers and 5 minutes without
/// progress.
const HOST_MCP_TIMEOUT_MS: i32 = i32::MAX;

/// The inline `--mcp-config` value: the host MCP over HTTP (with
/// `HOST_MCP_TIMEOUT_MS`) and the extra servers (HTTP with headers, or
/// stdio). With `--strict-mcp-config` only these load. Empty when there are
/// none.
pub fn mcp_config_json(req: &TurnRequest) -> String {
    let mut servers: BTreeMap<String, Value> = BTreeMap::new();
    if let Some(h) = req
        .host_mcp
        .as_ref()
        .filter(|h| !h.url.is_empty() && !h.name.trim().is_empty())
    {
        servers.insert(
            h.name.trim().to_owned(),
            json!(BTreeMap::from([
                ("type", json!("http")),
                ("url", json!(h.url)),
                ("timeout", json!(HOST_MCP_TIMEOUT_MS)),
            ])),
        );
    }
    for u in &req.mcp_servers {
        let name = u.name.trim();
        if name.is_empty() {
            continue;
        }
        let mut entry: BTreeMap<&str, Value> = BTreeMap::new();
        if !u.url.is_empty() {
            entry.insert("type", "http".into());
            entry.insert("url", u.url.clone().into());
            if !u.headers.is_empty() {
                entry.insert("headers", json!(u.headers));
            }
        } else if !u.command.is_empty() {
            entry.insert("command", u.command.clone().into());
            if !u.args.is_empty() {
                entry.insert("args", json!(u.args));
            }
            if !u.env.is_empty() {
                entry.insert("env", json!(u.env));
            }
        } else {
            continue;
        }
        servers.insert(name.to_owned(), json!(entry));
    }
    if servers.is_empty() {
        return String::new();
    }
    serde_json::to_string(&BTreeMap::from([("mcpServers", servers)])).unwrap_or_default()
}

/// Oversized system prompts moved into private temp files; each file is
/// removed when it drops (after the process exits).
pub type SpilledPrompt = Vec<tempfile::TempPath>;

/// Moves a `--system-prompt` or `--append-system-prompt` value over
/// [`MAX_INLINE_APPEND_PROMPT`] bytes into its `-file` flag.
pub fn spill_append_prompt(mut args: Vec<String>) -> std::io::Result<(Vec<String>, SpilledPrompt)> {
    use std::io::Write;
    let mut spilled = Vec::new();
    for i in 0..args.len().saturating_sub(1) {
        let flag = args[i].as_str();
        if !matches!(flag, "--system-prompt" | "--append-system-prompt")
            || args[i + 1].len() <= MAX_INLINE_APPEND_PROMPT
        {
            continue;
        }
        let mut f = tempfile::Builder::new()
            .prefix("saddler-system-prompt-")
            .suffix(".md")
            .tempfile()?;
        f.write_all(args[i + 1].as_bytes())?;
        let path = f.into_temp_path();
        args[i] = format!("{flag}-file");
        args[i + 1] = path.to_string_lossy().into_owned();
        spilled.push(path);
    }
    Ok((args, spilled))
}

#[cfg(test)]
mod tests {
    use saddler_core::McpAttach;

    use super::*;

    fn build(r: &TurnRequest, stream_input: bool) -> Vec<String> {
        super::build(r, stream_input, &[], false)
    }

    fn host(url: &str) -> Option<HostMcp> {
        Some(HostMcp {
            name: "app".into(),
            url: url.into(),
            ..Default::default()
        })
    }

    const DENIED: &str = "AskUserQuestion,ReportFindings,Monitor,TaskStop,CronCreate,CronDelete,CronList,ScheduleWakeup,PushNotification,RemoteTrigger,DesignSync";

    fn has_flag(args: &[String], flag: &str) -> bool {
        args.iter().any(|a| a == flag)
    }

    fn has_pair(args: &[String], flag: &str, val: &str) -> bool {
        args.windows(2).any(|w| w[0] == flag && w[1] == val)
    }

    fn req(prompt: &str) -> TurnRequest {
        TurnRequest {
            prompt: prompt.into(),
            ..Default::default()
        }
    }

    fn strs(v: &[&str]) -> Option<Vec<String>> {
        Some(v.iter().map(|s| (*s).to_owned()).collect())
    }

    #[test]
    fn permission_args_cases() {
        let join = |mode, url: &str| permission_args(mode, host(url).as_ref()).join(" ");
        assert_eq!(
            join(PermissionMode::Bypass, "http://x/mcp"),
            "--permission-mode bypassPermissions"
        );
        assert_eq!(
            join(PermissionMode::Ask, "http://x/mcp"),
            "--permission-mode default --permission-prompt-tool mcp__app__permission_request"
        );
        assert_eq!(join(PermissionMode::Ask, ""), "--permission-mode dontAsk");
        assert_eq!(
            permission_args(PermissionMode::Ask, None).join(" "),
            "--permission-mode dontAsk"
        );
        assert_eq!(join(PermissionMode::Deny, ""), "--permission-mode dontAsk");
    }

    #[test]
    fn disallowed_edit_tools_cases() {
        assert!(disallowed_edit_tools(None).is_empty());
        assert!(disallowed_edit_tools(Some(&[])).is_empty());
        let ro = strs(&["Read", "Bash", "mcp__app__report_finding"]).unwrap();
        assert_eq!(disallowed_edit_tools(Some(&ro)), EDIT_BUILTINS);
        let all = strs(&["Read", "Edit", "Write", "Bash", "NotebookEdit"]).unwrap();
        assert!(disallowed_edit_tools(Some(&all)).is_empty());
    }

    #[test]
    fn disallowed_tools_cases() {
        assert_eq!(disallowed_tools(None, &[]).join(","), DENIED);
        let ro = strs(&["Read", "Bash", "mcp__app__ask_user"]).unwrap();
        assert_eq!(
            disallowed_tools(Some(&ro), &[]).join(","),
            format!("Edit,Write,NotebookEdit,{DENIED}")
        );
        let extra = strs(&[SKILL_BUILTIN, " ", "AskUserQuestion", "Agent"]).unwrap();
        assert_eq!(
            disallowed_tools(None, &extra).join(","),
            format!("{DENIED},Skill,Agent")
        );
    }

    #[test]
    fn appends_role_not_replace() {
        let args = build(
            &TurnRequest {
                system_prompt: "You are a release bot.".into(),
                append_system_prompt: "Name the chat.".into(),
                ..req("hi")
            },
            false,
        );
        assert!(!has_flag(&args, "--system-prompt"));
        assert!(has_pair(
            &args,
            "--append-system-prompt",
            "You are a release bot.\n\nName the chat."
        ));
    }

    #[test]
    fn a_remount_resends_the_standing_prompts_in_the_user_message() {
        let fresh = TurnRequest {
            system_prompt: "Role.".into(),
            append_system_prompt: "ASK mode.".into(),
            turn_append_prompt: "## Git\nBranch: main".into(),
            refresh_standing: true,
            ..req("hi")
        };
        assert_eq!(user_text(&fresh), "hi\n\n## Git\nBranch: main");
        let resumed = TurnRequest {
            resume_session: "s1".into(),
            refresh_standing: false,
            ..fresh.clone()
        };
        assert_eq!(user_text(&resumed), "hi\n\n## Git\nBranch: main");
        let remount = TurnRequest {
            refresh_standing: true,
            ..resumed.clone()
        };
        assert_eq!(
            user_text(&remount),
            "<role-instructions>\nRole.\n\nASK mode.\n</role-instructions>\n\nhi\n\n## Git\nBranch: main"
        );
        assert!(has_pair(
            &build(&remount, false),
            "--append-system-prompt",
            "Role.\n\nASK mode."
        ));
        let plain = TurnRequest {
            resume_session: "s1".into(),
            refresh_standing: true,
            ..req("hi")
        };
        assert_eq!(user_text(&plain), "hi");
    }

    #[test]
    fn model_effort_and_context() {
        let mut r = req("hi");
        r.model = "sonnet".into();
        r.flags.insert("effort".into(), "high".into());
        let args = build(&r, false);
        assert!(has_pair(&args, "--model", "sonnet"));
        assert!(has_pair(&args, "--effort", "high"));
        r.model = "claude-sonnet-4-6".into();
        r.flags.insert("context".into(), "1m".into());
        assert!(has_pair(
            &build(&r, false),
            "--model",
            "claude-sonnet-4-6[1m]"
        ));
    }

    #[test]
    fn fork_session() {
        let mut r = req("hi");
        r.resume_session = "sess-1".into();
        r.fork_session = true;
        let args = build(&r, false);
        assert!(has_pair(&args, "--resume", "sess-1") && has_flag(&args, "--fork-session"));
        r.fork_session = false;
        assert!(!has_flag(&build(&r, false), "--fork-session"));
        let mut no_resume = req("hi");
        no_resume.fork_session = true;
        assert!(!has_flag(&build(&no_resume, false), "--fork-session"));
    }

    #[test]
    fn ephemeral_skips_session_persistence() {
        let mut r = req("hi");
        assert!(!has_flag(&build(&r, false), "--no-session-persistence"));
        r.ephemeral = true;
        assert!(has_flag(&build(&r, false), "--no-session-persistence"));
    }

    #[test]
    fn stream_input_keeps_prompt_off_argv() {
        let mut r = req("huge-fork-history");
        r.prompt_on_stdin = true;
        assert!(stream_input(&r, false));
        let args = build(&r, stream_input(&r, false));
        assert!(!args.iter().any(|a| a == "huge-fork-history"));
        assert!(has_pair(&args, "--input-format", "stream-json"));
        let steer = req("do the thing");
        assert!(stream_input(&steer, true));
        let args = build(&steer, true);
        assert!(has_pair(&args, "--input-format", "stream-json"));
        assert!(!has_pair(&args, "-p", "do the thing"));
        assert!(!stream_input(&steer, false));
    }

    #[test]
    fn partials() {
        let mut r = req("hi");
        r.include_partials = true;
        assert!(has_flag(&build(&r, false), "--include-partial-messages"));
        assert!(!has_flag(
            &build(&req("hi"), false),
            "--include-partial-messages"
        ));
    }

    #[test]
    fn permission_mode() {
        assert!(has_pair(
            &build(&req("hi"), false),
            "--permission-mode",
            "dontAsk"
        ));
        let mut r = req("hi");
        r.permission_mode = PermissionMode::Bypass;
        assert!(has_pair(
            &build(&r, false),
            "--permission-mode",
            "bypassPermissions"
        ));
        r.host_mcp = host("http://127.0.0.1:1/t/mcp");
        assert!(!has_flag(&build(&r, false), "--permission-prompt-tool"));
        r.permission_mode = PermissionMode::Ask;
        let ask = build(&r, false);
        assert!(has_pair(&ask, "--permission-mode", "default"));
        assert!(has_pair(
            &ask,
            "--permission-prompt-tool",
            "mcp__app__permission_request"
        ));
    }

    #[test]
    fn disallowed_edit_tools_in_argv() {
        let mut ro = req("hi");
        ro.allowed_tools = strs(&["Read", "Bash", "mcp__app__report_finding"]);
        ro.permission_mode = PermissionMode::Bypass;
        assert!(has_pair(
            &build(&ro, false),
            "--disallowedTools",
            &format!("Edit,Write,NotebookEdit,{DENIED}")
        ));
        let mut coder = req("hi");
        coder.allowed_tools = strs(&["Read", "Edit", "Write", "Bash", "NotebookEdit"]);
        assert!(has_pair(&build(&coder, false), "--disallowedTools", DENIED));
        let todos: Vec<String> = TODO_BUILTINS.map(String::from).into();
        assert!(has_pair(
            &super::build(&coder, false, &todos, false),
            "--disallowedTools",
            &format!("{DENIED},{}", TODO_BUILTINS.join(","))
        ));
        let bare = build(&req("hi"), false);
        assert!(has_pair(&bare, "--disallowedTools", DENIED));
        assert!(has_flag(&bare, "--disable-slash-commands"));
    }

    #[test]
    fn completion_turn() {
        let mut r = req("hi");
        r.tools = Some(String::new());
        r.max_turns = 1;
        r.skip_thinking = true;
        let args = build(&r, false);
        assert!(has_pair(&args, "--tools", ""));
        assert!(!has_flag(&args, "--disallowedTools"));
        assert!(has_flag(&args, "--disable-slash-commands"));
        assert!(has_pair(&args, "--max-turns", "1"));
        assert!(!has_flag(&args, "--thinking"));
        let normal = build(&req("hi"), false);
        assert!(has_pair(&normal, "--thinking", "adaptive"));
        assert!(!has_flag(&normal, "--tools") && !has_flag(&normal, "--max-turns"));
    }

    #[test]
    fn mcp_config() {
        let stdio = TurnRequest {
            mcp_servers: vec![McpAttach {
                name: "fs".into(),
                command: "npx".into(),
                args: vec![
                    "-y".into(),
                    "@modelcontextprotocol/server-filesystem".into(),
                ],
                env: [("FOO".to_owned(), "bar".to_owned())].into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let raw = mcp_config_json(&stdio);
        assert!(
            raw.contains(r#""command":"npx""#) && raw.contains(r#""FOO":"bar""#),
            "{raw}"
        );

        let linear = TurnRequest {
            host_mcp: host("http://127.0.0.1:9/tok/mcp"),
            mcp_servers: vec![McpAttach {
                name: "linear".into(),
                url: "https://mcp.linear.app/mcp".into(),
                headers: [("Authorization".to_owned(), "Bearer lin_api_x".to_owned())].into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            mcp_config_json(&linear),
            r#"{"mcpServers":{"app":{"timeout":2147483647,"type":"http","url":"http://127.0.0.1:9/tok/mcp"},"linear":{"headers":{"Authorization":"Bearer lin_api_x"},"type":"http","url":"https://mcp.linear.app/mcp"}}}"#
        );
        assert_eq!(mcp_config_json(&TurnRequest::default()), "");
        let unnamed = TurnRequest {
            host_mcp: Some(HostMcp {
                name: " ".into(),
                url: "http://127.0.0.1:9/tok/mcp".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(mcp_config_json(&unnamed), "");
    }

    #[test]
    fn replace_system_prompt() {
        let r = TurnRequest {
            system_prompt: "You write SQL.".into(),
            append_system_prompt: "Be brief.".into(),
            turn_append_prompt: "Tab: orders.".into(),
            ..req("go")
        };
        let args = super::build(&r, false, &[], true);
        assert!(has_pair(&args, "--system-prompt", "You write SQL."));
        assert!(has_pair(&args, "--append-system-prompt", "Be brief."));
        assert!(has_pair(&args, "-p", "go\n\nTab: orders."));
        let args = build(&r, false);
        assert!(!has_flag(&args, "--system-prompt"));
        let empty = TurnRequest {
            append_system_prompt: "Be brief.".into(),
            ..req("go")
        };
        assert!(!has_flag(&super::build(&empty, false, &[], true), "--system-prompt"));

        let big = TurnRequest {
            system_prompt: "x".repeat(256 << 10),
            ..req("go")
        };
        let (args, spilled) = spill_append_prompt(super::build(&big, false, &[], true)).unwrap();
        assert!(has_flag(&args, "--system-prompt-file") && spilled.len() == 1);
    }

    /// A plan-sized append prompt never reaches argv over MAX_ARG_STRLEN.
    #[test]
    fn spill_large_append_prompt() {
        let sys = "x".repeat(256 << 10);
        let r = TurnRequest {
            system_prompt: sys.clone(),
            ..req("go")
        };
        let (args, spilled) = spill_append_prompt(build(&r, false)).unwrap();
        assert!(args.iter().all(|a| a.len() < 128 << 10));
        let i = args
            .iter()
            .position(|a| a == "--append-system-prompt-file")
            .expect("spilled");
        assert_eq!(std::fs::read_to_string(&args[i + 1]).unwrap(), sys);
        let path = args[i + 1].clone();
        drop(spilled);
        assert!(!std::path::Path::new(&path).exists());

        let small = TurnRequest {
            system_prompt: "short".into(),
            ..req("go")
        };
        let (args, spilled) = spill_append_prompt(build(&small, false)).unwrap();
        assert!(spilled.is_empty());
        assert!(has_pair(&args, "--append-system-prompt", "short"));
    }
}
