//! gh#97: structured output + tool_choice + sampling controls reach the wire,
//! and adapters that cannot honor them reject explicitly (so the caller falls
//! back instead of getting a silently unstructured reply).

use std::collections::HashMap;

use kernel::adapters::capability::ChatModel;
use kernel::types::config::RouterConfig;
use kernel::types::error::GatewayError;
use kernel::types::io::ChatRequest;
use kernel::types::request::{Message, MessageRole, ResponseFormat, ToolChoice};

use cloud_providers::anthropic::AnthropicAdapter;
use cloud_providers::openai::OpenAIAdapter;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn router(url: &str) -> RouterConfig {
    RouterConfig {
        adapter: None,
        url: url.to_string(),
        api_key_env: None,
        api_key: Some("test-key".into()),
        bearer_token: None,
        enabled: true,
        timeout_ms: None,
        headers: HashMap::new(),
    }
}

fn base_req() -> ChatRequest {
    ChatRequest {
        model: Some("gpt-4o".into()),
        messages: vec![Message::text(MessageRole::User, "hi")],
        system: None,
        max_tokens: None,
        temperature: None,
        tools: Vec::new(),
        response_format: None,
        tool_choice: None,
        top_p: None,
        stop: Vec::new(),
        seed: None,
        cacheable: false,
        thinking: None,
    }
}

fn reply() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "id": "x", "object": "chat.completion", "created": 0,
        "model": "gpt-4o",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    }))
}

/// json_schema + required tool_choice + top_p/stop/seed land in the request body.
#[tokio::test]
async fn openai_forwards_schema_tool_choice_and_sampling() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(reply())
        .mount(&server)
        .await;

    let adapter = OpenAIAdapter::new().unwrap();
    let mut req = base_req();
    req.tools = vec![kernel::types::request::ToolDefinition {
        name: "ping".into(),
        description: None,
        input_schema: serde_json::json!({"type": "object"}),
    }];
    req.response_format = Some(ResponseFormat::JsonSchema {
        name: "answer".into(),
        schema: serde_json::json!({"type": "object"}),
        strict: true,
    });
    req.tool_choice = Some(ToolChoice::Required);
    req.top_p = Some(0.9);
    req.stop = vec!["".into()];
    req.seed = Some(7);
    let resp = adapter
        .chat(&router(&server.uri()), &req)
        .await
        .expect("chat");
    assert!(resp.content.is_some());
    let received = server
        .received_requests()
        .await
        .expect("wiremock requests")
        .pop()
        .expect("a request was received");
    let body: serde_json::Value = serde_json::from_slice(&received.body).expect("json body");
    assert_eq!(body["tool_choice"], "required");
    assert_eq!(body["response_format"]["type"], "json_schema");
    assert_eq!(body["response_format"]["json_schema"]["name"], "answer");
    assert!((body["top_p"].as_f64().unwrap() - 0.9).abs() < 1e-9);
    assert_eq!(body["seed"], 7);
}

/// Anthropic cannot honor a JSON schema — it must reject with `Unsupported`
/// (not silently return unstructured text), so fallback can proceed.
#[tokio::test]
async fn anthropic_rejects_response_format_explicitly() {
    let server = MockServer::start().await;
    // No mock mounted: any HTTP call would 404.
    let adapter = AnthropicAdapter::new().unwrap();
    let mut req = base_req();
    req.model = Some("claude-haiku-4-5-20250414".into());
    req.response_format = Some(ResponseFormat::JsonObject);
    let err = adapter
        .chat(&router(&server.uri()), &req)
        .await
        .expect_err("schema must be rejected");
    match err {
        GatewayError::Unsupported { adapter, what } => {
            assert_eq!(adapter, "anthropic");
            assert_eq!(what, "response_format");
        }
        other => panic!("expected Unsupported, got {other:?}"),
    }
}
