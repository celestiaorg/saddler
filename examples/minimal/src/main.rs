//! One agent turn with one custom tool, recorded into an in-memory store.
//!
//! ```text
//! cargo run -p minimal                      # Claude Code
//! cargo run -p minimal -- codex
//! cargo run -p minimal -- opencode "What is 19 + 23? Use the add tool."
//! cargo run -p minimal -- antigravity      # any built-in ACP agent id
//! ```

use std::error::Error;
use std::sync::Arc;

use saddler::providers::acp::{AcpConfig, AcpProvider, builtin_agent};
use saddler::providers::claude::{ClaudeConfig, ClaudeProvider};
use saddler::providers::codex::{CodexConfig, CodexProvider};
use saddler::store::memory::MemoryStore;
use saddler::store::{NewMessage, NewSession, Recorder, SessionStore};
use saddler::{
    AgentEvent, Availability, ContentBlock, EventSink, Provider, Role, StreamStatus, ToolCallMeta,
    ToolHost, ToolOutcome, ToolSpec, TurnContext, TurnRequest,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// The MCP server name; the model sees the tool as `mcp__demo__add`.
const SERVER: &str = "demo";

/// The app's tools. The MCP server applies the turn's allowlist, so this
/// host ignores `allowed`.
struct Adder;

#[async_trait::async_trait]
impl ToolHost for Adder {
    fn tools(&self, _allowed: Option<&[String]>) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "add".into(),
            description: "Adds two numbers.".into(),
            schema: json!({
                "type": "object",
                "properties": {"a": {"type": "number"}, "b": {"type": "number"}},
                "required": ["a", "b"],
            }),
            ..Default::default()
        }]
    }

    async fn call(&self, name: &str, args: &str, _meta: ToolCallMeta) -> ToolOutcome {
        let args: Value = serde_json::from_str(args).unwrap_or_default();
        match (name, args["a"].as_f64(), args["b"].as_f64()) {
            ("add", Some(a), Some(b)) => ToolOutcome {
                text: (a + b).to_string(),
                ..Default::default()
            },
            _ => ToolOutcome {
                text: format!("bad call: {name} {args}"),
                is_error: true,
                ..Default::default()
            },
        }
    }
}

fn provider(name: &str) -> Result<Box<dyn Provider>, String> {
    Ok(match name {
        "claude" => Box::new(ClaudeProvider::new(ClaudeConfig::default())),
        "codex" => Box::new(CodexProvider::new(CodexConfig::default())),
        acp => Box::new(AcpProvider::new(AcpConfig {
            agent: builtin_agent(acp).ok_or_else(|| {
                format!("unknown provider {name:?}: claude | codex | opencode | antigravity | grok")
            })?,
            ..Default::default()
        })),
    })
}

fn print_event(ev: &AgentEvent) {
    match ev {
        AgentEvent::Init { model, .. } => println!("[init] model={model}"),
        AgentEvent::Text { text, .. } => println!("[text] {text}"),
        AgentEvent::Step(s) => println!("[tool] {} {}", s.name, s.input),
        AgentEvent::ToolResult(r) => println!("[result] {} error={}", r.text, r.is_error),
        AgentEvent::TurnEnd(r) => println!("[end] {} in {} ms", r.subtype, r.duration_ms),
        other => println!("[{}]", other.kind()),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let provider = provider(&args.next().unwrap_or_else(|| "claude".into()))?;
    let prompt = args
        .next()
        .unwrap_or_else(|| "What is 2 + 40? Use the add tool, then reply with the sum.".into());
    if let Availability::Unavailable(why) = provider.availability() {
        return Err(why.into());
    }

    // Serve the tool host to this turn; dropping `_reg` revokes the URL.
    let mcp = saddler::mcp::Server::new();
    mcp.start().await?;
    let allowed = Some(vec![format!("mcp__{SERVER}__add")]);
    let (host_mcp, _reg) = mcp.register(SERVER, Arc::new(Adder), allowed.clone(), None);

    // The app writes the user row; the recorder writes everything after it.
    let store: Arc<dyn SessionStore> = Arc::new(MemoryStore::new());
    let session = store
        .create_session(NewSession {
            scope: "example".into(),
            provider: provider.id().into(),
            ..Default::default()
        })
        .await?;
    store
        .append_message(
            &session.id,
            NewMessage {
                role: Role::User,
                provider: provider.id().into(),
                stream_status: StreamStatus::Complete,
                content: vec![ContentBlock::text(&prompt)],
                ..Default::default()
            },
        )
        .await?;
    let recorder = Arc::new(Recorder::new(store.clone(), &session.id, provider.id(), ""));

    let rec = recorder.clone();
    let sink = move |ev: AgentEvent| {
        print_event(&ev);
        rec.emit(ev);
    };
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(sink));
    let req = TurnRequest {
        prompt,
        cwd: std::env::current_dir()?,
        host_mcp: Some(host_mcp),
        allowed_tools: allowed,
        session_id: session.id.clone(),
        ..Default::default()
    };
    let result = provider.run_turn(req, cx).await;
    match &result {
        Ok(_) => recorder.finish().await?,
        Err(_) => recorder.finish_failed().await?,
    }
    let failure = match result {
        Ok(r) if r.is_error => Some(r.text),
        Ok(_) => None,
        Err(e) => Some(e.to_string()),
    };

    println!("\n--- transcript ---");
    for m in store.transcript(&session.id).await? {
        for b in &m.content {
            println!("{:<9} {:<11} {}", m.role.as_str(), b.r#type, b.content_json);
        }
    }
    mcp.close().await?;

    if let Some(why) = failure {
        let hint = provider.status().await.login_hint;
        let hint = if hint.is_empty() {
            hint
        } else {
            format!(" (try `{hint}`)")
        };
        return Err(format!("{} turn failed: {why}{hint}", provider.label()).into());
    }
    Ok(())
}
