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
use cloud_providers::gemini::GeminiAdapter;
use cloud_providers::openai::OpenAIAdapter;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn router(url: &str) -> RouterConfig {
    RouterConfig {
        adapter: None,
        plane: Default::default(),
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

/// Anthropic has no `JsonObject` equivalent — it must reject with
/// `Unsupported` before any HTTP call, so fallback can proceed
/// (gh#239 S8).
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
            assert_eq!(what, "response_format json_object");
        }
        other => panic!("expected Unsupported, got {other:?}"),
    }
    let received = server.received_requests().await.expect("wiremock requests");
    assert_eq!(received.len(), 0, "rejection must precede any HTTP call");
}

fn anthropic_reply() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-haiku-4-5-20250414",
        "content": [{"type": "text", "text": "{}"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 3, "output_tokens": 1}
    }))
}

fn router_with(url: &str, api_key: &str, headers: HashMap<String, String>) -> RouterConfig {
    RouterConfig {
        adapter: None,
        plane: Default::default(),
        url: url.to_string(),
        api_key_env: None,
        api_key: Some(api_key.to_string()),
        bearer_token: None,
        enabled: true,
        timeout_ms: None,
        headers,
    }
}

fn schema_req(schema: serde_json::Value, strict: bool) -> ChatRequest {
    let mut req = base_req();
    req.response_format = Some(ResponseFormat::JsonSchema {
        name: "answer".to_string(),
        schema,
        strict,
    });
    req
}

/// gh#239 S8: a JsonSchema request reaches Anthropic as
/// `output_config.format` with exactly `{type, schema}` — no
/// `name`/`strict` keys — under the default anthropic-version and
/// with no anthropic-beta header in API-key mode.
#[tokio::test]
async fn anthropic_sends_the_schema_as_output_config_format() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(anthropic_reply())
        .mount(&server)
        .await;

    let adapter = AnthropicAdapter::new().unwrap();
    let mut req = schema_req(
        serde_json::json!({"type": "object", "properties": {"a": {"type": "string"}}}),
        true,
    );
    req.model = Some("claude-haiku-4-5-20250414".into());
    let resp = adapter
        .chat(&router(&server.uri()), &req)
        .await
        .expect("chat with schema");
    assert!(resp.content.is_some());

    let received = server
        .received_requests()
        .await
        .expect("wiremock requests")
        .pop()
        .expect("a request was received");
    let body: serde_json::Value = serde_json::from_slice(&received.body).expect("json body");
    assert_eq!(body["output_config"]["format"]["type"], "json_schema");
    assert_eq!(
        body["output_config"]["format"]["schema"],
        serde_json::json!({"type": "object", "properties": {"a": {"type": "string"}}})
    );
    let format = body["output_config"]["format"]
        .as_object()
        .expect("format object");
    assert!(!format.contains_key("name"), "no name key: {format:?}");
    assert!(!format.contains_key("strict"), "no strict key: {format:?}");
    let header = |name: &str| {
        received
            .headers
            .iter()
            .find(|(k, _)| k.as_str().eq_ignore_ascii_case(name))
            .map(|(_, v)| v.to_str().expect("header value"))
    };
    assert_eq!(header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(
        header("anthropic-beta"),
        None,
        "no beta header in api-key mode"
    );
}

/// gh#239 S8: the streaming path sends the same `output_config`.
#[tokio::test]
async fn anthropic_stream_sends_the_schema_as_output_config_format() {
    use futures::StreamExt;
    let server = MockServer::start().await;
    let sse = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-haiku-4-5-20250414\",\"content\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"{}\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&server)
        .await;

    let adapter = AnthropicAdapter::new().unwrap();
    let mut req = schema_req(serde_json::json!({"type": "object"}), false);
    req.model = Some("claude-haiku-4-5-20250414".into());
    let mut stream = adapter
        .chat_stream(&router(&server.uri()), &req)
        .await
        .expect("chat_stream with schema");
    let mut chunks = 0;
    while let Some(item) = stream.next().await {
        item.expect("stream chunk");
        chunks += 1;
    }
    assert!(chunks > 0, "expected streamed chunks");

    let received = server
        .received_requests()
        .await
        .expect("wiremock requests")
        .pop()
        .expect("a request was received");
    let body: serde_json::Value = serde_json::from_slice(&received.body).expect("json body");
    assert_eq!(body["output_config"]["format"]["type"], "json_schema");
    assert_eq!(body["stream"], true);
}

/// gh#239 S8: an operator-supplied `anthropic-beta` header is
/// forwarded intact on a schema request in both auth modes — as-is
/// in API-key mode, and in place of the default marker in OAuth mode.
#[tokio::test]
async fn an_operator_beta_header_is_forwarded_with_a_schema_request() {
    for (label, api_key) in [
        ("api-key mode", "test-key"),
        ("oauth mode", "oauth:test-token"),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(anthropic_reply())
            .mount(&server)
            .await;
        let headers = HashMap::from([(
            "anthropic-beta".to_string(),
            "operator-beta-1, operator-beta-2".to_string(),
        )]);
        let adapter = AnthropicAdapter::new().unwrap();
        let mut req = schema_req(serde_json::json!({"type": "object"}), false);
        req.model = Some("claude-haiku-4-5-20250414".into());
        adapter
            .chat(&router_with(&server.uri(), api_key, headers), &req)
            .await
            .expect("chat with schema");
        let received = server
            .received_requests()
            .await
            .expect("wiremock requests")
            .pop()
            .expect("a request was received");
        let beta = received
            .headers
            .iter()
            .find(|(k, _)| k.as_str().eq_ignore_ascii_case("anthropic-beta"))
            .map(|(_, v)| v.to_str().expect("header value"));
        assert_eq!(
            beta,
            Some("operator-beta-1, operator-beta-2"),
            "{label}: operator beta header forwarded intact"
        );
    }
}

/// Characterisation (gh#239 S8): OpenAI sends `strict` only when the
/// caller set it.
#[tokio::test]
async fn openai_omits_strict_when_false_and_sends_it_when_true() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(reply())
        .mount(&server)
        .await;
    let adapter = OpenAIAdapter::new().unwrap();
    for strict in [false, true] {
        let req = schema_req(serde_json::json!({"type": "object"}), strict);
        adapter
            .chat(&router(&server.uri()), &req)
            .await
            .expect("chat");
        let received = server
            .received_requests()
            .await
            .expect("wiremock requests")
            .pop()
            .expect("a request was received");
        let body: serde_json::Value = serde_json::from_slice(&received.body).expect("json body");
        let json_schema = &body["response_format"]["json_schema"];
        if strict {
            assert_eq!(json_schema["strict"], true);
        } else {
            assert!(
                json_schema
                    .as_object()
                    .expect("json_schema object")
                    .get("strict")
                    .is_none(),
                "strict omitted when false: {json_schema}"
            );
        }
    }
}

fn gemini_reply() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "candidates": [{
            "content": {"parts": [{"text": "{}"}], "role": "model"},
            "finishReason": "STOP"
        }],
        "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 1, "totalTokenCount": 4}
    }))
}

async fn gemini_chat_capture(req: &ChatRequest) -> serde_json::Value {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/models/gemini-2.0-flash:generateContent"))
        .respond_with(gemini_reply())
        .mount(&server)
        .await;
    let adapter = GeminiAdapter::new().unwrap();
    adapter
        .chat(&router(&server.uri()), req)
        .await
        .expect("gemini chat");
    let received = server
        .received_requests()
        .await
        .expect("wiremock requests")
        .pop()
        .expect("a request was received");
    serde_json::from_slice(&received.body).expect("json body")
}

/// gh#239 S9 pin (S0 unverified — no key at probe time, so the wire
/// stays): JsonSchema rides `generationConfig.responseSchema` with
/// the JSON mime type; `responseJsonSchema` is not sent.
#[tokio::test]
async fn gemini_sends_json_schema_as_response_schema_and_mime_type() {
    let mut req = schema_req(
        serde_json::json!({"type": "object", "properties": {"a": {"type": "string"}}}),
        false,
    );
    req.model = Some("gemini-2.0-flash".into());
    let body = gemini_chat_capture(&req).await;
    let gen_cfg = &body["generationConfig"];
    assert_eq!(gen_cfg["responseMimeType"], "application/json");
    assert_eq!(
        gen_cfg["responseSchema"],
        serde_json::json!({"type": "object", "properties": {"a": {"type": "string"}}})
    );
    assert!(
        gen_cfg
            .as_object()
            .expect("generationConfig object")
            .get("responseJsonSchema")
            .is_none(),
        "responseJsonSchema not sent while S0 is unverified: {gen_cfg}"
    );
}

/// gh#239 S9 pin: JsonObject sends only the JSON mime type — no
/// schema field at all (mime-type-only mode; a non-object reply is a
/// billed structured rejection at the gateway, gh#239 S3).
#[tokio::test]
async fn gemini_json_object_sends_only_the_mime_type() {
    let mut req = base_req();
    req.model = Some("gemini-2.0-flash".into());
    req.response_format = Some(ResponseFormat::JsonObject);
    let body = gemini_chat_capture(&req).await;
    let gen_cfg = &body["generationConfig"];
    assert_eq!(gen_cfg["responseMimeType"], "application/json");
    let gen_obj = gen_cfg.as_object().expect("generationConfig object");
    assert!(
        !gen_obj.contains_key("responseSchema"),
        "no responseSchema: {gen_obj:?}"
    );
    assert!(
        !gen_obj.contains_key("responseJsonSchema"),
        "no responseJsonSchema: {gen_obj:?}"
    );
}

/// Characterisation (gh#239 S9): every ToolChoice maps to Gemini's
/// functionCallingConfig.
#[tokio::test]
async fn gemini_maps_each_tool_choice_to_function_calling_config() {
    use kernel::types::request::ToolChoice;
    let cases: [(ToolChoice, &str, Option<&str>); 4] = [
        (ToolChoice::Auto, "AUTO", None),
        (ToolChoice::None, "NONE", None),
        (ToolChoice::Required, "ANY", None),
        (
            ToolChoice::Specific("ping".to_string()),
            "ANY",
            Some("ping"),
        ),
    ];
    for (choice, mode, allowed) in cases {
        let mut req = base_req();
        req.model = Some("gemini-2.0-flash".into());
        req.tools = vec![kernel::types::request::ToolDefinition {
            name: "ping".into(),
            description: None,
            input_schema: serde_json::json!({"type": "object"}),
        }];
        req.tool_choice = Some(choice);
        let body = gemini_chat_capture(&req).await;
        let cfg = &body["toolConfig"]["functionCallingConfig"];
        assert_eq!(cfg["mode"], mode, "choice mapping");
        match allowed {
            Some(name) => assert_eq!(cfg["allowedFunctionNames"], serde_json::json!([name])),
            None => assert!(
                cfg.as_object()
                    .expect("config object")
                    .get("allowedFunctionNames")
                    .is_none(),
                "no allowedFunctionNames expected: {cfg}"
            ),
        }
    }
}
