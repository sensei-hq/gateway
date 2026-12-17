//! `CredentialPolicy::CallerOnly` at the engine boundary (gh#240 S3c):
//! fail-closed dispatch, remedy precedence, revocation between requests,
//! and keyless routers.
//!
//! The counting adapter records every invocation and the api key it was
//! handed, so "never dispatched" and "served on the operator's key" are
//! asserted on what the adapter saw, not on the absence of an error.
//!
//! The doubles and builders come from `super::tests`; see
//! `credential_source_tests.rs`.

use super::tests::{
    RecordingStore, ab_chain_config, ab_gateway, chat_model, chat_request, collect_stream,
    one_model_chain,
};
use super::*;
use crate::gates::RouterHealthRead as _;
use crate::types::config::{DistinctBy, PanelConfig, PanelSlot, RouterConfig};
use crate::types::credential::CredentialPolicy;
use crate::types::error::HumanAction;
use crate::types::request::StreamChunk;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

const A: &str = "A";
const B: &str = "B";

fn caller_key() -> String {
    format!("sk-{}", "caller-fedcba9876543210")
}

fn operator_key() -> String {
    format!("sk-{}", "operator-0123456789abcdef")
}

/// The credential this attempt was handed, as the adapter sees it.
fn presented_key(cfg: &RouterConfig) -> String {
    cfg.api_key
        .clone()
        .or_else(|| cfg.bearer_token.clone())
        .unwrap_or_default()
}

/// What a router's adapter does when invoked.
#[derive(Clone, Copy)]
enum Behavior {
    Serve,
    AuthReject,
    /// Answers a 500 whose body echoes the credential it was handed.
    EchoPresentedKey,
    /// Answers a 401 whose body echoes the credential it was handed.
    EchoPresentedKeyAuth,
    /// Opens a stream that dies mid-way with an echoing 500.
    EchoMidStream,
    /// Answers with a transport `Network` error from a refused connection
    /// whose URL carries the presented key.
    NetworkRefused,
    /// Answers `Authentication` exactly when the config carries no key at
    /// all — the missing-key shape a keyless router's adapter produces.
    MissingKeyReject,
}

/// Shared call counter for a [`Counting`] adapter.
type Counter = Arc<AtomicUsize>;
/// Shared record of the api keys a [`Counting`] adapter was handed.
type SeenKeys = Arc<Mutex<Vec<Option<String>>>>;

/// A chat adapter that counts its invocations and records the api key each
/// one was handed.
struct Counting {
    id: String,
    behavior: Behavior,
    declares: bool,
    calls: Counter,
    seen_api_keys: SeenKeys,
}

impl Counting {
    fn new(id: &str, behavior: Behavior) -> (Self, Counter, SeenKeys) {
        Self::with_declaration(id, behavior, true)
    }

    fn with_declaration(id: &str, behavior: Behavior, declares: bool) -> (Self, Counter, SeenKeys) {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                id: id.to_string(),
                behavior,
                declares,
                calls: calls.clone(),
                seen_api_keys: seen.clone(),
            },
            calls,
            seen,
        )
    }

    fn note_call(&self, cfg: &RouterConfig) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen_api_keys
            .lock()
            .unwrap()
            .push(cfg.api_key.clone().or_else(|| cfg.bearer_token.clone()));
    }

    async fn answer(
        &self,
        cfg: &RouterConfig,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        self.note_call(cfg);
        match self.behavior {
            Behavior::Serve => Ok(crate::types::io::ChatResponse {
                content: Some("ok".into()),
                model: Some("counting-model".into()),
                ..Default::default()
            }),
            Behavior::AuthReject => Err(GatewayError::Authentication {
                adapter: self.id.clone(),
                message: "bad key".into(),
            }),
            Behavior::EchoPresentedKey | Behavior::EchoMidStream => {
                Err(GatewayError::ProviderError {
                    adapter: self.id.clone(),
                    message: format!("provider echoes [{}] back", presented_key(cfg)),
                    status: Some(500),
                })
            }
            Behavior::EchoPresentedKeyAuth => Err(GatewayError::Authentication {
                adapter: self.id.clone(),
                message: format!("provider echoes [{}] back", presented_key(cfg)),
            }),
            Behavior::NetworkRefused => {
                // The fixture URL carries this suite's caller-key constant (equal to
                // the presented key by construction in the tests using this
                // behavior) — the URL-borne-secret shape sanitize strips.
                let url = format!("https://127.0.0.1:1/chat?key={}", caller_key());
                match reqwest::Client::new().get(&url).send().await {
                    Ok(_) => unreachable!("a closed local port refuses"),
                    Err(e) => Err(GatewayError::Network(e)),
                }
            }
            Behavior::MissingKeyReject => {
                if cfg.api_key.is_none() && cfg.bearer_token.is_none() {
                    Err(GatewayError::Authentication {
                        adapter: self.id.clone(),
                        message: "no key configured".into(),
                    })
                } else {
                    Ok(crate::types::io::ChatResponse {
                        content: Some("ok".into()),
                        model: Some("counting-model".into()),
                        ..Default::default()
                    })
                }
            }
        }
    }
}

impl crate::adapters::capability::Model for Counting {
    fn id(&self) -> &str {
        &self.id
    }

    fn uses_router_credential(&self) -> bool {
        self.declares
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for Counting {
    async fn chat(
        &self,
        cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        self.answer(cfg).await
    }

    async fn chat_stream(
        &self,
        cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<
        std::pin::Pin<Box<dyn futures::Stream<Item = Result<StreamChunk, GatewayError>> + Send>>,
        GatewayError,
    > {
        self.note_call(cfg);
        match self.behavior {
            Behavior::Serve => {
                let chunks: Vec<Result<StreamChunk, GatewayError>> = vec![Ok(StreamChunk {
                    content: "ok".to_string(),
                    finish_reason: Some("stop".to_string()),
                    usage: None,
                    tool_calls: Vec::new(),
                })];
                Ok(Box::pin(futures::stream::iter(chunks)))
            }
            Behavior::AuthReject => Err(GatewayError::Authentication {
                adapter: self.id.clone(),
                message: "bad key".into(),
            }),
            Behavior::EchoPresentedKey | Behavior::EchoPresentedKeyAuth => {
                Err(GatewayError::Authentication {
                    adapter: self.id.clone(),
                    message: format!("provider echoes [{}] back", presented_key(cfg)),
                })
            }
            Behavior::EchoMidStream => {
                let failure = GatewayError::ProviderError {
                    adapter: self.id.clone(),
                    message: format!("provider echoes [{}] back", presented_key(cfg)),
                    status: Some(500),
                };
                let chunks: Vec<Result<StreamChunk, GatewayError>> = vec![
                    Ok(StreamChunk {
                        content: "partial".to_string(),
                        finish_reason: None,
                        usage: None,
                        tool_calls: Vec::new(),
                    }),
                    Err(failure),
                ];
                Ok(Box::pin(futures::stream::iter(chunks)))
            }
            Behavior::NetworkRefused => {
                // The fixture URL carries this suite's caller-key constant (equal to
                // the presented key by construction in the tests using this
                // behavior) — the URL-borne-secret shape sanitize strips.
                let url = format!("https://127.0.0.1:1/chat?key={}", caller_key());
                match reqwest::Client::new().get(&url).send().await {
                    Ok(_) => unreachable!("a closed local port refuses"),
                    Err(e) => Err(GatewayError::Network(e)),
                }
            }
            Behavior::MissingKeyReject => {
                if cfg.api_key.is_none() && cfg.bearer_token.is_none() {
                    Err(GatewayError::Authentication {
                        adapter: self.id.clone(),
                        message: "no key configured".into(),
                    })
                } else {
                    let chunks: Vec<Result<StreamChunk, GatewayError>> = vec![Ok(StreamChunk {
                        content: "ok".to_string(),
                        finish_reason: Some("stop".to_string()),
                        usage: None,
                        tool_calls: Vec::new(),
                    })];
                    Ok(Box::pin(futures::stream::iter(chunks)))
                }
            }
        }
    }
}

/// The `[A, B]` chain with the operator's key configured on both routers.
fn ab_config_with_operator_keys() -> GatewayConfig {
    let mut config = ab_chain_config(vec![]);
    for r in ["A", "B"] {
        config.routers.get_mut(r).unwrap().api_key = Some(operator_key());
    }
    config
}

type Counters = (Counter, SeenKeys);

async fn register_counting(gw: &Gateway, router: &str, behavior: Behavior) -> Counters {
    let (adapter, calls, seen) = Counting::new(router, behavior);
    gw.adapters.register_chat(Arc::new(adapter)).await;
    (calls, seen)
}

/// Register a counting adapter that does NOT declare it can present a
/// per-request credential (gh#240 S4's undeclared adapter).
async fn register_undeclared(gw: &Gateway, router: &str, behavior: Behavior) -> Counters {
    let (adapter, calls, seen) = Counting::with_declaration(router, behavior, false);
    gw.adapters.register_chat(Arc::new(adapter)).await;
    (calls, seen)
}

fn calls(counter: &Counters) -> usize {
    counter.0.load(Ordering::SeqCst)
}

fn seen_keys(counter: &Counters) -> Vec<Option<String>> {
    counter.1.lock().unwrap().clone()
}

/// A request under `CallerOnly` carrying the caller's key for `routers` only.
fn caller_only_with_keys(routers: &[&str]) -> InferenceRequest {
    let mut request = chat_request();
    request.credential_policy = CredentialPolicy::CallerOnly;
    for r in routers {
        request.credentials.insert(r.to_string(), caller_key());
    }
    request
}

fn all_gated_provide(err: &GatewayError) -> bool {
    matches!(
        err,
        GatewayError::AllGated {
            resume_after: None,
            human_action: Some(HumanAction::ProvideCredential),
            ..
        }
    )
}

#[tokio::test]
async fn caller_only_never_dispatches_on_the_operator_key() {
    let gw = ab_gateway(ab_config_with_operator_keys());
    let a = register_counting(&gw, A, Behavior::Serve).await;
    let b = register_counting(&gw, B, Behavior::Serve).await;

    let err = gw.execute(&caller_only_with_keys(&[])).await.unwrap_err();

    assert!(
        all_gated_provide(&err),
        "CallerOnly with no caller credential is AllGated/ProvideCredential, got {err}"
    );
    if let GatewayError::AllGated { skipped, .. } = &err {
        assert!(
            skipped.iter().any(|s| s.contains("A:a-model")),
            "the skipped list names candidate A: {skipped:?}"
        );
    }
    assert_eq!(calls(&a), 0, "A's adapter must never be invoked");
    assert_eq!(calls(&b), 0, "B's adapter must never be invoked");
}

#[tokio::test]
async fn caller_only_serves_only_candidates_the_caller_has_a_key_for() {
    let gw = ab_gateway(ab_config_with_operator_keys());
    let a = register_counting(&gw, A, Behavior::AuthReject).await;
    let b = register_counting(&gw, B, Behavior::Serve).await;

    let resp = gw
        .execute(&caller_only_with_keys(&[B]))
        .await
        .expect("B has a caller key and serves");

    assert!(resp.success);
    assert_eq!(calls(&a), 0, "A has no caller key: never dispatched");
    assert_eq!(calls(&b), 1, "B served the call");
    assert_eq!(
        seen_keys(&b),
        [Some(caller_key())],
        "B presented the caller's key, not the operator's"
    );
}

#[tokio::test]
async fn caller_only_does_not_fall_back_to_an_operator_keyed_router_after_a_caller_401() {
    let gw = ab_gateway(ab_config_with_operator_keys());
    let a = register_counting(&gw, A, Behavior::AuthReject).await;
    let b = register_counting(&gw, B, Behavior::Serve).await;

    let err = gw.execute(&caller_only_with_keys(&[A])).await.unwrap_err();

    match &err {
        GatewayError::AllGated {
            resume_after,
            human_action,
            skipped,
            ..
        } => {
            assert!(
                resume_after.is_none(),
                "an auth gate has no wake-up deadline"
            );
            assert_eq!(
                *human_action,
                Some(HumanAction::RotateCredential),
                "the rejected caller key is the remedy to report, not ProvideCredential: {err}"
            );
            assert!(
                skipped.iter().any(|s| s.contains("B:b-model")
                    && s.contains("request requires a caller credential")),
                "B is named as skipped for want of a caller credential: {skipped:?}"
            );
        }
        other => panic!("expected AllGated, got {other}"),
    }
    assert_eq!(calls(&a), 1, "A was attempted on the caller's key");
    assert_eq!(
        calls(&b),
        0,
        "B must not be tried on the operator's key under CallerOnly"
    );
}

#[tokio::test]
async fn caller_only_applies_to_a_direct_router_and_model_request() {
    let gw = ab_gateway(ab_config_with_operator_keys());
    let a = register_counting(&gw, A, Behavior::Serve).await;

    let mut request = caller_only_with_keys(&[]);
    request.router = Some(A.to_string());
    request.model = Some("a-model".to_string());
    let err = gw.execute(&request).await.unwrap_err();

    assert!(all_gated_provide(&err), "got {err}");
    assert_eq!(calls(&a), 0, "the direct candidate is never dispatched");
}

#[tokio::test]
async fn a_caller_only_stream_never_dispatches_on_the_operator_key() {
    let gw = ab_gateway(ab_config_with_operator_keys());
    let a = register_counting(&gw, A, Behavior::Serve).await;
    let b = register_counting(&gw, B, Behavior::Serve).await;

    match gw.execute_stream(&caller_only_with_keys(&[])).await {
        Err(e) => assert!(
            all_gated_provide(&e),
            "a CallerOnly stream with no credential is Err(AllGated/ProvideCredential), got {e}"
        ),
        Ok(_) => panic!("expected Err(AllGated) before any stream exists"),
    }
    assert_eq!(calls(&a), 0);
    assert_eq!(calls(&b), 0);
}

#[tokio::test]
async fn a_caller_only_stream_whose_only_key_is_rejected_ends_all_gated() {
    let gw = ab_gateway(ab_config_with_operator_keys());
    let a = register_counting(&gw, A, Behavior::AuthReject).await;
    let b = register_counting(&gw, B, Behavior::Serve).await;

    let events = collect_stream(&gw, &caller_only_with_keys(&[A])).await;

    assert!(
        events.iter().any(|e| matches!(
            e,
            StreamEvent::Error {
                code,
                resume_after: None,
                ..
            } if code == "all_gated"
        )),
        "the terminal event is all_gated with no wake-up: {events:?}"
    );
    assert_eq!(calls(&a), 1, "A was streamed on the caller's key");
    assert_eq!(calls(&b), 0, "B is never dispatched on the operator's key");
}

#[tokio::test]
async fn a_caller_only_panel_slot_without_a_caller_key_fails_closed() {
    let config = GatewayConfig {
        routers: HashMap::from([
            (
                A.to_string(),
                crate::types::config::RouterConfig {
                    api_key: Some(operator_key()),
                    ..ab_config_with_operator_keys()
                        .routers
                        .get(A)
                        .unwrap()
                        .clone()
                },
            ),
            (
                B.to_string(),
                crate::types::config::RouterConfig {
                    api_key: Some(operator_key()),
                    ..ab_config_with_operator_keys()
                        .routers
                        .get(B)
                        .unwrap()
                        .clone()
                },
            ),
        ]),
        models: HashMap::from([
            ("a-model".to_string(), chat_model("a-model", A, "fam-a")),
            ("b-model".to_string(), chat_model("b-model", B, "fam-b")),
        ]),
        chains: HashMap::from([
            ("c-a".to_string(), one_model_chain("c-a", "a-model", A)),
            ("c-b".to_string(), one_model_chain("c-b", "b-model", B)),
        ]),
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let gw = ab_gateway(config);
    let a = register_counting(&gw, A, Behavior::Serve).await;
    let b = register_counting(&gw, B, Behavior::Serve).await;

    let panel = PanelConfig {
        id: "p".to_string(),
        capability: Capability::TextChat,
        distinct_by: DistinctBy::Family,
        strict: false,
        slots: vec![
            PanelSlot {
                chain: "c-a".to_string(),
                label: Some("a-slot".to_string()),
                system_prompt: None,
            },
            PanelSlot {
                chain: "c-b".to_string(),
                label: Some("b-slot".to_string()),
                system_prompt: None,
            },
        ],
    };

    let resp = gw
        .execute_panel(&caller_only_with_keys(&[A]), &panel)
        .await
        .expect("the panel itself runs; slots fail in isolation");

    let slot_b = resp
        .slots
        .iter()
        .find(|s| s.label.as_deref() == Some("b-slot"))
        .expect("b slot present");
    match &slot_b.result {
        Err(e) => assert!(
            all_gated_provide(e),
            "the slot without a caller key fails closed: {e}"
        ),
        Ok(_) => panic!("the b slot must fail closed under CallerOnly"),
    }
    let slot_a = resp
        .slots
        .iter()
        .find(|s| s.label.as_deref() == Some("a-slot"))
        .expect("a slot present");
    assert!(
        slot_a.result.is_ok(),
        "the keyed slot serves: {:?}",
        slot_a.result
    );
    assert_eq!(calls(&a), 1);
    assert_eq!(calls(&b), 0, "B's adapter never invoked");
}

#[tokio::test]
async fn a_credential_absent_from_the_next_request_is_not_reused() {
    let gw = ab_gateway(ab_config_with_operator_keys());
    let a = register_counting(&gw, A, Behavior::Serve).await;

    gw.execute(&caller_only_with_keys(&[A]))
        .await
        .expect("call 1 serves on the caller's key");
    let err = gw.execute(&caller_only_with_keys(&[])).await.unwrap_err();

    assert!(all_gated_provide(&err), "call 2 fails closed: {err}");
    assert_eq!(
        calls(&a),
        1,
        "the adapter saw exactly the first call — nothing is cached between requests"
    );
}

#[tokio::test]
async fn a_credential_absent_from_the_next_request_uses_the_operator_key_only_under_operator_fallback()
 {
    let gw = ab_gateway(ab_config_with_operator_keys());
    let a = register_counting(&gw, A, Behavior::Serve).await;

    gw.execute(&caller_only_with_keys(&[A]))
        .await
        .expect("call 1 serves on the caller's key");

    let mut second = chat_request();
    second.credential_policy = CredentialPolicy::OperatorFallback;
    gw.execute(&second)
        .await
        .expect("under OperatorFallback the operator's key serves");

    assert_eq!(
        seen_keys(&a),
        [Some(caller_key()), Some(operator_key())],
        "call 1 presented the caller's key, call 2 the operator's"
    );
}

#[tokio::test]
async fn a_keyless_router_without_a_caller_key_is_skipped_under_caller_only() {
    let store = Arc::new(RecordingStore::default());
    let gw = ab_gateway(ab_chain_config(vec![])).with_store(store.clone());
    let a = register_counting(&gw, A, Behavior::MissingKeyReject).await;
    let b = register_counting(&gw, B, Behavior::MissingKeyReject).await;

    let err = gw.execute(&caller_only_with_keys(&[])).await.unwrap_err();

    assert!(all_gated_provide(&err), "got {err}");
    assert_eq!(calls(&a), 0);
    assert_eq!(calls(&b), 0);
    assert!(
        gw.model_lockout.get("A:a-model").is_none(),
        "no lock is written for a candidate that was never attempted"
    );
}

#[tokio::test]
async fn a_keyless_router_without_a_caller_key_fails_as_before_under_operator_fallback() {
    let store = Arc::new(RecordingStore::default());
    let gw = ab_gateway(ab_chain_config(vec![])).with_store(store.clone());
    let a = register_counting(&gw, A, Behavior::MissingKeyReject).await;
    register_counting(&gw, B, Behavior::MissingKeyReject).await;

    let err = gw.execute(&chat_request()).await.unwrap_err();

    assert!(
        matches!(
            err,
            GatewayError::AllGated {
                human_action: Some(HumanAction::RotateCredential),
                ..
            }
        ),
        "the missing-key Authentication exhausts as before: {err}"
    );
    assert_eq!(calls(&a), 1, "A was attempted and answered Authentication");
    assert!(
        gw.model_lockout.get("A:a-model").is_some(),
        "the terminal lock is written, pinning pre-gh#240 behaviour"
    );
    let traces = store.traces();
    assert_eq!(traces.len(), 1, "one stored trace");
    assert!(
        traces[0]
            .trace
            .attempts
            .iter()
            .all(|at| at.credential_source
                == Some(crate::types::credential::CredentialSource::Operator)),
        "every attempt names the operator source: {:?}",
        traces[0].trace.attempts
    );
}

#[tokio::test]
async fn an_empty_per_call_credential_is_an_invalid_request() {
    let gw = ab_gateway(ab_config_with_operator_keys());
    let a = register_counting(&gw, A, Behavior::Serve).await;

    let mut request = chat_request();
    request.credentials.insert(A.to_string(), String::new());

    let err = gw.execute(&request).await.unwrap_err();
    assert!(
        matches!(&err, GatewayError::InvalidRequest { message } if message == "credentials['A'] is not a usable credential value"),
        "unary refuses the empty value before selection: {err}"
    );

    match gw.execute_stream(&request).await {
        Err(e) => assert!(
            matches!(&e, GatewayError::InvalidRequest { message } if message == "credentials['A'] is not a usable credential value"),
            "stream refuses the empty value before any stream exists: {e}"
        ),
        Ok(_) => panic!("expected Err(InvalidRequest) before any stream exists"),
    }
    assert_eq!(calls(&a), 0, "nothing reaches the adapter");
}

#[tokio::test]
async fn a_per_call_credential_with_a_control_character_is_an_invalid_request() {
    let gw = ab_gateway(ab_config_with_operator_keys());
    let a = register_counting(&gw, A, Behavior::Serve).await;

    let mut request = chat_request();
    request
        .credentials
        .insert(A.to_string(), format!("sk-{}\n", "caller-fedcba9876543210"));

    for err in [
        gw.execute(&request).await.unwrap_err(),
        match gw.execute_stream(&request).await {
            Err(e) => e,
            Ok(_) => panic!("expected Err(InvalidRequest) before any stream exists"),
        },
    ] {
        match &err {
            GatewayError::InvalidRequest { message } => {
                assert_eq!(message, "credentials['A'] is not a usable credential value");
                assert!(
                    !message.contains("caller-fedcba"),
                    "the message names the router and never the value: {message}"
                );
            }
            other => panic!("expected InvalidRequest, got {other}"),
        }
    }
    assert_eq!(calls(&a), 0, "nothing reaches the adapter");
}

#[cfg(feature = "cloud")]
#[tokio::test]
async fn a_malformed_per_call_credential_never_reaches_the_wire_or_cools_the_router() {
    use crate::gates::RouterHealthRead as _;
    use cloud_providers::openai::OpenAIAdapter;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": "served"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        })))
        .mount(&server)
        .await;

    let mut config = ab_chain_config(vec![]);
    config.routers.get_mut(A).unwrap().url = server.uri();
    config.routers.get_mut(A).unwrap().api_key = Some(operator_key());
    let gw = ab_gateway(config);
    gw.adapters
        .register(Arc::new(
            OpenAIAdapter::with_id(A).expect("an openai adapter"),
        ))
        .await;

    let mut request = chat_request();
    request
        .credentials
        .insert(A.to_string(), format!("sk-{}\n", "caller-fedcba9876543210"));

    let err = gw.execute(&request).await.unwrap_err();
    assert!(
        matches!(&err, GatewayError::InvalidRequest { .. }),
        "a key ending in a newline is refused as the caller's fault: {err}"
    );
    let received = server.received_requests().await.unwrap();
    assert!(
        received.is_empty(),
        "zero requests reached the provider, got {}",
        received.len()
    );
    assert!(
        gw.cooldown.cooling_until(A).is_none(),
        "the router is not cooled for a malformed caller value"
    );
    assert!(
        gw.circuit_breaker.can_execute("A:a-model"),
        "the breaker stays closed"
    );
}

#[tokio::test]
async fn a_per_call_credential_for_an_undeclared_adapter_falls_back_and_casts_no_health_vote() {
    let gw = ab_gateway(ab_config_with_operator_keys());
    let a = register_undeclared(&gw, A, Behavior::Serve).await;
    let b = register_counting(&gw, B, Behavior::Serve).await;

    let mut request = chat_request();
    request.credentials.insert(A.to_string(), caller_key());
    let resp = gw.execute(&request).await.expect("B serves the call");

    assert!(resp.success);
    assert_eq!(calls(&a), 0, "the undeclared adapter is never invoked");
    assert_eq!(calls(&b), 1, "the walk fell back to B");
    assert!(
        gw.circuit_breaker.can_execute("A:a-model"),
        "the refusal casts no breaker vote"
    );
    assert!(
        gw.model_lockout.get("A:a-model").is_none(),
        "the refusal writes no lock"
    );
}

#[tokio::test]
async fn a_per_call_credential_for_an_undeclared_adapter_falls_back_on_stream_and_casts_no_health_vote()
 {
    let gw = ab_gateway(ab_config_with_operator_keys());
    let a = register_undeclared(&gw, A, Behavior::Serve).await;
    let b = register_counting(&gw, B, Behavior::Serve).await;

    let mut request = chat_request();
    request.credentials.insert(A.to_string(), caller_key());
    let events = collect_stream(&gw, &request).await;

    assert!(
        events.iter().any(|e| matches!(e, StreamEvent::Done { .. })),
        "B serves the stream: {events:?}"
    );
    assert_eq!(calls(&a), 0, "the undeclared adapter is never invoked");
    assert_eq!(calls(&b), 1, "the walk fell back to B");
    assert!(
        gw.circuit_breaker.can_execute("A:a-model"),
        "the refusal casts no breaker vote"
    );
    assert!(
        gw.model_lockout.get("A:a-model").is_none(),
        "the refusal writes no lock"
    );
}

#[tokio::test]
async fn caller_only_never_serves_from_an_adapter_that_ignores_the_key() {
    // The only candidate is the undeclared adapter, carrying a caller entry.
    let mut config = ab_chain_config(vec![]);
    config.routers.get_mut(A).unwrap().api_key = Some(operator_key());
    config.chains = HashMap::from([("c-a".to_string(), one_model_chain("c-a", "a-model", A))]);
    let gw = ab_gateway(config);
    let a = register_undeclared(&gw, A, Behavior::Serve).await;

    let request = caller_only_with_keys(&[A]);
    let err = gw.execute(&request).await.unwrap_err();

    assert!(
        matches!(
            &err,
            GatewayError::AllAttemptsFailed {
                retryable: false,
                ..
            }
        ),
        "alone, the undeclared adapter exhausts as non-retryable InputRejected: {err}"
    );
    assert_eq!(calls(&a), 0, "the adapter is never invoked");
}

/// A gateway over `[A, B]` with operator keys on both routers, falling over
/// on provider errors, writing rows/traces to `store`.
fn echo_gateway(store: &Arc<RecordingStore>) -> Gateway {
    use crate::types::config::FallbackTrigger;
    let mut config = ab_chain_config(vec![FallbackTrigger::ProviderError]);
    for r in [A, B] {
        config.routers.get_mut(r).unwrap().api_key = Some(operator_key());
    }
    ab_gateway(config).with_store(store.clone())
}

fn request_with_both_keys() -> InferenceRequest {
    let mut request = chat_request();
    request.credentials.insert(A.to_string(), caller_key());
    request.credentials.insert(B.to_string(), caller_key());
    request
}

#[tokio::test]
async fn a_provider_echoing_the_per_call_credential_never_reaches_the_caller_the_ledger_or_the_trace()
 {
    let store = Arc::new(RecordingStore::default());
    let gw = echo_gateway(&store);
    register_counting(&gw, A, Behavior::EchoPresentedKey).await;
    register_counting(&gw, B, Behavior::EchoPresentedKey).await;

    let err = gw.execute(&request_with_both_keys()).await.unwrap_err();
    let secret = caller_key();

    let attempts_detail = match &err {
        GatewayError::AllAttemptsFailed {
            attempts_detail, ..
        } => attempts_detail.clone(),
        other => panic!("expected AllAttemptsFailed, got {other}"),
    };

    let surfaces = [
        err.to_string(),
        format!("{err:?}"),
        serde_json::to_string(&attempts_detail).unwrap(),
        serde_json::to_string(&crate::types::wire::WireError::from_gateway(&err)).unwrap(),
        serde_json::to_string(&store.calls_for(A)).unwrap(),
        serde_json::to_string(&store.calls_for(B)).unwrap(),
        serde_json::to_string(&store.traces()).unwrap(),
    ];
    for surface in &surfaces {
        assert!(
            !surface.contains(&secret),
            "the echoed credential reaches no surface: {surface}"
        );
    }
    assert!(
        surfaces.iter().any(|s| s.contains("[REDACTED]")),
        "the attempt records show the scrub marker: {surfaces:?}"
    );
}

#[tokio::test]
async fn a_streamed_setup_error_echoing_the_credential_is_scrubbed() {
    let store = Arc::new(RecordingStore::default());
    let gw = echo_gateway(&store);
    register_counting(&gw, A, Behavior::EchoPresentedKeyAuth).await;
    register_counting(&gw, B, Behavior::EchoPresentedKeyAuth).await;

    let events = collect_stream(&gw, &request_with_both_keys()).await;
    let secret = caller_key();
    for event in &events {
        assert!(
            !format!("{event:?}").contains(&secret),
            "no stream event carries the echoed credential: {event:?}"
        );
    }
    for rows in [store.calls_for(A), store.calls_for(B)] {
        let rendered = serde_json::to_string(&rows).unwrap();
        assert!(
            !rendered.contains(&secret),
            "no ledger row carries the echoed credential: {rendered}"
        );
    }
}

#[tokio::test]
async fn a_mid_stream_error_echoing_the_credential_is_scrubbed() {
    let store = Arc::new(RecordingStore::default());
    let gw = echo_gateway(&store);
    register_counting(&gw, A, Behavior::EchoMidStream).await;
    register_counting(&gw, B, Behavior::EchoMidStream).await;

    let events = collect_stream(&gw, &request_with_both_keys()).await;
    let secret = caller_key();
    for event in &events {
        assert!(
            !format!("{event:?}").contains(&secret),
            "no stream event carries the echoed credential: {event:?}"
        );
    }
    for rows in [store.calls_for(A), store.calls_for(B)] {
        let rendered = serde_json::to_string(&rows).unwrap();
        assert!(
            !rendered.contains(&secret),
            "no ledger row carries the echoed credential: {rendered}"
        );
    }
}

#[tokio::test]
async fn a_provider_echoing_the_operator_key_is_scrubbed_too() {
    let store = Arc::new(RecordingStore::default());
    let gw = echo_gateway(&store);
    register_counting(&gw, A, Behavior::EchoPresentedKey).await;
    register_counting(&gw, B, Behavior::EchoPresentedKey).await;

    let err = gw.execute(&chat_request()).await.unwrap_err();
    let secret = operator_key();
    assert!(
        !format!("{err:?} {err}").contains(&secret),
        "the operator's echoed key is scrubbed from the error: {err}"
    );
    let rendered = serde_json::to_string(&store.traces()).unwrap();
    assert!(
        !rendered.contains(&secret),
        "and from the stored trace: {rendered}"
    );
}

#[tokio::test]
async fn a_scrubbed_network_fault_still_cools_the_router() {
    let gw = ab_gateway(ab_config_with_operator_keys());
    register_counting(&gw, A, Behavior::NetworkRefused).await;

    let mut request = chat_request();
    request.credentials.insert(A.to_string(), caller_key());
    let err = gw.execute(&request).await.unwrap_err();

    assert!(
        matches!(&err, GatewayError::AllAttemptsFailed { attempts_detail, .. }
            if attempts_detail.iter().any(|a| a.error.as_deref().is_some_and(|e| e.contains("network error")))),
        "a transport fault stays Network after scrubbing: {err}"
    );
    assert!(
        !err.to_string().contains(&caller_key()),
        "the URL-borne secret is stripped: {err}"
    );
    assert!(
        gw.cooldown.cooling_until(A).is_some(),
        "a scrubbed Network fault still cools the router (variant preserved)"
    );
}

#[tokio::test]
async fn a_rejected_caller_key_is_identifiable_from_the_stored_trace() {
    let store = Arc::new(RecordingStore::default());
    let gw = echo_gateway(&store);
    register_counting(&gw, A, Behavior::AuthReject).await;
    register_counting(&gw, B, Behavior::AuthReject).await;

    let mut request = chat_request();
    request.credentials.insert(A.to_string(), caller_key());
    let _ = gw.execute(&request).await.unwrap_err();

    let traces = store.traces();
    assert_eq!(traces.len(), 1, "one stored trace");
    let attempts = &traces[0].trace.attempts;
    assert_eq!(
        attempts.len(),
        2,
        "both routers were attempted: {attempts:?}"
    );
    assert_eq!(
        attempts[0].credential_source,
        Some(crate::types::credential::CredentialSource::Caller)
    );
    assert!(
        attempts[0]
            .error
            .as_deref()
            .is_some_and(|e| e.ends_with("provider rejected the caller credential")),
        "the caller attempt records the fixed message: {:?}",
        attempts[0].error
    );
    assert_eq!(
        attempts[1].credential_source,
        Some(crate::types::credential::CredentialSource::Operator)
    );
    assert!(
        attempts[1]
            .error
            .as_deref()
            .is_some_and(|e| e.ends_with("bad key")),
        "the operator attempt keeps the provider body: {:?}",
        attempts[1].error
    );
}

#[tokio::test]
async fn a_rejected_caller_key_is_identifiable_from_the_streamed_ledger_row() {
    // A caller attempt that dies mid-stream: its failed row names Caller.
    let store = Arc::new(RecordingStore::default());
    let gw = echo_gateway(&store);
    register_counting(&gw, A, Behavior::EchoMidStream).await;

    let mut request = chat_request();
    request.credentials.insert(A.to_string(), caller_key());
    let _events = collect_stream(&gw, &request).await;

    let row_a = store.calls_for(A);
    assert_eq!(row_a.len(), 1, "one failed row for A: {row_a:?}");
    assert_eq!(
        row_a[0].credential_source,
        Some(crate::types::credential::CredentialSource::Caller),
        "A's row names the caller credential"
    );

    // Both attempts refused at setup: the terminal row is the last attempt's
    // (B, Operator), and the caller attempt is identifiable from the
    // ProviderSwitch reason, which carries the fixed caller-refusal message.
    let store = Arc::new(RecordingStore::default());
    let gw = echo_gateway(&store);
    register_counting(&gw, A, Behavior::AuthReject).await;
    register_counting(&gw, B, Behavior::AuthReject).await;

    let events = collect_stream(&gw, &request).await;
    assert!(
        events.iter().any(|e| matches!(
            e,
            StreamEvent::ProviderSwitch { reason, .. }
                if reason.contains("provider rejected the caller credential")
        )),
        "the switch away from A names the fixed caller-refusal message: {events:?}"
    );
    let row_b = store.calls_for(B);
    assert_eq!(row_b.len(), 1, "one failed row for B: {row_b:?}");
    assert_eq!(
        row_b[0].credential_source,
        Some(crate::types::credential::CredentialSource::Operator),
        "B's row names the operator credential"
    );
}

#[test]
fn a_per_call_credential_never_appears_in_any_span_or_event() {
    use super::tests::span_observability_tests::install_capture;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (capture, _guard) = install_capture();

    runtime.block_on(async {
        // Success on the caller's key.
        let gw = ab_gateway(ab_config_with_operator_keys());
        register_counting(&gw, A, Behavior::Serve).await;
        let mut request = chat_request();
        request.credentials.insert(A.to_string(), caller_key());
        gw.execute(&request).await.expect("served");
        drop(gw);

        // Failure echoing the key, then exhaustion across both routers.
        let gw = echo_gateway(&Arc::new(RecordingStore::default()));
        register_counting(&gw, A, Behavior::EchoPresentedKey).await;
        register_counting(&gw, B, Behavior::EchoPresentedKey).await;
        let _ = gw.execute(&request_with_both_keys()).await.unwrap_err();
    });

    let text = capture.all_fields_text();
    assert!(
        !text.contains(&caller_key()),
        "the per-call credential appears in no span or event field"
    );
}

#[cfg(feature = "cloud")]
#[test]
fn a_per_call_credential_never_appears_in_any_span_or_event_with_a_real_adapter() {
    use super::tests::span_observability_tests::install_capture;
    use cloud_providers::openai::OpenAIAdapter;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let secret = caller_key();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (capture, _guard) = install_capture();

    runtime.block_on(async {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(500)
                    .set_body_string(format!("provider echoes [{secret}] back")),
            )
            .mount(&server)
            .await;

        let mut config = ab_chain_config(vec![]);
        config.routers.get_mut(A).unwrap().url = server.uri();
        config.routers.get_mut(A).unwrap().api_key = Some(operator_key());
        config.chains = HashMap::from([("c-a".to_string(), one_model_chain("c-a", "a-model", A))]);
        let gw = ab_gateway(config);
        gw.adapters
            .register(Arc::new(
                OpenAIAdapter::with_id(A).expect("an openai adapter"),
            ))
            .await;

        let mut request = chat_request();
        request.credentials.insert(A.to_string(), secret.clone());
        let err = gw.execute(&request).await.unwrap_err();
        assert!(
            !format!("{err:?}").contains(&secret),
            "the real adapter's echoed key is scrubbed from the error: {err}"
        );
    });

    let text = capture.all_fields_text();
    assert!(
        !text.contains(&secret),
        "the per-call credential appears in no span or event field (real adapter)"
    );
}

/// The single-candidate config for the S7 tests: router A with an
/// operator key, serving `a-model` on chain `c-a` only.
fn single_candidate_config() -> GatewayConfig {
    let mut config = ab_chain_config(vec![]);
    config.routers.get_mut(A).unwrap().api_key = Some(operator_key());
    config.chains = HashMap::from([("c-a".to_string(), one_model_chain("c-a", "a-model", A))]);
    config
}

#[tokio::test]
async fn a_lock_written_by_a_caller_key_does_not_gate_the_next_caller_keyed_attempt() {
    let gw = ab_gateway(single_candidate_config());
    let a = register_counting(&gw, A, Behavior::AuthReject).await;

    let request = caller_only_with_keys(&[A]);
    let _ = gw.execute(&request).await.unwrap_err();
    assert_eq!(calls(&a), 1, "call 1 attempted A on the caller's key");
    assert!(
        gw.model_lockout.get("A:a-model").is_some(),
        "call 1's caller-key 401 wrote the terminal lock (write side unchanged)"
    );

    let _ = gw.execute(&request).await.unwrap_err();
    assert_eq!(
        calls(&a),
        2,
        "call 2 is attempted despite the lock its predecessor wrote"
    );
}

#[tokio::test]
async fn a_lock_written_by_a_caller_key_does_not_gate_the_next_caller_keyed_stream_attempt() {
    let gw = ab_gateway(single_candidate_config());
    let a = register_counting(&gw, A, Behavior::AuthReject).await;

    let request = caller_only_with_keys(&[A]);
    let _events1 = collect_stream(&gw, &request).await;
    assert_eq!(
        calls(&a),
        1,
        "stream call 1 attempted A on the caller's key"
    );

    let _events2 = collect_stream(&gw, &request).await;
    assert_eq!(
        calls(&a),
        2,
        "stream call 2 is attempted despite the lock its predecessor wrote"
    );
}

#[tokio::test]
async fn an_operator_attempt_still_reads_the_lock_a_caller_key_wrote() {
    let gw = ab_gateway(single_candidate_config());
    let a = register_counting(&gw, A, Behavior::AuthReject).await;

    let _ = gw.execute(&caller_only_with_keys(&[A])).await.unwrap_err();
    assert_eq!(calls(&a), 1);
    assert!(gw.model_lockout.get("A:a-model").is_some());

    let err = gw.execute(&chat_request()).await.unwrap_err();
    assert!(
        matches!(&err, GatewayError::AllGated { .. }),
        "the operator attempt is gated by the lock: {err}"
    );
    assert_eq!(
        calls(&a),
        1,
        "the operator attempt never dispatches A — the lock is read"
    );
}

#[tokio::test]
async fn a_caller_401_still_records_to_the_breaker() {
    let gw = ab_gateway(single_candidate_config());
    let a = register_counting(&gw, A, Behavior::AuthReject).await;

    let request = caller_only_with_keys(&[A]);
    for _ in 0..5 {
        let _ = gw.execute(&request).await.unwrap_err();
    }

    assert_eq!(
        calls(&a),
        5,
        "every caller-keyed attempt dispatched (lockout bypassed each time)"
    );
    assert!(
        !gw.circuit_breaker.can_execute("A:a-model"),
        "five caller-key 401s open the breaker, exactly as operator-keyed ones do"
    );
}

#[tokio::test]
async fn a_per_call_credential_is_never_serialized_by_the_engine() {
    // The mount for S6's kernel refusal in the engine suite: it runs on
    // every feature leg, and the refusal is the kernel's on all of them.
    let mut request = chat_request();
    request.credentials.insert(A.to_string(), caller_key());

    let err = serde_json::to_string(&request).expect_err("credentials refuse serialization");
    assert!(
        err.to_string().contains("not serializable"),
        "the refusal fires: {err}"
    );
    assert!(
        !err.to_string().contains(&caller_key()),
        "the refusal never echoes the credential: {err}"
    );

    let wire = serde_json::to_string(&chat_request()).expect("no credentials serializes");
    assert!(
        !wire.contains(&caller_key()),
        "nothing to leak without a credential"
    );
}

/// Consensus config for the S8 tests: debaters on A/B, synthesizer on S,
/// judge(s) on J — every router carrying the operator's key — plus two
/// addressed specs, `debate` (single judge) and `debate-q` (judge quorum).
fn consensus_config() -> (
    GatewayConfig,
    crate::types::config::ConsensusConfig,
    crate::types::config::ConsensusConfig,
) {
    use crate::types::config::{ConsensusConfig, DistinctBy, PanelConfig, PanelSlot, RoleSpec};

    let mut config = ab_chain_config(vec![]);
    for r in [A, B] {
        config.routers.get_mut(r).unwrap().api_key = Some(operator_key());
    }
    for r in ["S", "J"] {
        let mut rc = config.routers.get(A).unwrap().clone();
        rc.api_key = Some(operator_key());
        config.routers.insert(r.to_string(), rc);
    }
    config
        .models
        .insert("s-model".to_string(), chat_model("s-model", "S", "fam-s"));
    config
        .models
        .insert("j-model".to_string(), chat_model("j-model", "J", "fam-j"));
    config.models.insert(
        "j2-model".to_string(),
        chat_model("j2-model", "J", "fam-j2"),
    );
    config
        .chains
        .insert("c-s".to_string(), one_model_chain("c-s", "s-model", "S"));
    config
        .chains
        .insert("c-j".to_string(), one_model_chain("c-j", "j-model", "J"));
    config
        .chains
        .insert("c-j2".to_string(), one_model_chain("c-j2", "j2-model", "J"));

    // Debate slots need per-router chains (`c-a`/`c-b`, inserted below).
    let debate_panel = PanelConfig {
        id: "debate-panel".to_string(),
        capability: Capability::TextChat,
        distinct_by: DistinctBy::Family,
        strict: false,
        slots: vec![
            PanelSlot {
                chain: "c-a".to_string(),
                label: Some("proposer".to_string()),
                system_prompt: None,
            },
            PanelSlot {
                chain: "c-b".to_string(),
                label: Some("challenger".to_string()),
                system_prompt: None,
            },
        ],
    };
    let spec_judge = ConsensusConfig {
        id: "debate".to_string(),
        capability: Capability::TextChat,
        panel: debate_panel.clone(),
        synthesizer: RoleSpec {
            chain: "c-s".to_string(),
            system_prompt: Some("Merge.".to_string()),
        },
        judge: Some(RoleSpec {
            chain: "c-j".to_string(),
            system_prompt: Some("Judge.".to_string()),
        }),
        judge_quorum: None,
    };
    let spec_quorum = ConsensusConfig {
        id: "debate-q".to_string(),
        capability: Capability::TextChat,
        panel: debate_panel,
        synthesizer: RoleSpec {
            chain: "c-s".to_string(),
            system_prompt: Some("Merge.".to_string()),
        },
        judge: None,
        judge_quorum: Some(PanelConfig {
            id: "judge-panel".to_string(),
            capability: Capability::TextChat,
            distinct_by: DistinctBy::Family,
            strict: false,
            slots: vec![
                PanelSlot {
                    chain: "c-j".to_string(),
                    label: None,
                    system_prompt: None,
                },
                PanelSlot {
                    chain: "c-j2".to_string(),
                    label: None,
                    system_prompt: None,
                },
            ],
        }),
    };
    config
        .consensus
        .insert("debate".to_string(), spec_judge.clone());
    config
        .consensus
        .insert("debate-q".to_string(), spec_quorum.clone());
    // Per-router debate chains over the AB models.
    config
        .chains
        .insert("c-a".to_string(), one_model_chain("c-a", "a-model", A));
    config
        .chains
        .insert("c-b".to_string(), one_model_chain("c-b", "b-model", B));
    (config, spec_judge, spec_quorum)
}

fn addressed_consensus_request(id: &str, routers: &[&str]) -> InferenceRequest {
    let mut request = chat_request();
    request.consensus = Some(id.to_string());
    for r in routers {
        request.credentials.insert(r.to_string(), caller_key());
    }
    request
}

#[tokio::test]
async fn an_addressed_consensus_presents_the_callers_credentials_on_every_leg() {
    // Single-judge spec: debate (A, B), synthesizer (S), judge (J).
    let (config, _spec_judge, _spec_quorum) = consensus_config();
    let gw = ab_gateway(config);
    let a = register_counting(&gw, A, Behavior::Serve).await;
    let b = register_counting(&gw, B, Behavior::Serve).await;
    let s = register_counting(&gw, "S", Behavior::Serve).await;
    let j = register_counting(&gw, "J", Behavior::Serve).await;

    let request = addressed_consensus_request("debate", &[A, B, "S", "J"]);
    gw.execute_consensus_addressed(&request)
        .await
        .expect("the addressed consensus runs on the caller's credentials");

    for (name, counter) in [("A", &a), ("B", &b), ("S", &s), ("J", &j)] {
        assert_eq!(
            seen_keys(counter),
            [Some(caller_key())],
            "leg {name} presented the caller's key"
        );
    }

    // Quorum spec: both judge legs (same router J) present it too.
    let (config, _spec_judge, _spec_quorum) = consensus_config();
    let gw = ab_gateway(config);
    let a = register_counting(&gw, A, Behavior::Serve).await;
    let b = register_counting(&gw, B, Behavior::Serve).await;
    let s = register_counting(&gw, "S", Behavior::Serve).await;
    let j = register_counting(&gw, "J", Behavior::Serve).await;

    let request = addressed_consensus_request("debate-q", &[A, B, "S", "J"]);
    gw.execute_consensus_addressed(&request)
        .await
        .expect("the quorum consensus runs on the caller's credentials");

    assert_eq!(seen_keys(&a), [Some(caller_key())], "debater A");
    assert_eq!(seen_keys(&b), [Some(caller_key())], "debater B");
    assert_eq!(seen_keys(&s), [Some(caller_key())], "synthesizer");
    assert_eq!(
        seen_keys(&j),
        [Some(caller_key()), Some(caller_key())],
        "both quorum judges presented the caller's key"
    );
}

#[tokio::test]
async fn a_caller_only_consensus_never_dispatches_a_leg_on_the_operator_key() {
    let (config, _spec_judge, _spec_quorum) = consensus_config();
    let gw = ab_gateway(config);
    let a = register_counting(&gw, A, Behavior::Serve).await;
    let b = register_counting(&gw, B, Behavior::Serve).await;
    let s = register_counting(&gw, "S", Behavior::Serve).await;
    let j = register_counting(&gw, "J", Behavior::Serve).await;

    let mut request = addressed_consensus_request("debate", &[A, B]);
    request.credential_policy = CredentialPolicy::CallerOnly;
    let err = gw.execute_consensus_addressed(&request).await.unwrap_err();

    // gh#241 S18: the synthesizer failure now aborts the workflow NAMING
    // the two paid debaters (it used to surface bare). The source is
    // still the fail-closed AllGated/ProvideCredential.
    match &err {
        GatewayError::WorkflowAborted {
            source,
            served_attributions,
        } => {
            assert!(
                all_gated_provide(source),
                "the synthesizer leg fails closed for want of a caller key: {source}"
            );
            assert_eq!(
                served_attributions.len(),
                2,
                "both paid debaters are named as served"
            );
        }
        other => panic!("expected WorkflowAborted naming the debaters, got {other:?}"),
    }
    assert_eq!(calls(&a), 1, "the debate ran on caller keys");
    assert_eq!(calls(&b), 1);
    assert_eq!(calls(&s), 0, "the synthesizer never dispatched");
    assert_eq!(calls(&j), 0, "the judge never dispatched");
}

#[tokio::test]
async fn consensus_legs_are_attributed_to_the_caller_credential() {
    let store = Arc::new(RecordingStore::default());
    let (config, _spec_judge, _spec_quorum) = consensus_config();
    let gw = ab_gateway(config).with_store(store.clone());
    register_counting(&gw, A, Behavior::Serve).await;
    register_counting(&gw, B, Behavior::Serve).await;
    register_counting(&gw, "S", Behavior::Serve).await;
    register_counting(&gw, "J", Behavior::Serve).await;

    let request = addressed_consensus_request("debate", &[A, B, "S", "J"]);
    gw.execute_consensus_addressed(&request)
        .await
        .expect("the addressed consensus runs");

    for router in [A, B, "S", "J"] {
        let rows = store.calls_for(router);
        assert!(!rows.is_empty(), "a ledger row exists for leg {router}");
        assert!(
            rows.iter()
                .all(|r| r.credential_source
                    == Some(crate::types::credential::CredentialSource::Caller)),
            "every row for {router} names the caller credential: {rows:?}"
        );
    }
}

#[tokio::test]
async fn execute_consensus_without_a_caller_behaves_as_before() {
    let (config, spec_judge, _spec_quorum) = consensus_config();
    let gw = ab_gateway(config);
    let a = register_counting(&gw, A, Behavior::Serve).await;
    let s = register_counting(&gw, "S", Behavior::Serve).await;
    let j = register_counting(&gw, "J", Behavior::Serve).await;

    gw.execute_consensus(&spec_judge, "hi")
        .await
        .expect("the unaddressed consensus runs on operator keys");

    assert_eq!(
        seen_keys(&a),
        [Some(operator_key())],
        "debater on the operator key"
    );
    assert_eq!(
        seen_keys(&s),
        [Some(operator_key())],
        "synthesizer on the operator key"
    );
    assert_eq!(
        seen_keys(&j),
        [Some(operator_key())],
        "judge on the operator key"
    );
}

#[tokio::test]
async fn a_panel_presents_the_callers_credentials_in_every_slot() {
    let mut config = ab_chain_config(vec![]);
    for r in [A, B] {
        config.routers.get_mut(r).unwrap().api_key = Some(operator_key());
    }
    config.chains = HashMap::from([
        ("c-a".to_string(), one_model_chain("c-a", "a-model", A)),
        ("c-b".to_string(), one_model_chain("c-b", "b-model", B)),
    ]);
    let gw = ab_gateway(config);
    let a = register_counting(&gw, A, Behavior::Serve).await;
    let b = register_counting(&gw, B, Behavior::Serve).await;

    let panel = PanelConfig {
        id: "p".to_string(),
        capability: Capability::TextChat,
        distinct_by: DistinctBy::Family,
        strict: false,
        slots: vec![
            PanelSlot {
                chain: "c-a".to_string(),
                label: Some("a-slot".to_string()),
                system_prompt: None,
            },
            PanelSlot {
                chain: "c-b".to_string(),
                label: Some("b-slot".to_string()),
                system_prompt: None,
            },
        ],
    };

    let resp = gw
        .execute_panel(&caller_only_with_keys(&[A, B]), &panel)
        .await
        .expect("both slots serve");

    assert!(
        resp.slots.iter().all(|s| s.result.is_ok()),
        "both slots ok: {:?}",
        resp.slots
    );
    assert_eq!(
        seen_keys(&a),
        [Some(caller_key())],
        "slot A presented the caller's key"
    );
    assert_eq!(
        seen_keys(&b),
        [Some(caller_key())],
        "slot B presented the caller's key"
    );
}
