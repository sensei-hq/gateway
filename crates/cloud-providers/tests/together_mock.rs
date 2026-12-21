//! Integration tests for the Together AI adapter using wiremock.
//!
//! `TogetherAdapter` is an OpenAI-compatible provider with Bearer-token
//! auth implementing `ChatModel` + `ImageModel`:
//!
//! - `chat()` -> POST `{base}/chat/completions`, response parsed from
//!   `choices[].message.content` + `usage`.
//! - `generate_image()` -> POST `{base}/images/generations`, response
//!   parsed from `data[].url` / `data[].b64_json`.
//!
//! `chat_stream()` opens a real SSE stream against `{base}/chat/completions`,
//! yielding `data: ` chunks.
//!
//! Status mappings for both endpoints: 401 -> Authentication,
//! 429 -> RateLimit, everything else (including 403) -> ProviderError.
//!
//! `base_url()` trims a trailing `/` from `config.url`; `server.uri()`
//! has no trailing slash, so the mocked paths are exactly
//! `/chat/completions`, `/images/generations`, etc.

use std::collections::HashMap;
use std::time::Duration;

use futures::StreamExt;

use kernel::types::config::RouterConfig;
use kernel::types::error::GatewayError;
use kernel::types::io::{ChatRequest, ImageRequest};
use kernel::types::request::{Message, MessageRole};

use cloud_providers::together::TogetherAdapter;
use kernel::adapters::capability::{ChatModel, ImageModel};

use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[macro_use]
mod common;
use common::{
    assert_authentication_error, assert_provider_error_status, mount_status, router_config,
};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn chat_request() -> ChatRequest {
    ChatRequest {
        model: Some("meta-llama/Llama-3.3-70B-Instruct-Turbo".to_string()),
        messages: vec![Message::text(MessageRole::User, "Hello, world!")],
        system: Some("You are helpful.".to_string()),
        max_tokens: Some(128),
        temperature: Some(0.5),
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

fn image_request() -> ImageRequest {
    ImageRequest {
        model: Some("black-forest-labs/FLUX.1-schnell-Free".into()),
        prompt: "a red fox in a snowy forest".to_string(),
        size: Some("512x512".to_string()),
        quality: None,
        style: None,
        n: 1,
    }
}

// ---------------------------------------------------------------------------
// Chat happy path
// ---------------------------------------------------------------------------

#[tokio::test]
async fn together_chat_happy_path() {
    let server = MockServer::start().await;

    let canned = serde_json::json!({
        "choices": [{
            "message": {"content": "Hello from mock Together!"},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 11,
            "completion_tokens": 7,
            "total_tokens": 18
        }
    });

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&canned))
        .mount(&server)
        .await;

    let adapter = TogetherAdapter::new().unwrap();
    let config = router_config(&server.uri());
    let request = chat_request();

    let response = adapter.chat(&config, &request).await.unwrap();

    assert_eq!(
        response.content.as_deref(),
        Some("Hello from mock Together!")
    );
    assert_eq!(
        response.model.as_deref(),
        Some("meta-llama/Llama-3.3-70B-Instruct-Turbo"),
    );

    let usage = response.usage.expect("expected usage in chat response");
    assert_eq!(usage.input_tokens, 11);
    assert_eq!(usage.output_tokens, 7);
    assert_eq!(usage.total_tokens, 18);
}

// A chat response with no `usage` block parses as `None` (the model is
// pinned explicitly — adapters carry no fallback, gh#207).
#[tokio::test]
async fn together_chat_pinned_model_and_no_usage() {
    let server = MockServer::start().await;

    let canned = serde_json::json!({
        "choices": [{
            "message": {"content": "defaulted"},
            "finish_reason": "stop"
        }]
    });

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&canned))
        .mount(&server)
        .await;

    let adapter = TogetherAdapter::new().unwrap();
    let config = router_config(&server.uri());

    let request = chat_request();

    let response = adapter.chat(&config, &request).await.unwrap();

    assert_eq!(response.content.as_deref(), Some("defaulted"));
    assert_eq!(
        response.model.as_deref(),
        Some("meta-llama/Llama-3.3-70B-Instruct-Turbo"),
    );
    assert!(response.usage.is_none());
}

// ---------------------------------------------------------------------------
// Chat error mappings
// ---------------------------------------------------------------------------

http_error_tests! {
    call: |config| async move {
        TogetherAdapter::new().unwrap().chat(&config, &chat_request()).await
    },
    method: "POST",
    path: "/v1/chat/completions",
    cases: {
        together_chat_401_maps_to_authentication => (401, "invalid api key", common::ErrKind::Auth),
        together_chat_403_maps_to_provider_error => (403, "forbidden", common::ErrKind::Provider(Some(403))),
        together_chat_429_maps_to_rate_limit => (429, "rate limited", common::ErrKind::RateLimit),
        together_chat_500_maps_to_provider_error => (500, "internal server error", common::ErrKind::Provider(Some(500))),
    }
}

// A 200 response whose body is not valid chat JSON exercises the
// parse-failure branch, which yields a ProviderError.
#[tokio::test]
async fn together_chat_bad_json_maps_to_provider_error() {
    let server = MockServer::start().await;
    mount_status(&server, "POST", "/v1/chat/completions", 200, "not json").await;

    let adapter = TogetherAdapter::new().unwrap();
    let config = router_config(&server.uri());

    let err = adapter.chat(&config, &chat_request()).await.unwrap_err();
    assert_provider_error_status(&err, Some(200));
}

// ---------------------------------------------------------------------------
// Image generation happy path + error mappings
// ---------------------------------------------------------------------------

#[tokio::test]
async fn together_image_happy_path() {
    let server = MockServer::start().await;

    let canned = serde_json::json!({
        "data": [
            {"url": "https://together.ai/output/image1.png"}
        ]
    });

    Mock::given(method("POST"))
        .and(path("/v1/images/generations"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&canned))
        .mount(&server)
        .await;

    let adapter = TogetherAdapter::new().unwrap();
    let config = router_config(&server.uri());

    let response = adapter
        .generate_image(&config, &image_request())
        .await
        .unwrap();

    let images = response.images;
    assert_eq!(images.len(), 1);
    assert_eq!(
        images[0].url.as_deref(),
        Some("https://together.ai/output/image1.png"),
    );
    assert!(images[0].b64_json.is_none());
}

// Cover the b64_json branch of the image response mapping.
#[tokio::test]
async fn together_image_b64_json_variant() {
    let server = MockServer::start().await;

    let canned = serde_json::json!({
        "data": [
            {"b64_json": "aGVsbG8="}
        ]
    });

    Mock::given(method("POST"))
        .and(path("/v1/images/generations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&canned))
        .mount(&server)
        .await;

    let adapter = TogetherAdapter::new().unwrap();
    let config = router_config(&server.uri());

    let response = adapter
        .generate_image(&config, &image_request())
        .await
        .unwrap();

    let images = response.images;
    assert_eq!(images.len(), 1);
    assert!(images[0].url.is_none());
    assert_eq!(images[0].b64_json.as_deref(), Some("aGVsbG8="));
}

http_error_tests! {
    call: |config| async move {
        TogetherAdapter::new().unwrap().generate_image(&config, &image_request()).await
    },
    method: "POST",
    path: "/v1/images/generations",
    cases: {
        together_image_401_maps_to_authentication => (401, "invalid api key", common::ErrKind::Auth),
        together_image_429_maps_to_rate_limit => (429, "rate limited", common::ErrKind::RateLimit),
        together_image_500_maps_to_provider_error => (500, "boom", common::ErrKind::Provider(Some(500))),
    }
}

// A 200 image response with an unparseable body hits the image
// parse-failure branch.
#[tokio::test]
async fn together_image_bad_json_maps_to_provider_error() {
    let server = MockServer::start().await;
    mount_status(&server, "POST", "/v1/images/generations", 200, "not json").await;

    let adapter = TogetherAdapter::new().unwrap();
    let config = router_config(&server.uri());

    let err = adapter
        .generate_image(&config, &image_request())
        .await
        .unwrap_err();
    assert_provider_error_status(&err, Some(200));
}

// ---------------------------------------------------------------------------
// Missing API key -> Authentication (no HTTP call needed)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn together_missing_api_key_returns_authentication() {
    let server = MockServer::start().await;

    // No literal key and an env var that does not exist.
    let config = RouterConfig {
        adapter: None,
        plane: Default::default(),
        url: server.uri(),
        api_key: None,
        bearer_token: None,
        api_key_env: Some("__NONEXISTENT_TOGETHER_KEY_FOR_TEST__".to_string()),
        enabled: true,
        timeout_ms: Some(5000),
        headers: HashMap::new(),
    };

    let adapter = TogetherAdapter::new().unwrap();

    let err = adapter.chat(&config, &chat_request()).await.unwrap_err();
    assert_authentication_error(&err);
}

// ---------------------------------------------------------------------------
// from_config constructor
// ---------------------------------------------------------------------------

#[tokio::test]
async fn together_from_config_executes_chat() {
    let server = MockServer::start().await;

    let canned = serde_json::json!({
        "choices": [{"message": {"content": "via from_config"}, "finish_reason": "stop"}]
    });

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&canned))
        .mount(&server)
        .await;

    let config = router_config(&server.uri());
    let adapter = TogetherAdapter::from_config(&config).unwrap();

    let response = adapter.chat(&config, &chat_request()).await.unwrap();
    assert_eq!(response.content.as_deref(), Some("via from_config"));
}

// ---------------------------------------------------------------------------
// Streaming (real SSE body)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn together_stream_happy_path() {
    let server = MockServer::start().await;

    // OpenAI-compatible SSE: one content delta per event, terminated by
    // `data: [DONE]`.
    let sse_body = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\" world\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"\"},\"finish_reason\":\"stop\"}],",
        "\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
        "data: [DONE]\n\n",
    );

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&server)
        .await;

    let adapter = TogetherAdapter::new().unwrap();
    let config = router_config(&server.uri());

    let mut stream = adapter.chat_stream(&config, &chat_request()).await.unwrap();

    let mut collected = String::new();
    let mut saw_finish = false;
    while let Some(result) = stream.next().await {
        let chunk = result.expect("stream chunk should be Ok");
        collected.push_str(&chunk.content);
        if chunk.finish_reason.as_deref() == Some("stop") {
            saw_finish = true;
        }
    }

    assert_eq!(collected, "Hello world");
    assert!(saw_finish, "expected a chunk carrying finish_reason=stop");
}

#[tokio::test]
async fn together_stream_401_maps_to_authentication() {
    let server = MockServer::start().await;
    mount_status(
        &server,
        "POST",
        "/v1/chat/completions",
        401,
        "invalid api key",
    )
    .await;

    let adapter = TogetherAdapter::new().unwrap();
    let config = router_config(&server.uri());

    let result = adapter.chat_stream(&config, &chat_request()).await;
    assert!(result.is_err(), "chat_stream() must surface auth failure");
    let err = result.err().unwrap();
    assert_authentication_error(&err);
}

// ---------------------------------------------------------------------------
// Streaming timeouts (gh#194): a stream outliving the router timeout
// completes; a stream that stalls after one chunk ends with Timeout.
// ---------------------------------------------------------------------------

fn sse_delta(text: &str) -> String {
    format!(
        "data: {{\"choices\":[{{\"delta\":{{\"content\":{text}}},\"finish_reason\":null}}]}}\n\n",
        text = serde_json::to_string(text).expect("json string"),
    )
}

fn sse_terminal() -> String {
    concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"\"},\"finish_reason\":\"stop\"}],",
        "\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
        "data: [DONE]\n\n",
    )
    .to_string()
}

fn long_stream_parts() -> Vec<(Duration, String)> {
    vec![
        (Duration::ZERO, sse_delta("Hello")),
        (Duration::from_millis(100), sse_delta(" ")),
        (Duration::from_millis(100), sse_delta("world")),
        (Duration::from_millis(100), sse_delta("!")),
        (Duration::from_millis(100), sse_terminal()),
    ]
}

fn stream_config(url: String, timeout_ms: u64) -> RouterConfig {
    RouterConfig {
        adapter: None,
        plane: Default::default(),
        url,
        api_key: Some("test-key".into()),
        bearer_token: None,
        api_key_env: None,
        enabled: true,
        timeout_ms: Some(timeout_ms),
        headers: HashMap::new(),
    }
}

/// gh#194 (a): chunks every 100ms for ~500ms total with `timeout_ms: 200`
/// must COMPLETE — the old total client timeout cut the stream at 200ms.
#[tokio::test]
async fn together_stream_longer_than_total_timeout_completes() {
    let url = common::spawn_sse_server(long_stream_parts(), true).await;
    let config = stream_config(url, 200);
    let adapter = TogetherAdapter::from_config(&config).unwrap();

    let mut stream = adapter
        .chat_stream(&config, &chat_request())
        .await
        .expect("stream opens");
    let mut collected = String::new();
    while let Some(result) = stream.next().await {
        collected.push_str(
            &result
                .expect("every chunk must be Ok — the stream must outlive the 200ms total timeout")
                .content,
        );
    }
    assert_eq!(collected, "Hello world!");
}

/// gh#194 (b): one chunk then a stall longer than `timeout_ms` ends the
/// stream with a Timeout error (fused — nothing after it).
#[tokio::test]
async fn together_stream_stall_yields_timeout_error() {
    let parts = vec![(Duration::ZERO, sse_delta("Hello"))];
    let url = common::spawn_sse_server(parts, false).await;
    let config = stream_config(url, 200);
    let adapter = TogetherAdapter::from_config(&config).unwrap();

    let start = std::time::Instant::now();
    let mut stream = adapter
        .chat_stream(&config, &chat_request())
        .await
        .expect("stream opens");
    let first = stream
        .next()
        .await
        .expect("first chunk")
        .expect("first chunk is Ok");
    assert_eq!(first.content, "Hello");

    match stream.next().await.expect("an item after the stall") {
        Err(GatewayError::Timeout { duration_ms, .. }) => assert_eq!(duration_ms, 200),
        other => panic!("expected GatewayError::Timeout after the stall, got {other:?}"),
    }
    assert!(
        stream.next().await.is_none(),
        "stream must end after the Timeout"
    );
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "stall timeout must fire promptly"
    );
}
