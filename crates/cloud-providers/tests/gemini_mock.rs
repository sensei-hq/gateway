//! Integration test for the Gemini adapter's streaming timeout (gh#194).
//!
//! Gemini speaks SSE itself (not via `openai_compat`), so its
//! `chat_stream` needs one end-to-end test of the standalone conversion:
//! a stream that outlives the router `timeout_ms` completes, and the
//! inter-chunk idle bound applies. Wiremock cannot emit SSE chunks with
//! delays between them, so the raw-TCP SSE server in `common` drives it.
//!
//! Format note: each SSE `data:` line carries the un-streamed response
//! shape — `{"candidates":[{"content":{"parts":[{"text":"…"}]}}]}`.

use std::collections::HashMap;
use std::time::Duration;

use futures::StreamExt;

use kernel::adapters::capability::ChatModel;
use kernel::types::config::RouterConfig;
use kernel::types::io::ChatRequest;
use kernel::types::request::{Message, MessageRole};

use cloud_providers::gemini::GeminiAdapter;

mod common;

fn chat_request() -> ChatRequest {
    ChatRequest {
        model: Some("gemini-2.0-flash".into()),
        messages: vec![Message::text(MessageRole::User, "Hello, world!")],
        system: None,
        max_tokens: Some(128),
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

fn sse_text(text: &str) -> String {
    format!(
        "data: {{\"candidates\":[{{\"content\":{{\"parts\":[{{\"text\":{text}}}]}}}}]}}\n\n",
        text = serde_json::to_string(text).expect("json string"),
    )
}

fn sse_terminal() -> String {
    "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"\"}]},\"finishReason\":\"STOP\"}]}\n\n"
        .to_string()
}

/// gh#194 standalone path (a): chunks every 100ms for ~500ms total with
/// `timeout_ms: 200` must COMPLETE — the old total client timeout cut
/// the stream at 200ms.
#[tokio::test]
async fn gemini_stream_longer_than_total_timeout_completes() {
    let parts = vec![
        (Duration::ZERO, sse_text("Hello")),
        (Duration::from_millis(100), sse_text(" ")),
        (Duration::from_millis(100), sse_text("world")),
        (Duration::from_millis(100), sse_text("!")),
        (Duration::from_millis(100), sse_terminal()),
    ];
    let url = common::spawn_sse_server(parts, true).await;
    let config = RouterConfig {
        adapter: None,
        plane: Default::default(),
        url,
        api_key: Some("test-key".into()),
        bearer_token: None,
        api_key_env: None,
        enabled: true,
        timeout_ms: Some(200),
        headers: HashMap::new(),
    };
    let adapter = GeminiAdapter::from_config(&config).unwrap();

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
