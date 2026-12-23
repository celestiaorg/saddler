//! How an ACP agent is spawned: its argv, the environment it gets and loses,
//! and the switches that turn off [`AcpAgent::blocked_tools`] and the tools
//! the turn always refuses.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value, json};

use super::turn::{Policy, Verdict, display};
use super::{AcpAgent, AcpToolBlock};

/// Builtins OpenCode and Grok switch as a class: OpenCode's permission key,
/// Grok's rule name, the names an allowlist may use, and the ACP kind. A
/// subagent can do whatever its own tools can, so it counts as a command.
const CLASSES: [(&str, &str, &[&str], &str); 4] = [
    ("edit", "Edit", &["edit", "write", "Edit", "Write"], "edit"),
    ("bash", "Bash", &["bash", "execute", "Bash"], "execute"),
    (
        "webfetch",
        "WebFetch",
        &["webfetch", "fetch", "WebFetch"],
        "fetch",
    ),
    ("task", "Agent", &["task", "Task"], "execute"),
];

/// The allowlist names and ACP kind of the class a call named `raw` is in, for
/// an agent switched by class: the gate must grant what the launch left on.
pub fn class(block: AcpToolBlock, raw: &str) -> Option<(&'static [&'static str], &'static str)> {
    let by_class = matches!(block, AcpToolBlock::OpenCodeConfig | AcpToolBlock::GrokDeny);
    CLASSES
        .into_iter()
        .find(|(_, _, names, _)| by_class && names.contains(&raw))
        .map(|(_, _, names, kind)| (names, kind))
}

/// Antigravity tools that only read, or that ask on their own (MCP calls),
/// across its releases.
const GEMINI_READS: [&str; 13] = [
    "view_file",
    "view_file_outline",
    "view_code_item",
    "list_dir",
    "find_by_name",
    "grep_search",
    "codebase_search",
    "command_status",
    "search_web",
    "update_steps",
    "call_mcp_tool",
    "list_resources",
    "read_resource",
];

/// The rest of Antigravity's tools that have a name in an allowlist, with
/// their ACP kind. Any other tool counts as a command.
const GEMINI_TOOLS: [(&str, &str); 13] = [
    ("write_file", "edit"),
    ("write_to_file", "edit"),
    ("create_file", "edit"),
    ("edit_file", "edit"),
    ("replace_file_content", "edit"),
    ("multi_replace_file_content", "edit"),
    ("notebook_edit", "edit"),
    ("delete_file", "delete"),
    ("run_command", "execute"),
    ("send_command_input", "execute"),
    ("read_url_content", "fetch"),
    ("invoke_subagent", "execute"),
    ("browser_subagent", "execute"),
];

/// The agent's state (sessions, caches, plans) in its gemini dir.
const GEMINI_STATE: &str = "antigravity-cli";

/// Hook command for `read_file` on a turn that refuses reads outside the
/// working directory: denies those, plus the relative and `..` paths the gate
/// refuses, because a rejected request ends the turn. Everything else goes to
/// the gate, also when the call cannot be parsed. Hooks get the call on stdin
/// and run in the dir of `hooks.json`.
// simplify: a symlink in the working directory that leads out of it still
// goes to the gate, whose refusal ends the turn; resolve it here if it matters.
const READ_HOOK: &str = r#"in=$(cat)
arg() { printf '%s\n' "$in" | sed -n 's/.*"'"$1"'": *"\([^"\]*\)".*/\1/p'; }
real() { [ -n "$1" ] && (cd "$1" && pwd -P) 2>/dev/null; }
p=$(arg Path)
cwd=$(real "$(arg cwd)")
own=$(real ../../../antigravity-cli)
out='{"decision":"force_ask","reason":"Needs permission."}'
no='{"decision":"deny","reason":"Only absolute paths in the working directory can be read on this turn."}'
case $p in
'') ;;
[!/]*|*/..|*/../*) out=$no ;;
*) d=$p
   while [ ! -d "${d:-/}" ]; do d=${d%/*}; done
   case $(real "${d:-/}")/ in "${cwd%/}"/*|"${own%/}"/*) ;; *) out=$no ;; esac ;;
esac
printf '%s' "$out""#;

/// One spawn of an agent.
#[derive(Debug, Clone, Default)]
pub struct Launch {
    pub bin: PathBuf,
    /// Arguments after the binary.
    pub args: Vec<String>,
    /// Variables set on the agent.
    pub env: Vec<(String, String)>,
    /// Variables removed from the agent (tracker secrets).
    pub scrub: Vec<String>,
    /// The state dir below the saddler-owned `--gemini-dir`, where the agent
    /// caches the schemas of its MCP tools and keeps its plans. The hooks that
    /// enforce the policy are outside it.
    pub own_dir: Option<PathBuf>,
    /// Sent as `clientInfo`.
    pub client: crate::ClientInfo,
}

impl Launch {
    /// The launch. A gemini-dir agent gets a saddler-owned gemini dir (sign-in
    /// stays in the system keychain) holding the hooks of this `policy`;
    /// OpenCode gets inline config, Grok flags. `model` is the turn's model
    /// (empty for a probe).
    pub fn new(
        agent: &AcpAgent,
        bin: &Path,
        cache_dir: &Path,
        scrub: Vec<String>,
        policy: &Policy,
        model: &str,
    ) -> Result<Self, String> {
        let mut l = Self {
            bin: bin.into(),
            args: agent.args.clone(),
            env: agent.env.clone(),
            scrub,
            own_dir: None,
            client: Default::default(),
        };
        match agent.tool_block {
            AcpToolBlock::None => {}
            AcpToolBlock::OpenCodeConfig => l.env.push((
                "OPENCODE_CONFIG_CONTENT".into(),
                opencode_config(agent, policy, model).to_string(),
            )),
            AcpToolBlock::GeminiDirHook => {
                let base = cache_dir.join("acp-home").join(&agent.id);
                let home = gemini_home(&base, &gemini_hooks(agent, policy))?;
                l.args.push("--gemini-dir".into());
                l.args.push(home.to_string_lossy().into_owned());
                l.own_dir = Some(base.join(GEMINI_STATE));
            }
            AcpToolBlock::GrokDeny => {
                l.args.splice(0..0, grok_flags(policy));
            }
        }
        Ok(l)
    }
}

/// `{"permission": {"<tool>": "deny", …}}`. A builtin the turn always refuses
/// is denied, which removes it from the model: OpenCode ends the turn when a
/// request is rejected. Outside bypass the rest are set to `ask` so each call
/// reaches the permission gate (OpenCode's own default allows everything).
/// An `openai/<id>` model is declared too, so a ChatGPT model newer than
/// OpenCode's catalog still runs.
pub fn opencode_config(agent: &AcpAgent, policy: &Policy, model: &str) -> Value {
    let outside: (&str, &str, &[&str], &str) =
        ("external_directory", "", &["external_directory"], "other");
    let turn = CLASSES
        .into_iter()
        .chain([outside])
        .filter(|_| !policy.unrestricted())
        .map(|(key, _, names, kind)| {
            let refused = policy.verdict(names, kind) == Verdict::Refuse;
            (key.to_owned(), if refused { "deny" } else { "ask" }.into())
        });
    let blocked = agent
        .blocked_tools
        .iter()
        .map(|(tool, _)| (tool.clone(), "deny".into()));
    let mut config = json!({ "permission": turn.chain(blocked).collect::<Map<String, Value>>() });
    if let Some(id) = model.strip_prefix("openai/").filter(|id| !id.is_empty()) {
        config["provider"]["openai"]["models"][id] = json!({});
    }
    config
}

/// Grok's global flags: a `--deny` rule per builtin the turn always refuses,
/// and its ask mode over whatever the user configured.
fn grok_flags(policy: &Policy) -> Vec<String> {
    if policy.unrestricted() {
        return Vec::new();
    }
    let mut out = vec!["--permission-mode".to_owned(), "default".to_owned()];
    for (_, rule, names, kind) in CLASSES {
        if policy.verdict(names, kind) == Verdict::Refuse {
            out.extend(["--deny".to_owned(), rule.to_owned()]);
        }
    }
    out
}

/// `PreToolUse` hooks for [`AcpAgent::blocked_tools`] (denied, naming the tool
/// to use instead) and the turn's `policy`. Antigravity writes files without
/// asking and ends the turn when a request is rejected, so outside bypass a
/// tool the turn always refuses is denied, and any other that is not a known
/// read is forced to ask the permission gate. So are file reads, which it
/// does not ask about outside the working directory either; [`READ_HOOK`]
/// denies those the turn always refuses. Hook commands run through `sh -c`.
pub fn gemini_hooks(agent: &AcpAgent, policy: &Policy) -> Value {
    let hook = |matcher: String, decision: &str, reason: &str| {
        let out = json!({"decision": decision, "reason": reason});
        json!({
            "matcher": matcher,
            "hooks": [{"type": "command", "command": format!("printf '%s' '{out}'")}],
        })
    };
    let mut rules: Vec<Value> = agent
        .blocked_tools
        .iter()
        .map(|(tool, instead)| {
            let reason = if instead.is_empty() {
                "Not available here.".to_owned()
            } else {
                format!("Not available here. Use {instead} instead.")
            };
            hook(format!("^{tool}$"), "deny", &reason)
        })
        .collect();
    if !policy.unrestricted() {
        let blocked = |tool: &str| agent.blocked_tools.iter().any(|(t, _)| t == tool);
        let rule = |matcher: String, verdict| match verdict {
            Verdict::Refuse => hook(matcher, "deny", "Not available on this turn."),
            _ => hook(matcher, "force_ask", "Needs permission."),
        };
        for (tool, kind) in GEMINI_TOOLS.into_iter().filter(|(t, _)| !blocked(t)) {
            let shown = display(tool, "").name;
            rules.push(rule(
                format!("^{tool}$"),
                policy.verdict(&[tool, &shown], kind),
            ));
        }
        // The gate tells a read inside the working directory from one outside.
        let mut read = hook("^read_file$".into(), "force_ask", "Needs permission.");
        if policy.verdict(&["read_file", "Read"], "read") == Verdict::Refuse {
            read["hooks"][0]["command"] = READ_HOOK.into();
        }
        rules.push(read);
        let mut known: Vec<&str> = GEMINI_READS.to_vec();
        known.push("read_file");
        known.extend(GEMINI_TOOLS.map(|(t, _)| t));
        known.extend(agent.blocked_tools.iter().map(|(t, _)| t.as_str()));
        // MCP tools an older release names one by one; they ask on their own.
        known.push("mcp_*");
        rules.push(rule(
            format!("^{}$", none_of(&known)),
            policy.verdict(&[], "execute"),
        ));
    }
    json!({ "saddler": { "PreToolUse": rules } })
}

/// A regex for every string but `names`; a name ending in `*` stands for all
/// that start with it. Antigravity's regexes have no lookahead.
fn none_of(names: &[&str]) -> String {
    let mut firsts: Vec<char> = names.iter().filter_map(|n| n.chars().next()).collect();
    firsts.sort_unstable();
    firsts.dedup();
    if firsts.is_empty() {
        return if names.is_empty() { ".*" } else { ".+" }.into();
    }
    let mut alts = vec![format!("[^{}].*", firsts.iter().collect::<String>())];
    for c in firsts {
        let rest: Vec<&str> = names.iter().filter_map(|n| n.strip_prefix(c)).collect();
        if rest.contains(&"*") {
            continue;
        }
        alts.push(format!("{c}{}", none_of(&rest)));
    }
    let end = if names.contains(&"") { "" } else { "?" };
    format!("({}){end}", alts.join("|"))
}

/// A gemini dir under `base` with these hooks. Turns with other hooks may run
/// at the same time, so each set has its own dir, named by its contents; the
/// agent's state (sessions, caches) is one dir they all link to, so a session
/// resumes under any of them.
fn gemini_home(base: &Path, hooks: &Value) -> Result<PathBuf, String> {
    let body = serde_json::to_string_pretty(hooks).unwrap_or_default();
    let mut hash = DefaultHasher::new();
    body.hash(&mut hash);
    let home = base.join("hooks").join(format!("{:016x}", hash.finish()));
    write_if_changed(&home.join("config").join("hooks.json"), &body)?;
    let state = base.join(GEMINI_STATE);
    std::fs::create_dir_all(&state).map_err(|e| format!("{}: {e}", state.display()))?;
    let link = home.join(GEMINI_STATE);
    match std::os::unix::fs::symlink(Path::new("../..").join(GEMINI_STATE), &link) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            Err(format!("{}: {e}", link.display()))
        }
        _ => Ok(home),
    }
}

fn next_seq() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Replaces `path` atomically when its contents differ, so concurrent turns
/// never read a half-written file.
fn write_if_changed(path: &Path, body: &str) -> Result<(), String> {
    if std::fs::read_to_string(path).is_ok_and(|cur| cur == body) {
        return Ok(());
    }
    let err = |e: std::io::Error| format!("{}: {e}", path.display());
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(err)?;
    let tmp = dir.join(format!(".hooks.json.{}.{}", std::process::id(), next_seq()));
    std::fs::write(&tmp, body).map_err(err)?;
    std::fs::rename(&tmp, path).map_err(err)
}

#[cfg(test)]
mod tests {
    use saddler_core::{PermissionMode, TurnRequest};

    use super::super::builtin_agent;
    use super::*;

    fn policy(mode: PermissionMode, read_only: bool, allowed: &[&str]) -> Policy {
        let req = TurnRequest {
            permission_mode: mode,
            read_only,
            allowed_tools: (!allowed.is_empty())
                .then(|| allowed.iter().map(|t| (*t).to_owned()).collect()),
            ..Default::default()
        };
        Policy::new(&req, true)
    }

    fn launch(id: &str, cache: &Path, policy: &Policy) -> Launch {
        let agent = builtin_agent(id).unwrap();
        Launch::new(&agent, Path::new("/bin/x"), cache, vec![], policy, "").unwrap()
    }

    #[test]
    fn opencode_denies_what_the_turn_always_refuses() {
        use PermissionMode::{Ask, Bypass, Deny};
        // edit, bash, webfetch, task, external_directory
        for (p, want) in [
            (policy(Ask, false, &[]), ["ask"; 5]),
            (policy(Deny, false, &[]), ["deny"; 5]),
            (policy(Bypass, false, &[]), [""; 5]),
            (
                policy(Deny, false, &["Write", "Bash"]),
                ["ask", "ask", "deny", "deny", "deny"],
            ),
            (
                policy(Deny, false, &["Edit", "Bash(git diff:*)"]),
                ["ask", "deny", "deny", "deny", "deny"],
            ),
            (
                policy(Ask, true, &["Edit"]),
                ["deny", "ask", "ask", "ask", "ask"],
            ),
            (
                policy(Bypass, true, &[]),
                ["deny", "deny", "ask", "deny", "ask"],
            ),
            (
                Policy::new(
                    &TurnRequest {
                        permission_mode: Ask,
                        ..Default::default()
                    },
                    false,
                ),
                ["deny"; 5],
            ),
        ] {
            let l = launch("opencode", Path::new("/nowhere"), &p);
            assert_eq!(l.args, ["acp"]);
            let (k, v) = &l.env[0];
            assert_eq!(k, "OPENCODE_CONFIG_CONTENT");
            let got = &serde_json::from_str::<Value>(v).unwrap()["permission"];
            assert_eq!(got["question"], "deny");
            let keys = ["edit", "bash", "webfetch", "task", "external_directory"];
            assert_eq!(
                keys.map(|k| got[k].as_str().unwrap_or_default()),
                want,
                "{p:?}"
            );
        }
    }

    #[test]
    fn opencode_is_told_of_a_chatgpt_model_newer_than_its_catalog() {
        let oc = builtin_agent("opencode").unwrap();
        let c = opencode_config(&oc, &Policy::default(), "openai/gpt-6-luna");
        assert_eq!(c["provider"]["openai"]["models"]["gpt-6-luna"], json!({}));
        for other in ["", "opencode/big-pickle", "openai/"] {
            let c = opencode_config(&oc, &Policy::default(), other);
            assert!(c.get("provider").is_none(), "{other}: {c}");
        }
    }

    fn matches(pattern: &str, tool: &str) -> bool {
        let script = r#"printf '%s\n' "$1" | grep -Eq -- "$2""#;
        let mut cmd = std::process::Command::new("sh");
        let status = cmd.args(["-c", script, "sh", tool, pattern]).status();
        status.unwrap().success()
    }

    fn run_hook(cmd: &str, dir: &Path, stdin: &str) -> Value {
        use std::process::Stdio;
        let mut child = std::process::Command::new("sh")
            .args(["-c", cmd])
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // A hook that ignores its input may be gone before it is written.
        let _ = std::io::Write::write_all(&mut child.stdin.take().unwrap(), stdin.as_bytes());
        serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap()
    }

    /// The decision and reason the hooks give `tool`; `None` lets it through.
    fn decide(hooks: &Value, tool: &str) -> Option<(String, String)> {
        let rules = hooks["saddler"]["PreToolUse"].as_array().unwrap();
        let mut hits = rules
            .iter()
            .filter(|r| matches(r["matcher"].as_str().unwrap(), tool));
        let rule = hits.next()?;
        assert!(hits.next().is_none(), "{tool} matches twice");
        let cmd = rule["hooks"][0]["command"].as_str().unwrap();
        let v = run_hook(cmd, Path::new("."), "");
        let s = |k: &str| v[k].as_str().unwrap().to_owned();
        Some((s("decision"), s("reason")))
    }

    #[test]
    fn antigravity_hooks_follow_the_policy() {
        use PermissionMode::{Ask, Bypass, Deny};
        let mut agy = builtin_agent("antigravity").unwrap();
        agy.blocked_tools
            .push(("send_message".into(), "mcp__app__message".into()));
        let tools = ["write_file", "run_command", "invoke_subagent", "brand_new"];
        for (p, want) in [
            (policy(Ask, false, &[]), ["force_ask"; 4]),
            (policy(Deny, false, &[]), ["deny"; 4]),
            (policy(Bypass, true, &[]), ["deny"; 4]),
            (policy(Bypass, false, &[]), [""; 4]),
            (
                policy(Deny, false, &["Write", "Bash"]),
                ["force_ask", "force_ask", "deny", "deny"],
            ),
            (
                policy(Ask, true, &["Write"]),
                ["deny", "force_ask", "force_ask", "force_ask"],
            ),
        ] {
            let hooks = gemini_hooks(&agy, &p);
            let got = tools.map(|t| decide(&hooks, t).map_or(String::new(), |(d, _)| d));
            assert_eq!(got, want, "{p:?}");
            for t in ["search_web", "call_mcp_tool", "mcp_app_add", "update_steps"] {
                assert_eq!(decide(&hooks, t), None, "{t} {p:?}");
            }
            let read = decide(&hooks, "read_file").map(|(d, _)| d);
            assert_eq!(read.is_some(), !p.unrestricted());
            assert!(read.is_none_or(|d| d == "force_ask"));
            let deny = |reason: &str| Some(("deny".to_owned(), reason.to_owned()));
            assert_eq!(decide(&hooks, "schedule"), deny("Not available here."));
            assert_eq!(
                decide(&hooks, "send_message"),
                deny("Not available here. Use mcp__app__message instead.")
            );
        }
    }

    /// A rejected request ends the turn, so the hook denies what the gate
    /// would refuse.
    #[test]
    fn antigravity_denies_outside_reads_in_the_hook() {
        use PermissionMode::{Ask, Deny};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let wt = root.join("my wt");
        for d in ["my wt/src", "my wt-2"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(wt.join("src/a.rs"), "").unwrap();
        std::os::unix::fs::symlink(&wt, root.join("link")).unwrap();
        let decision = |p: &Policy, cwd: &Path, path: &str| {
            let l = launch("antigravity", root, p);
            let config = Path::new(&l.args[2]).join("config");
            let hooks = std::fs::read_to_string(config.join("hooks.json")).unwrap();
            let hooks: Value = serde_json::from_str(&hooks).unwrap();
            let rules = hooks["saddler"]["PreToolUse"].as_array().unwrap();
            let read = rules.iter().find(|r| r["matcher"] == "^read_file$");
            let cmd = read.unwrap()["hooks"][0]["command"].as_str().unwrap();
            let call = json!({
                "cwd": cwd,
                "lastUserInput": "\"Path\":\"/etc/hosts\"",
                "toolCall": {"name": "read_file", "args": {"Path": path, "StartLine": 1}},
            });
            run_hook(cmd, &config, &call.to_string())["decision"].clone()
        };
        let at = |p: &str| root.join(p).to_string_lossy().into_owned();
        let state = launch("antigravity", root, &policy(Deny, false, &[]));
        let state = state.own_dir.unwrap().join("mcp/app/add.json");
        let deny = policy(Deny, false, &[]);
        for (path, want) in [
            (at("my wt/src/a.rs"), "force_ask"),
            (at("my wt"), "force_ask"),
            (at("my wt/no/such"), "force_ask"),
            (at("link/src/a.rs"), "force_ask"),
            (state.to_string_lossy().into_owned(), "force_ask"),
            (at("my wt/odd\"name"), "force_ask"),
            (at("my wt-2/x"), "deny"),
            (at("my wt/../x"), "deny"),
            (at("acp-home/antigravity/hooks/x"), "deny"),
            ("src/a.rs".into(), "deny"),
            ("/etc/hosts".into(), "deny"),
            ("/no/such".into(), "deny"),
        ] {
            assert_eq!(decision(&deny, &wt, &path), want, "{path}");
            for p in [policy(Ask, false, &[]), policy(Deny, false, &["Read"])] {
                assert_eq!(decision(&p, &wt, &path), "force_ask", "{path}");
            }
        }
        assert_eq!(decision(&deny, Path::new("/"), "/etc/hosts"), "force_ask");
    }

    #[test]
    fn none_of_matches_all_but_the_names() {
        let re = format!("^{}$", none_of(&["read", "readme", "mcp_*"]));
        for t in ["read", "readme", "mcp_", "mcp_x"] {
            assert!(!matches(&re, t), "{t}");
        }
        for t in [
            "", "r", "rea", "reads", "readm", "readmes", "mcp", "mcpx", "x", "xread",
        ] {
            assert!(matches(&re, t), "{t}");
        }
    }

    #[test]
    fn antigravity_turns_share_state_but_not_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("acp-home/antigravity");
        let home = |mode| {
            let l = launch("antigravity", dir.path(), &policy(mode, false, &[]));
            assert_eq!(l.args[..2], ["acp", "--gemini-dir"]);
            assert_eq!(l.own_dir, Some(base.join(GEMINI_STATE)));
            PathBuf::from(&l.args[2])
        };
        let (ask, deny) = (home(PermissionMode::Ask), home(PermissionMode::Deny));
        assert_eq!(home(PermissionMode::Ask), ask);
        let hooks = |h: &Path| std::fs::read_to_string(h.join("config/hooks.json")).unwrap();
        assert_ne!(hooks(&ask), hooks(&deny));
        std::fs::write(ask.join("antigravity-cli/session"), "s").unwrap();
        assert!(deny.join("antigravity-cli/session").is_file());
        assert!(base.join("antigravity-cli/session").is_file());
    }

    #[test]
    fn grok_denies_what_the_turn_always_refuses() {
        use PermissionMode::{Ask, Bypass, Deny};
        let args = |p: &Policy| launch("grok", Path::new("/nowhere"), p).args.join(" ");
        let agent = "agent --no-leader stdio";
        assert_eq!(args(&policy(Bypass, false, &[])), agent);
        assert_eq!(
            args(&policy(Ask, false, &[])),
            format!("--permission-mode default {agent}")
        );
        assert_eq!(
            args(&policy(Deny, false, &["Bash"])),
            format!("--permission-mode default --deny Edit --deny WebFetch --deny Agent {agent}")
        );
        assert_eq!(
            args(&policy(Bypass, true, &["Edit"])),
            format!("--permission-mode default --deny Edit --deny Bash --deny Agent {agent}")
        );
    }

    #[test]
    fn grok_launches_without_foreign_skills() {
        let l = launch("grok", Path::new("/nowhere"), &Policy::default());
        let env: Vec<_> = l.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        assert_eq!(
            env,
            [
                "GROK_CLAUDE_SKILLS_ENABLED=0",
                "GROK_CURSOR_SKILLS_ENABLED=0"
            ]
        );
    }
}
