//! What an attempt on a caller's credential puts on the wire (gh#240 S1b),
//! through a real `OpenAIAdapter` against a mock provider.
//!
//! `credential.rs` pins the key slots of the config such an attempt hands the
//! adapter. These tests pin the request an adapter makes from it: the caller's
//! key is the only key in it, whichever slots the operator filled, and the
//! router's `headers` go out as configured.
//!
//! The doubles and builders come from `super::tests`; see `reservation_tests.rs`.

use super::tests::{chat_model, chat_request, gw_from, one_model_chain};
use super::*;
use crate::types::config::RouterConfig;
use crate::types::wire::WireError;
use cloud_providers::openai::OpenAIAdapter;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ROUTER: &str = "byok";
const MODEL: &str = "byok-model";
const CHAIN: &str = "byok_chain";
/// The variable the operator's routers name in `api_key_env`. [`EnvKey`] sets it.
const OPERATOR_KEY_ENV: &str = "GW240_WIRE_OPERATOR_KEY";
/// A header an operator configured on the router to carry a credential of its own.
const OPERATOR_HEADER: &str = "x-operator-key";

/// The key the caller sends with the request.
fn caller_key() -> String {
    format!("sk-{}", "caller-fedcba9876543210")
}

/// The key in the operator's `api_key` slot.
fn operator_literal_key() -> String {
    format!("sk-{}", "operator-literal-0123456789abcdef")
}

/// The key the operator's `api_key_env` variable holds.
fn operator_env_key() -> String {
    format!("sk-{}", "operator-env-0123456789abcdef")
}

/// The token in the operator's `bearer_token` slot.
fn operator_bearer() -> String {
    format!("oauth-{}", "operator-bearer-0123456789abcdef")
}

/// The credential the operator put in the router's `headers`.
fn operator_header_key() -> String {
    format!("hk-{}", "operator-header-0123456789abcdef")
}

/// Every key the operator configured in a key slot, by the slot it is in.
fn operator_slot_keys() -> [(&'static str, String); 3] {
    [
        ("api_key", operator_literal_key()),
        ("api_key_env", operator_env_key()),
        ("bearer_token", operator_bearer()),
    ]
}

/// [`OPERATOR_KEY_ENV`] holding the operator's key, for as long as this lives.
struct EnvKey;

impl EnvKey {
    fn set() -> Self {
        // SAFETY: test-only. No other test reads or writes this variable, and
        // the only reader here is the adapter resolving its key through `std::env`.
        unsafe {
            std::env::set_var(OPERATOR_KEY_ENV, operator_env_key());
        }
        Self
    }
}

impl Drop for EnvKey {
    fn drop(&mut self) {
        // SAFETY: see `set`.
        unsafe {
            std::env::remove_var(OPERATOR_KEY_ENV);
        }
    }
}

/// A router at `url` with the operator's credential in the given slots.
fn router(
    url: &str,
    api_key_env: Option<&str>,
    api_key: Option<String>,
    bearer_token: Option<String>,
) -> RouterConfig {
    RouterConfig {
        adapter: None,
        plane: Default::default(),
        url: url.to_string(),
        api_key_env: api_key_env.map(str::to_string),
        api_key,
        bearer_token,
        enabled: true,
        timeout_ms: Some(5000),
        headers: HashMap::new(),
    }
}

/// A provider that serves every chat completion.
async fn provider() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": "served"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        })))
        .mount(&server)
        .await;
    server
}

/// A gateway whose one chat chain is a real `OpenAIAdapter` on `router`.
async fn gateway(router: RouterConfig) -> Gateway {
    let gw = gw_from(GatewayConfig {
        routers: HashMap::from([(ROUTER.to_string(), router)]),
        models: HashMap::from([(MODEL.to_string(), chat_model(MODEL, ROUTER, "byok"))]),
        chains: HashMap::from([(CHAIN.to_string(), one_model_chain(CHAIN, MODEL, ROUTER))]),
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    });
    gw.adapters
        .register(Arc::new(
            OpenAIAdapter::with_id(ROUTER).expect("an openai adapter"),
        ))
        .await;
    gw
}

/// A chat request on the chain, on the operator's credential.
fn operator_request() -> InferenceRequest {
    let mut request = chat_request();
    request.chain = Some(CHAIN.to_string());
    request
}

/// A chat request on the chain, carrying the caller's key for the router.
fn caller_request() -> InferenceRequest {
    let mut request = operator_request();
    request.credentials.insert(ROUTER.to_string(), caller_key());
    request
}

/// Serve `request` and return what `provider` received for it.
async fn sent_for(
    gw: &Gateway,
    provider: &MockServer,
    request: &InferenceRequest,
) -> wiremock::Request {
    if let Err(err) = gw.execute(request).await {
        panic!(
            "the provider serves the call, got {}",
            WireError::from_gateway(&err).code
        );
    }
    provider
        .received_requests()
        .await
        .expect("the mock provider records what it receives")
        .pop()
        .expect("the adapter reached the provider")
}

/// Whether `sent` carries `value` as its whole `name` header.
fn header_is(sent: &wiremock::Request, name: &str, value: &str) -> bool {
    sent.headers.get(name).map(|v| v.as_bytes()) == Some(value.as_bytes())
}

/// Whether `sent` presents `key` as its bearer.
fn bearer_is(sent: &wiremock::Request, key: &str) -> bool {
    header_is(sent, "authorization", &format!("Bearer {key}"))
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Where in `sent` the value `secret` appears: the names of the headers that
/// carry it, and `url` or `body` when those do. The value itself is not returned.
fn places_carrying(sent: &wiremock::Request, secret: &str) -> Vec<String> {
    let secret = secret.as_bytes();
    let mut places: Vec<String> = sent
        .headers
        .iter()
        .filter(|(_, value)| contains(value.as_bytes(), secret))
        .map(|(name, _)| format!("header {name}"))
        .collect();
    if contains(sent.url.as_str().as_bytes(), secret) {
        places.push("url".to_string());
    }
    if contains(&sent.body, secret) {
        places.push("body".to_string());
    }
    places
}

#[tokio::test]
async fn a_caller_attempt_sends_the_callers_key_and_no_operator_key_slot() {
    let _operator_env_key = EnvKey::set();
    // Each router as the operator keyed it, with the key it presents by itself.
    let routers = [
        (
            "a router keyed from the environment",
            router("", Some(OPERATOR_KEY_ENV), None, None),
            operator_env_key(),
        ),
        (
            "a router keyed in both api-key slots",
            router(
                "",
                Some(OPERATOR_KEY_ENV),
                Some(operator_literal_key()),
                None,
            ),
            operator_literal_key(),
        ),
        (
            "a bearer router keyed in every slot",
            router(
                "",
                Some(OPERATOR_KEY_ENV),
                Some(operator_literal_key()),
                Some(operator_bearer()),
            ),
            operator_bearer(),
        ),
    ];

    for (kind, router, operators_own) in routers {
        let provider = provider().await;
        let gw = gateway(RouterConfig {
            url: provider.uri(),
            ..router
        })
        .await;

        let sent = sent_for(&gw, &provider, &operator_request()).await;
        assert!(
            bearer_is(&sent, &operators_own)
                && places_carrying(&sent, &operators_own) == ["header authorization"],
            "{kind}: with no caller credential the operator's key is what is sent, as the bearer"
        );

        let sent = sent_for(&gw, &provider, &caller_request()).await;
        assert!(
            bearer_is(&sent, &caller_key()),
            "{kind}: the caller's key is what is sent"
        );
        for (slot, key) in operator_slot_keys() {
            let places = places_carrying(&sent, &key);
            assert!(
                places.is_empty(),
                "{kind}: the operator's {slot} key went out on a caller's attempt, in {places:?}"
            );
        }
    }
}

/// The limit of what a caller's attempt withholds: the engine cannot tell which
/// of a router's `headers` are credentials, so it sends them all as configured.
/// An operator credential kept there goes out beside the caller's key.
#[tokio::test]
async fn operator_headers_are_sent_unchanged_on_a_caller_attempt() {
    let provider = provider().await;
    let mut router = router(&provider.uri(), None, Some(operator_literal_key()), None);
    router.headers = HashMap::from([
        (OPERATOR_HEADER.to_string(), operator_header_key()),
        ("x-title".to_string(), "gateway".to_string()),
    ]);
    let gw = gateway(router).await;

    let sent = sent_for(&gw, &provider, &caller_request()).await;

    assert!(
        bearer_is(&sent, &caller_key()),
        "the caller's key is what is sent"
    );
    assert!(
        header_is(&sent, OPERATOR_HEADER, &operator_header_key()),
        "a credential the operator configured as a header is still sent"
    );
    assert!(
        header_is(&sent, "x-title", "gateway"),
        "the router's other headers are still sent"
    );
}
