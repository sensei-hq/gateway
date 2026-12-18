//! A per-request credential on a streamed call (gh#240 S1): the stream presents
//! it in the slot the router's kind calls for, and reads a 401 on a
//! bearer-marked router as the refresh signal the unary path already does.
//!
//! The unary halves are `per_call_credential_reaches_the_adapter` and
//! `a_401_on_a_bearer_router_is_a_refresh_signal_not_a_lockout` in `tests.rs`.
//! The doubles and builders come from `super::tests`; see `reservation_tests.rs`.

use super::tests::{
    FakeStreamer, cap_config, chat_request, collect_stream, gw_from, register_stream_err,
    test_config_with_failing_and_noop,
};
use super::*;
use crate::types::config::RouterConfig;
use crate::types::io::{ChatRequest, ChatResponse};
use crate::types::request::StreamChunk;
use std::sync::Mutex;

/// The bearer token the operator configured on the router.
fn operator_token() -> String {
    format!("oauth-{}", "operator-0123456789abcdef")
}

/// The bearer token the caller sends with the request.
fn caller_token() -> String {
    format!("oauth-{}", "caller-fedcba9876543210")
}

/// A streaming adapter for router `cap` that keeps every config it was called
/// with.
struct ConfigCapturingStreamer {
    seen: Arc<Mutex<Vec<RouterConfig>>>,
}

impl crate::adapters::capability::Model for ConfigCapturingStreamer {
    fn uses_router_credential(&self) -> bool {
        true
    }

    fn id(&self) -> &str {
        "cap"
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for ConfigCapturingStreamer {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &ChatRequest,
    ) -> Result<ChatResponse, GatewayError> {
        Ok(ChatResponse::default())
    }

    async fn chat_stream(
        &self,
        cfg: &RouterConfig,
        _req: &ChatRequest,
    ) -> Result<
        std::pin::Pin<Box<dyn futures::Stream<Item = Result<StreamChunk, GatewayError>> + Send>>,
        GatewayError,
    > {
        self.seen.lock().unwrap().push(cfg.clone());
        let chunks: Vec<Result<StreamChunk, GatewayError>> = vec![Ok(StreamChunk {
            content: "ok".to_string(),
            finish_reason: Some("stop".to_string()),
            usage: None,
            tool_calls: Vec::new(),
        })];
        Ok(Box::pin(futures::stream::iter(chunks)))
    }
}

#[tokio::test]
async fn a_streamed_per_call_credential_lands_in_the_bearer_slot_on_a_bearer_router() {
    let mut config = cap_config();
    config.routers.get_mut("cap").unwrap().bearer_token = Some(operator_token());
    let gw = gw_from(config);
    let seen = Arc::new(Mutex::new(Vec::new()));
    gw.adapters
        .register_chat(Arc::new(ConfigCapturingStreamer { seen: seen.clone() }))
        .await;

    let mut request = chat_request();
    request
        .credentials
        .insert("cap".to_string(), caller_token());
    let events = collect_stream(&gw, &request).await;

    assert!(
        events.iter().any(|e| matches!(e, StreamEvent::Done { .. })),
        "the stream is served: {events:?}"
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "one attempt, one config");
    assert!(
        seen[0].bearer_token.as_deref() == Some(caller_token().as_str()),
        "the caller's token is what the bearer slot holds, so it is what is sent"
    );
    assert!(
        seen.iter().all(|cfg| {
            cfg.bearer_token.as_deref() != Some(operator_token().as_str())
                && cfg.api_key.as_deref() != Some(operator_token().as_str())
        }),
        "the adapter never sees the operator's token on a caller's attempt"
    );
}

#[tokio::test]
async fn a_streamed_401_on_a_bearer_router_is_token_expired_and_locks_nothing() {
    let mut config = test_config_with_failing_and_noop();
    config.routers.get_mut("failing").unwrap().bearer_token = Some(operator_token());
    let gw = gw_from(config);
    register_stream_err(&gw, "failing", || GatewayError::Authentication {
        adapter: "failing".into(),
        message: "token expired".into(),
    })
    .await;
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "noop".to_string(),
        }))
        .await;

    let events = collect_stream(&gw, &chat_request()).await;

    match events.last() {
        Some(StreamEvent::Error { code, .. }) => assert_eq!(
            code, "token_expired",
            "a 401 on a bearer router is the consumer's refresh signal: {events:?}"
        ),
        other => panic!("the stream ends in an error, got {other:?} in {events:?}"),
    }
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, StreamEvent::ProviderSwitch { .. })),
        "a stale bearer is refreshed, not routed around: {events:?}"
    );
    assert!(
        gw.model_lockout.get("failing:fail-model").is_none(),
        "a stale bearer locks nothing: the next call reaches the router again"
    );
}
