//! How an ACP agent is spawned: its argv, the environment it gets and loses,
//! and the switches that turn off [`AcpAgent::blocked_tools`].

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use saddler_core::PermissionMode;
use serde_json::{Map, Value, json};

use super::{AcpAgent, AcpEphemeral, AcpToolBlock};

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
    /// The saddler-owned settings dir the agent runs with (`--gemini-dir`),
    /// where it caches the schemas of its MCP tools.
    pub own_dir: Option<PathBuf>,
    /// The throwaway `--app-data-dir` ([`AcpEphemeral::AppDataDir`]),
    /// removed after the agent exits.
    pub scratch: Option<PathBuf>,
}

impl Launch {
    /// The launch. A gemini-dir agent gets a saddler-owned
    /// `<cache_dir>/acp-home/<id>` gemini dir (sign-in stays in the system
    /// keychain) holding the deny hook; OpenCode gets inline config. An
    /// `ephemeral` launch of an [`AcpEphemeral::AppDataDir`] agent keeps its
    /// data in a scratch dir inside that gemini dir.
    pub fn new(
        agent: &AcpAgent,
        bin: &Path,
        cache_dir: &Path,
        scrub: Vec<String>,
        permission_mode: PermissionMode,
        ephemeral: bool,
    ) -> Result<Self, String> {
        let mut l = Self {
            bin: bin.into(),
            args: agent.args.clone(),
            env: agent.env.clone(),
            scrub,
            own_dir: None,
            scratch: None,
        };
        match agent.tool_block {
            AcpToolBlock::None => {}
            AcpToolBlock::OpenCodeConfig => l.env.push((
                "OPENCODE_CONFIG_CONTENT".into(),
                opencode_config(agent, permission_mode).to_string(),
            )),
            AcpToolBlock::GeminiDirHook => {
                let home = cache_dir.join("acp-home").join(&agent.id);
                write_if_changed(
                    &home.join("config").join("hooks.json"),
                    &serde_json::to_string_pretty(&gemini_hooks(agent)).unwrap_or_default(),
                )?;
                l.args.push("--gemini-dir".into());
                l.args.push(home.to_string_lossy().into_owned());
                if ephemeral && agent.ephemeral == AcpEphemeral::AppDataDir {
                    // agy wants it relative to the gemini dir.
                    let rel = format!("ephemeral-{}-{}", std::process::id(), next_seq());
                    l.args.push("--app-data-dir".into());
                    l.args.push(rel.clone());
                    l.scratch = Some(home.join(rel));
                }
                l.own_dir = Some(home);
            }
        }
        Ok(l)
    }

    pub fn remove_scratch(&self) {
        if let Some(d) = &self.scratch
            && let Err(e) = std::fs::remove_dir_all(d)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("remove {}: {e}", d.display());
        }
    }
}

/// `{"permission": {"<tool>": "deny", …}}`. Outside bypass, edits, shell
/// and fetches are set to `ask` so each one reaches the permission gate
/// (OpenCode's own default allows everything).
pub fn opencode_config(agent: &AcpAgent, permission_mode: PermissionMode) -> Value {
    let ask = ["edit", "bash", "webfetch"]
        .into_iter()
        .filter(|_| permission_mode != PermissionMode::Bypass)
        .map(|t| (t.to_owned(), "ask".into()));
    let deny = agent
        .blocked_tools
        .iter()
        .map(|(tool, _)| (tool.clone(), "deny".into()));
    json!({ "permission": ask.chain(deny).collect::<Map<String, Value>>() })
}

/// One `PreToolUse` hook per blocked tool that denies the call and names
/// the tool to use instead. Hook commands run through `sh -c`.
pub fn gemini_hooks(agent: &AcpAgent) -> Value {
    let rules: Vec<Value> = agent
        .blocked_tools
        .iter()
        .map(|(tool, instead)| {
            let reason = if instead.is_empty() {
                "Not available here.".to_owned()
            } else {
                format!("Not available here. Use {instead} instead.")
            };
            let out = json!({"decision": "deny", "reason": reason});
            json!({
                "matcher": format!("^{tool}$"),
                "hooks": [{"type": "command", "command": format!("printf '%s' '{out}'")}],
            })
        })
        .collect();
    json!({ "saddler": { "PreToolUse": rules } })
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
    use super::super::builtin_agent;
    use super::*;

    #[test]
    fn opencode_denies_through_inline_config() {
        let oc = builtin_agent("opencode").unwrap();
        let config = |mode| {
            let l = Launch::new(
                &oc,
                Path::new("/bin/opencode"),
                Path::new("/nowhere"),
                vec![],
                mode,
                true,
            )
            .unwrap();
            assert_eq!(l.args, ["acp"]);
            let (k, v) = &l.env[0];
            assert_eq!(k, "OPENCODE_CONFIG_CONTENT");
            serde_json::from_str::<Value>(v).unwrap()["permission"].clone()
        };
        for mode in [
            PermissionMode::Ask,
            PermissionMode::Deny,
            PermissionMode::Bypass,
        ] {
            let p = config(mode);
            assert_eq!(p["question"], "deny", "{mode:?}");
            for t in ["edit", "bash", "webfetch"] {
                let want = if mode == PermissionMode::Bypass {
                    Value::Null
                } else {
                    "ask".into()
                };
                assert_eq!(p[t], want, "{mode:?} {t}");
            }
        }
    }

    #[test]
    fn antigravity_gets_its_own_home_with_the_deny_hook() {
        let dir = tempfile::tempdir().unwrap();
        let mut agy = builtin_agent("antigravity").unwrap();
        agy.blocked_tools
            .push(("send_message".into(), "mcp__app__message".into()));
        let launch = || {
            Launch::new(
                &agy,
                Path::new("/bin/agy"),
                dir.path(),
                vec![],
                PermissionMode::Ask,
                false,
            )
            .unwrap()
        };
        let l = launch();
        let home = dir.path().join("acp-home/antigravity");
        assert_eq!(l.args, ["acp", "--gemini-dir", &home.to_string_lossy()]);
        let hooks: Value =
            serde_json::from_str(&std::fs::read_to_string(home.join("config/hooks.json")).unwrap())
                .unwrap();
        let rules = hooks["saddler"]["PreToolUse"].as_array().unwrap();
        assert_eq!(rules.len(), agy.blocked_tools.len());
        let run = |matcher: &str| {
            let rule = rules.iter().find(|r| r["matcher"] == matcher).unwrap();
            let cmd = rule["hooks"][0]["command"].as_str().unwrap();
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .output()
                .unwrap();
            serde_json::from_slice::<Value>(&out.stdout).unwrap()
        };
        let out = run("^schedule$");
        assert_eq!(out["decision"], "deny");
        assert_eq!(out["reason"], "Not available here.");
        assert_eq!(
            run("^send_message$")["reason"],
            "Not available here. Use mcp__app__message instead."
        );
        launch();

        let eph = Launch::new(
            &agy,
            Path::new("/bin/agy"),
            dir.path(),
            vec![],
            PermissionMode::Ask,
            true,
        )
        .unwrap();
        assert_eq!(eph.args[3], "--app-data-dir");
        assert!(!Path::new(&eph.args[4]).is_absolute());
        assert_eq!(eph.scratch, Some(home.join(&eph.args[4])));
        assert_eq!(l.scratch, None);
    }

    #[test]
    fn grok_launches_without_foreign_skills() {
        let grok = builtin_agent("grok").unwrap();
        let l = Launch::new(
            &grok,
            Path::new("/bin/grok"),
            Path::new("/nowhere"),
            vec!["SECRET".into()],
            PermissionMode::Ask,
            true,
        )
        .unwrap();
        assert_eq!(l.args, ["agent", "stdio"]);
        let env: Vec<_> = l.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        assert_eq!(
            env,
            [
                "GROK_CLAUDE_SKILLS_ENABLED=0",
                "GROK_CURSOR_SKILLS_ENABLED=0"
            ]
        );
        assert_eq!(l.scrub, ["SECRET"]);
    }
}
