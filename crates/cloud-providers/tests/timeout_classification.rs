//! Regression tests for gh#99: provider timeouts must surface as
//! `GatewayError::Timeout` (not `Network`) so fallback triggers, and every
//! adapter client must have a sane default timeout when `timeout_ms` is unset.

use std::collections::HashMap;

use kernel::types::config::RouterConfig;
use kernel::types::error::GatewayError;

use cloud_providers::base::{build_client, map_reqwest_error};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn router_config(url: &str, timeout_ms: Option<u64>) -> RouterConfig {
    RouterConfig {
        adapter: None,
        plane: Default::default(),
        url: url.to_string(),
        api_key_env: None,
        api_key: None,
        bearer_token: None,
        enabled: true,
        timeout_ms,
        headers: HashMap::new(),
    }
}

/// A reqwest timeout must classify as `GatewayError::Timeout` and trigger
/// fallback under `FallbackTrigger::Timeout`. Today it converts via
/// `#[from] reqwest::Error` to `Network`, which never triggers fallback.
#[tokio::test]
async fn reqwest_timeout_classifies_as_timeout_and_triggers_fallback() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/slow"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(500))
                .set_body_string("late"),
        )
        .mount(&server)
        .await;

    let config = router_config(&server.uri(), Some(50));
    let client = build_client(&config).expect("build client");
    let err = client
        .get(format!("{}/slow", server.uri()))
        .send()
        .await
        .expect_err("request must time out");
    assert!(err.is_timeout(), "expected reqwest timeout, got: {err:?}");

    let mapped = map_reqwest_error("openai", "gpt-4o", err);
    match &mapped {
        GatewayError::Timeout { adapter, model, .. } => {
            assert_eq!(adapter, "openai");
            assert_eq!(model, "gpt-4o");
        }
        other => panic!("expected GatewayError::Timeout, got {other:?}"),
    }
    assert!(
        mapped.should_trigger_fallback(&[kernel::types::config::FallbackTrigger::Timeout]),
        "Timeout must trigger fallback when configured"
    );
}

/// `build_client` without an explicit `timeout_ms` must still bound the
/// request (today: no timeout at all — a wedged endpoint hangs forever).
/// The default is exposed via `resolve_timeout` so this stays fast.
#[test]
fn build_client_resolves_a_default_timeout_when_unset() {
    let config = router_config("https://example.com", None);
    let timeout = cloud_providers::base::resolve_timeout(&config);
    assert_eq!(
        timeout,
        std::time::Duration::from_secs(cloud_providers::base::DEFAULT_TIMEOUT_SECS),
        "unset timeout_ms must resolve to the documented default"
    );
    assert!(
        timeout >= std::time::Duration::from_secs(30),
        "default timeout must be sane (>=30s), got {timeout:?}"
    );
}

/// An explicit `timeout_ms` is honoured verbatim (not replaced by default).
#[test]
fn build_client_resolves_the_configured_timeout() {
    let config = router_config("https://example.com", Some(1234));
    assert_eq!(
        cloud_providers::base::resolve_timeout(&config),
        std::time::Duration::from_millis(1234)
    );
}
