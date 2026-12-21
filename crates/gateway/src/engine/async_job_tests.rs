//! What a caller of `execute` gets when an async-job adapter is refused
//! (gh#240 S0), through a real `ReplicateAdapter` against a mock provider.
//!
//! The adapter's own tests pin which `GatewayError` a status maps to. `execute`
//! never returns that error: it classifies it, lets the health recorders see it
//! and ends the walk in `AllGated` or `AllAttemptsFailed`. These tests pin that
//! end, with the lock and the circuit-breaker vote it leaves behind, on the
//! submit and on the poll.
//!
//! The doubles and builders come from `super::tests`; see `reservation_tests.rs`.

use super::tests::{gw_from, register_noop};
use super::*;
use crate::circuit_breaker::BreakerState;
use crate::gates::lockout::LockReason;
use crate::types::config::{ChainEntry, ModelConfig, RouterConfig};
use crate::types::error::HumanAction;
use crate::types::request::Payload;
use crate::types::wire::WireError;
use cloud_providers::replicate::ReplicateAdapter;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CHAIN: &str = "image_chain";
const MODEL: &str = "image-model";
/// The lockout and breaker key of the one replicate candidate.
const ENDPOINT: &str = "replicate:image-model";
const PREDICTION: &str = "pred-1";
/// What the mocked 429 puts in `Retry-After`. Longer than [`BUDGET_MS`], so a
/// throttled poll that carries it is returned and not waited out.
const RETRY_AFTER_SECS: u64 = 7;
/// The replicate router's `timeout_ms`: the longest the adapter waits for a job.
const BUDGET_MS: u64 = 5000;

/// The request of a job the adapter makes: the submit that starts it, or the
/// poll that follows an accepted submit.
#[derive(Clone, Copy, Debug)]
enum Leg {
    Submit,
    Poll,
}

/// What the provider answers for `status`, with a `Retry-After` on a 429.
fn refusal(status: u16) -> ResponseTemplate {
    let response = ResponseTemplate::new(status).set_body_string(format!("answered {status}"));
    if status == 429 {
        response.insert_header("retry-after", RETRY_AFTER_SECS.to_string())
    } else {
        response
    }
}

fn accepted() -> ResponseTemplate {
    ResponseTemplate::new(201)
        .set_body_json(serde_json::json!({"id": PREDICTION, "status": "starting"}))
}

fn succeeded() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "id": PREDICTION,
        "status": "succeeded",
        "output": ["https://replicate.delivery/image.png"],
    }))
}

/// A provider that answers `status` on `leg`. On [`Leg::Poll`] the submit before it
/// is accepted, exactly once.
async fn provider_refusing(leg: Leg, status: u16) -> MockServer {
    let server = MockServer::start().await;
    match leg {
        Leg::Submit => {
            Mock::given(method("POST"))
                .and(path("/predictions"))
                .respond_with(refusal(status))
                .mount(&server)
                .await;
        }
        Leg::Poll => {
            Mock::given(method("POST"))
                .and(path("/predictions"))
                .respond_with(accepted())
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path(format!("/predictions/{PREDICTION}")))
                .respond_with(refusal(status))
                .mount(&server)
                .await;
        }
    }
    server
}

fn image_model(provider: &str) -> ModelConfig {
    ModelConfig {
        id: MODEL.to_string(),
        api_model_id: None,
        provider: provider.to_string(),
        family: None,
        capabilities: vec![Capability::ImageGenerate],
        context_window: 4096,
        max_output_tokens: 1024,
        pricing: None,
        catalog: None,
        supports_structured_output: false,
        supports_tool_calling: false,
        supports_vision: false,
    }
}

fn entry(router: &str, priority: u8) -> ChainEntry {
    ChainEntry {
        model: MODEL.to_string(),
        router: Some(router.to_string()),
        api_model_id: None,
        priority,
        plane: Default::default(),
    }
}

/// Whether the image chain has a second router behind the replicate one.
#[derive(Clone, Copy, PartialEq)]
enum Chain {
    ReplicateOnly,
    ThenNoop,
}

/// A gateway whose image chain tries a real `ReplicateAdapter` at `provider_url`
/// and then, for [`Chain::ThenNoop`], the noop adapter on a router of its own. The
/// chain has no fallback triggers, so every fallover seen here is one the error's
/// own class forced. Polls are 20ms apart.
async fn gateway(provider_url: &str, chain: Chain) -> Gateway {
    let mut routers = HashMap::from([(
        "replicate".to_string(),
        RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: provider_url.to_string(),
            api_key_env: None,
            api_key: Some("operator-key".to_string()),
            bearer_token: None,
            enabled: true,
            timeout_ms: Some(BUDGET_MS),
            headers: HashMap::from([("x-poll-interval-ms".to_string(), "20".to_string())]),
        },
    )]);
    let mut entries = vec![entry("replicate", 1)];
    if chain == Chain::ThenNoop {
        routers.insert(
            "noop".to_string(),
            RouterConfig {
                adapter: None,
                plane: Default::default(),
                url: "http://localhost".to_string(),
                api_key_env: None,
                api_key: None,
                bearer_token: None,
                enabled: true,
                timeout_ms: None,
                headers: HashMap::new(),
            },
        );
        entries.push(entry("noop", 2));
    }
    let gw = gw_from(GatewayConfig {
        routers,
        models: HashMap::from([(MODEL.to_string(), image_model("replicate"))]),
        chains: HashMap::from([(
            CHAIN.to_string(),
            FallbackChainConfig {
                id: CHAIN.to_string(),
                capability: Capability::ImageGenerate,
                models: entries,
                fallback_triggers: vec![],
            },
        )]),
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    });
    gw.adapters
        .register(Arc::new(
            ReplicateAdapter::new().expect("a replicate adapter"),
        ))
        .await;
    register_noop(&gw).await;
    gw
}

fn image_request() -> InferenceRequest {
    InferenceRequest {
        capability: Capability::ImageGenerate,
        model: None,
        router: None,
        chain: Some(CHAIN.to_string()),
        payload: Payload::ImageGenerate {
            prompt: "a lighthouse".to_string(),
            size: None,
            quality: None,
            style: None,
            n: 1,
        },
        budget: None,
        auth: None,
        panel: None,
        consensus: None,
        allow_fallback: true,
        credentials: Default::default(),
        credential_policy: Default::default(),
        routing: None,
        correlation_id: None,
        timeout_ms: None,
        session_id: None,
        project_id: None,
    }
}

/// How many failures the replicate endpoint's breaker has counted.
fn breaker_votes(gw: &Gateway) -> usize {
    match gw.circuit_breaker.get_state(ENDPOINT) {
        BreakerState::Closed { failure_count } => failure_count,
        other => panic!("one refusal cannot open a breaker, got {other:?}"),
    }
}

/// What is wrong with how a request ended after its only candidate answered
/// `status`, or nothing when it ended as that status should.
fn mismatches(status: u16, err: &GatewayError, gw: &Gateway) -> Vec<String> {
    let lock = gw.model_lockout.get(ENDPOINT);
    let locked = lock.map(|entry| (entry.reason, entry.until.is_some()));
    let votes = breaker_votes(gw);
    let code = WireError::from_gateway(err).code;
    let mut wrong = Vec::new();
    let mut check = |as_expected: bool, what: String| {
        if !as_expected {
            wrong.push(what);
        }
    };

    match status {
        // Not a limit: the walk's verdict is unchanged, and a 4xx is the caller's
        // fault to the breaker.
        400 => {
            check(
                matches!(
                    err,
                    GatewayError::AllAttemptsFailed {
                        retryable: true,
                        ..
                    }
                ),
                format!("expected AllAttemptsFailed {{ retryable: true }}, got {err:?}"),
            );
            check(
                locked.is_none(),
                format!("expected no lock, got {locked:?}"),
            );
            check(votes == 0, format!("expected no breaker vote, got {votes}"));
        }
        401 => {
            check(
                matches!(
                    err,
                    GatewayError::AllGated {
                        resume_after: None,
                        human_action: Some(HumanAction::RotateCredential),
                        ..
                    }
                ),
                format!("expected AllGated asking for a rotated credential, got {err:?}"),
            );
            check(
                locked == Some((LockReason::Auth, false)),
                format!("expected a terminal Auth lock, got {locked:?}"),
            );
            check(
                votes == 1,
                format!("expected one breaker vote, got {votes}"),
            );
        }
        402 => {
            check(
                matches!(
                    err,
                    GatewayError::AllGated {
                        resume_after: None,
                        human_action: Some(HumanAction::TopUpCredits),
                        ..
                    }
                ),
                format!("expected AllGated asking for a top-up, got {err:?}"),
            );
            check(
                locked == Some((LockReason::CreditsExhausted, false)),
                format!("expected a terminal CreditsExhausted lock, got {locked:?}"),
            );
            check(votes == 0, format!("expected no breaker vote, got {votes}"));
        }
        429 => {
            let resume_in = match err {
                GatewayError::AllGated {
                    resume_after: Some(at),
                    human_action: None,
                    ..
                } => Some((*at - Utc::now()).num_milliseconds()),
                _ => None,
            };
            let retry_after_ms = (RETRY_AFTER_SECS * 1000) as i64;
            check(
                resume_in.is_some_and(|ms| (retry_after_ms - 2000..=retry_after_ms).contains(&ms)),
                format!(
                    "expected AllGated resuming {RETRY_AFTER_SECS}s after the refusal, got \
                     {err:?} (resuming in {resume_in:?} ms)"
                ),
            );
            check(
                !err.is_retryable(),
                "expected is_retryable() to be false: the caller reads resume_after".to_string(),
            );
            check(
                locked == Some((LockReason::RateLimit, true)),
                format!("expected a timed RateLimit lock, got {locked:?}"),
            );
            check(
                votes == 1,
                format!("expected one breaker vote, got {votes}"),
            );
        }
        other => panic!("no expectation for status {other}"),
    }
    if matches!(status, 401 | 402 | 429) {
        check(
            code == "all_gated",
            format!("expected wire code all_gated, got {code}"),
        );
    }
    wrong
}

#[tokio::test]
async fn a_refused_async_job_ends_the_request_as_its_status_says() {
    let mut wrong = Vec::new();
    for leg in [Leg::Submit, Leg::Poll] {
        for status in [400, 401, 402, 429] {
            let provider = provider_refusing(leg, status).await;
            let gw = gateway(&provider.uri(), Chain::ReplicateOnly).await;

            let err = match gw.execute(&image_request()).await {
                Ok(_) => {
                    panic!("{leg:?} {status}: the provider refused, yet the request was served")
                }
                Err(err) => err,
            };

            for mismatch in mismatches(status, &err, &gw) {
                wrong.push(format!("{leg:?} {status}: {mismatch}"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} expectation(s) not met:\n{}",
        wrong.len(),
        wrong.join("\n"),
    );
}

#[tokio::test]
async fn a_poll_refused_with_401_gives_the_job_up_and_the_next_router_runs_it_again() {
    // The provider accepted the job (one submit, asserted when the mock drops) and
    // then rejected the key on the status check. The job is not cancelled there, and
    // the walk moves to the other router although the chain has no fallback trigger.
    let provider = provider_refusing(Leg::Poll, 401).await;
    let gw = gateway(&provider.uri(), Chain::ThenNoop).await;

    let response = gw
        .execute(&image_request())
        .await
        .expect("the other router serves the request");

    let walked: Vec<(&str, AttemptStatus)> = response
        .attempts
        .iter()
        .map(|attempt| (attempt.adapter.as_str(), attempt.status.clone()))
        .collect();
    assert_eq!(
        walked,
        vec![
            ("replicate", AttemptStatus::Failed),
            ("noop", AttemptStatus::Success),
        ],
    );
    assert_eq!(
        gw.model_lockout.get(ENDPOINT).map(|entry| entry.reason),
        Some(LockReason::Auth),
        "the rejected key locks the endpoint until it is fixed"
    );
}

#[tokio::test]
async fn a_throttled_poll_is_waited_out_and_no_other_candidate_is_asked() {
    // A 429 on the status check with a wait that fits the budget: the job is still
    // running at the provider. Returning the RateLimit would lock the endpoint and
    // hand the request to the next candidate, which would start a second job.
    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/predictions"))
        .respond_with(accepted())
        .expect(1)
        .mount(&provider)
        .await;
    // Mounted first, so it answers first; spent after one request.
    Mock::given(method("GET"))
        .and(path(format!("/predictions/{PREDICTION}")))
        .respond_with(ResponseTemplate::new(429).set_body_string("slow down"))
        .up_to_n_times(1)
        .expect(1)
        .mount(&provider)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/predictions/{PREDICTION}")))
        .respond_with(succeeded())
        .mount(&provider)
        .await;
    let gw = gateway(&provider.uri(), Chain::ThenNoop).await;

    let response = gw
        .execute(&image_request())
        .await
        .expect("the throttled job completes");

    let walked: Vec<&str> = response
        .attempts
        .iter()
        .map(|attempt| attempt.adapter.as_str())
        .collect();
    assert_eq!(walked, vec!["replicate"], "no second candidate was tried");
    let urls: Vec<Option<&str>> = response
        .images
        .iter()
        .flatten()
        .map(|image| image.url.as_deref())
        .collect();
    assert_eq!(urls, vec![Some("https://replicate.delivery/image.png")]);
    assert!(
        gw.model_lockout.get(ENDPOINT).is_none(),
        "a throttle that was waited out locks nothing"
    );
    assert_eq!(breaker_votes(&gw), 0, "and counts against no breaker");
}
