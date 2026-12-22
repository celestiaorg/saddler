//! Opt-in live smoke against a real OpenAI-compatible endpoint. Skipped
//! unless `SADDLER_LIVE=1` and `SADDLER_COMPATIBLE_BASE_URL` (a `base_url`)
//! and `SADDLER_COMPATIBLE_MODEL` are set. `SADDLER_COMPATIBLE_API_KEY` is
//! optional for local servers; `SADDLER_COMPATIBLE_API=chat` picks Chat
//! Completions instead of Responses.
#![cfg(feature = "compatible")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use saddler_core::testing::EventRecorder;
use saddler_core::{
    AgentEvent, OutputSchema, Provider, ToolCallMeta, ToolHost, ToolOutcome, ToolSpec, TurnContext,
    TurnRequest,
};
use saddler_providers::compatible::{
    CompatibleApi, CompatibleConfig, CompatibleHarness, CompatibleModel, CompatibleProvider,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

/// One `get_secret` tool that records its calls.
#[derive(Default)]
struct SecretTool(Mutex<usize>);

#[async_trait::async_trait]
impl ToolHost for SecretTool {
    fn tools(&self, _allowed: Option<&[String]>) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "get_secret".into(),
            description: "Returns the secret word.".into(),
            schema: json!({"type": "object", "properties": {}}),
            ..Default::default()
        }]
    }

    async fn call(&self, _name: &str, _args: &str, _meta: ToolCallMeta) -> ToolOutcome {
        *self.0.lock().unwrap() += 1;
        ToolOutcome {
            text: "pumpernickel".into(),
            ..Default::default()
        }
    }
}

#[tokio::test]
async fn compatible_live_smoke() {
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    let (base, model) = (
        env("SADDLER_COMPATIBLE_BASE_URL"),
        env("SADDLER_COMPATIBLE_MODEL"),
    );
    if env("SADDLER_LIVE") != "1" || base.is_empty() || model.is_empty() {
        eprintln!(
            "skipped: set SADDLER_LIVE=1, SADDLER_COMPATIBLE_BASE_URL and SADDLER_COMPATIBLE_MODEL"
        );
        return;
    }
    let p = CompatibleHarness::new(CompatibleConfig {
        provider: CompatibleProvider {
            id: "live".into(),
            base_url: base,
            api_key: env("SADDLER_COMPATIBLE_API_KEY"),
            api: match env("SADDLER_COMPATIBLE_API").as_str() {
                "chat" | "chat_completions" => CompatibleApi::ChatCompletions,
                _ => CompatibleApi::Responses,
            },
            models: vec![CompatibleModel {
                id: model.clone(),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });
    let st = p.status().await;
    assert!(st.authenticated, "{st:?}");

    let tools = Arc::new(SecretTool::default());
    let rec = EventRecorder::default();
    let mut cx = TurnContext::new(CancellationToken::new(), Arc::new(rec.clone()));
    cx.tools = Some(tools.clone());
    let req = TurnRequest {
        model: model.clone(),
        prompt: "Call get_secret, then reply with exactly the word it returned.".into(),
        include_partials: true,
        ..Default::default()
    };
    let res = tokio::time::timeout(Duration::from_secs(240), p.run_turn(req, cx))
        .await
        .expect("live turn hung")
        .unwrap();
    assert!(!res.is_error, "{res:?}");
    assert_eq!(*tools.0.lock().unwrap(), 1);
    assert!(
        res.text.to_lowercase().contains("pumpernickel"),
        "{}",
        res.text
    );
    assert_eq!(rec.take().last().map(AgentEvent::kind), Some("result"));

    let model_id = model.clone();
    let cx = TurnContext::new(CancellationToken::new(), Arc::new(rec.clone()));
    let req = TurnRequest {
        model,
        prompt: "What is 19 + 23?".into(),
        output_schema: Some(OutputSchema {
            name: "sum".into(),
            schema: json!({"type": "object", "properties": {"answer": {"type": "integer"}},
                "required": ["answer"], "additionalProperties": false}),
        }),
        ..Default::default()
    };
    let res = tokio::time::timeout(Duration::from_secs(240), p.run_turn(req, cx))
        .await
        .expect("live structured turn hung")
        .unwrap();
    assert_eq!(
        res.structured_output,
        Some(json!({"answer": 42})),
        "{}",
        res.text
    );

    // Tools and a schema in one turn: some servers reject the pair in one request.
    let mut cx = TurnContext::new(CancellationToken::new(), Arc::new(rec.clone()));
    cx.tools = Some(tools.clone());
    let req = TurnRequest {
        model: model_id,
        prompt: "Call get_secret, then give the word it returned.".into(),
        output_schema: Some(OutputSchema {
            name: "secret".into(),
            schema: json!({"type": "object", "properties": {"word": {"type": "string"}},
                "required": ["word"], "additionalProperties": false}),
        }),
        ..Default::default()
    };
    let res = tokio::time::timeout(Duration::from_secs(240), p.run_turn(req, cx))
        .await
        .expect("live structured tool turn hung")
        .unwrap();
    assert_eq!(*tools.0.lock().unwrap(), 2);
    let word = res
        .structured_output
        .as_ref()
        .and_then(|v| v["word"].as_str());
    assert_eq!(
        word.map(str::to_lowercase).as_deref(),
        Some("pumpernickel"),
        "{}",
        res.text
    );
}
