//! A fake ACP agent: an OpenCode-shaped provider whose agent is a `/bin/sh`
//! script, plus readers for what the script logged.

use std::path::Path;
use std::time::Duration;

use saddler_core::{Provider, ProviderError, TurnContext, TurnRequest, TurnResult};
use saddler_providers::acp::{AcpConfig, AcpProvider, AcpToolBlock, builtin_agent};

/// `id_of` reads a request id; `reply ID JSON` answers it; `upd JSON` sends a
/// session/update; `next` reads and logs one line. The prelude answers
/// `initialize` with `$INIT`.
pub const PRELUDE: &str = r#"id_of() { printf '%s' "$1" | sed -n 's/^{"id":\([0-9][0-9]*\),.*/\1/p'; }
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"; }
upd() { printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":%s}}\n' "$1"; }
next() { read -r line || exit 0; printf '%s\n' "$line" >> "$LOG"; }
next; reply "$(id_of "$line")" "$INIT"
"#;

pub const CAPS: &str = r#"{"protocolVersion":1,"agentCapabilities":{"loadSession":true,"promptCapabilities":{"image":true},"sessionCapabilities":{"resume":{},"close":{}}},"agentInfo":{"name":"Fake","version":"9.9.9"}}"#;

pub const PERMISSION_OPTIONS: &str =
    r#"[{"optionId":"once","kind":"allow_once"},{"optionId":"no","kind":"reject_once"}]"#;

/// An OpenCode provider whose agent is `sh <dir>/agent.sh`.
pub fn fake(dir: &Path, caps: &str, body: &str) -> AcpProvider {
    fake_as("opencode", dir, caps, body)
}

pub fn fake_as(id: &str, dir: &Path, caps: &str, body: &str) -> AcpProvider {
    AcpProvider::new(fake_config(id, dir, caps, body))
}

pub fn fake_config(id: &str, dir: &Path, caps: &str, body: &str) -> AcpConfig {
    let script = dir.join("agent.sh");
    std::fs::write(
        &script,
        format!(
            "LOG='{}'\nINIT='{caps}'\n{PRELUDE}{body}",
            dir.join("log").display()
        ),
    )
    .unwrap();
    let mut agent = builtin_agent(id).unwrap();
    agent.args = vec![script.to_string_lossy().into_owned()];
    let bin = if agent.tool_block == AcpToolBlock::GrokDeny {
        // `sh` does not know Grok's flags.
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/grok.sh")
    } else {
        "/bin/sh"
    };
    AcpConfig {
        agent,
        bin: Some(bin.into()),
        cache_dir: Some(dir.join("cache")),
        ..Default::default()
    }
}

pub fn logged(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("log"))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

pub fn find(log: &[String], method: &str) -> String {
    log.iter()
        .find(|l| l.contains(&format!(r#""method":"{method}""#)))
        .cloned()
        .unwrap_or_default()
}

pub fn answered(log: &[String], id: &str, option: &str) -> bool {
    log.contains(&format!(
        r#"{{"id":{id},"jsonrpc":"2.0","result":{{"outcome":{{"optionId":"{option}","outcome":"selected"}}}}}}"#
    ))
}

/// A shell snippet: ask permission for `tool_call` as request `id`, then
/// wait for the answer.
pub fn ask(id: u32, tool_call: &str) -> String {
    format!(
        "printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"session/request_permission\",\"params\":{{\"sessionId\":\"s1\",\"toolCall\":{tool_call},\"options\":{PERMISSION_OPTIONS}}}}}'\nnext\n"
    )
}

pub async fn run(
    p: &AcpProvider,
    req: TurnRequest,
    cx: TurnContext,
) -> Result<TurnResult, ProviderError> {
    tokio::time::timeout(Duration::from_secs(10), p.run_turn(req, cx))
        .await
        .expect("turn hung")
}
