//! The OpenAI-compatible provider against any server: list models, two turns
//! with an in-process tool and history rebuilt from the store, then one turn
//! with structured output.
//!
//! ```text
//! cargo run -p endpoint                       # LM Studio at localhost:1234
//! SADDLER_BASE_URL=https://api.openai.com SADDLER_API_KEY=sk-... \
//!   SADDLER_API=responses SADDLER_MODEL=gpt-5-mini cargo run -p endpoint
//! ```
//!
//! `SADDLER_API` is `chat` (default, `/v1/chat/completions`) or `responses`.
//! Without `SADDLER_MODEL` the first non-embedding model the server lists is
//! used. LM Studio's `/v1/responses` ignores the schema, so the last turn
//! fails there; its Chat Completions honors it.

use std::error::Error;
use std::sync::Arc;

use saddler::providers::compatible::{
    Client, CompatibleApi, CompatibleConfig, CompatibleHarness, CompatibleProvider,
};
use saddler::store::memory::MemoryStore;
use saddler::store::{NewMessage, NewSession, Recorder, SessionStore, StoreHistory};
use saddler::{
    AgentEvent, ContentBlock, EventSink, OutputSchema, Provider, Role, SessionId, StreamStatus,
    ToolCallMeta, ToolHost, ToolOutcome, ToolSpec, TurnContext, TurnRequest, TurnResult,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// Runs in this process through `cx.tools`; no MCP server involved.
struct Squarer;

#[async_trait::async_trait]
impl ToolHost for Squarer {
    fn tools(&self, _allowed: Option<&[String]>) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "square".into(),
            description: "Squares a number.".into(),
            schema: json!({
                "type": "object",
                "properties": {"n": {"type": "number"}},
                "required": ["n"],
            }),
            ..Default::default()
        }]
    }

    async fn call(&self, name: &str, args: &str, _meta: ToolCallMeta) -> ToolOutcome {
        let args: Value = serde_json::from_str(args).unwrap_or_default();
        match (name, args["n"].as_f64()) {
            ("square", Some(n)) => ToolOutcome {
                text: (n * n).to_string(),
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

fn env(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.into())
}

/// Records the user row, then runs one turn with the store as its history.
async fn turn(
    provider: &dyn Provider,
    store: &Arc<dyn SessionStore>,
    session: &SessionId,
    model: &str,
    prompt: &str,
    output_schema: Option<OutputSchema>,
) -> Result<TurnResult, Box<dyn Error>> {
    let user = store
        .append_message(
            session,
            NewMessage {
                role: Role::User,
                provider: provider.id().into(),
                stream_status: StreamStatus::Complete,
                content: vec![ContentBlock::text(prompt)],
                ..Default::default()
            },
        )
        .await?;
    let recorder = Arc::new(Recorder::new(store.clone(), session, provider.id(), model));
    let rec = recorder.clone();
    let sink = move |ev: AgentEvent| {
        match &ev {
            AgentEvent::TextDelta { text, .. } => print!("{text}"),
            AgentEvent::Step(s) => println!("  → {} {}", s.name, s.input),
            AgentEvent::ToolResult(r) => println!("  ← {}", r.text),
            _ => {}
        }
        rec.emit(ev);
    };
    let mut cx = TurnContext::new(CancellationToken::new(), Arc::new(sink));
    // Some servers (LM Studio) reject a JSON schema alongside tools.
    if output_schema.is_none() {
        cx.tools = Some(Arc::new(Squarer));
    }
    cx.history = Some(Arc::new(StoreHistory::new(store.clone())));
    let req = TurnRequest {
        prompt: prompt.into(),
        model: model.into(),
        cwd: std::env::current_dir()?,
        include_partials: true,
        session_id: session.clone(),
        // The rebuild skips this row and appends `prompt` itself.
        user_message_id: user.id,
        output_schema,
        ..Default::default()
    };
    let result = provider.run_turn(req, cx).await;
    match &result {
        Ok(_) => recorder.finish().await?,
        Err(_) => recorder.finish_failed().await?,
    }
    println!();
    let r = result.map_err(|e| e.to_string())?;
    if r.is_error {
        return Err(r.text.into());
    }
    Ok(r)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let api = match env("SADDLER_API", "chat").as_str() {
        "chat" => CompatibleApi::ChatCompletions,
        "responses" => CompatibleApi::Responses,
        other => return Err(format!("SADDLER_API={other:?}: chat | responses").into()),
    };
    let endpoint = CompatibleProvider {
        id: "endpoint".into(),
        base_url: env("SADDLER_BASE_URL", "http://localhost:1234"),
        api_key: env("SADDLER_API_KEY", ""),
        api,
        ..Default::default()
    };
    let mut model = env("SADDLER_MODEL", "");
    if model.is_empty() {
        let models = Client::new(&endpoint).list_models().await?;
        println!("{} lists:", endpoint.base_url);
        for m in &models {
            println!("  {}", m.id);
        }
        model = models
            .into_iter()
            .map(|m| m.id)
            .find(|id| !id.contains("embed"))
            .ok_or("the server lists no chat model; set SADDLER_MODEL")?;
    }
    println!("model: {model} over {}", api.path());
    let provider = CompatibleHarness::new(CompatibleConfig {
        provider: endpoint,
        ..Default::default()
    });

    let store: Arc<dyn SessionStore> = Arc::new(MemoryStore::new());
    let session = store
        .create_session(NewSession {
            scope: "example".into(),
            provider: provider.id().into(),
            ..Default::default()
        })
        .await?
        .id;

    for prompt in [
        "My favorite number is 17. Square it with the square tool.",
        "What was my favorite number, and what is its square plus one?",
    ] {
        let stored = store.transcript(&session).await?.len();
        println!("\n> {prompt}\n  (input rebuilt from {stored} stored messages)");
        turn(&provider, &store, &session, &model, prompt, None).await?;
    }

    let schema = OutputSchema {
        name: "capital".into(),
        schema: json!({
            "type": "object",
            "properties": {"city": {"type": "string"}, "country": {"type": "string"}},
            "required": ["city", "country"],
            "additionalProperties": false,
        }),
    };
    println!("\n> What is the capital of France? (structured)");
    let r = turn(
        &provider,
        &store,
        &session,
        &model,
        "What is the capital of France?",
        Some(schema),
    )
    .await?;
    println!(
        "structured_output: {}",
        r.structured_output.unwrap_or_default()
    );
    Ok(())
}
