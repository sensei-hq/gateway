//! SP-DEC-1 T3 — the decision capability through the real engine: selection,
//! the up-front validation hard stop, fallback, the context-window gate, the
//! boundary translation, and the streaming refusal.

use super::*;
use crate::circuit_breaker::CircuitBreakerConfig;
use crate::types::config::{
    ChainEntry, FallbackChainConfig, FallbackTrigger, ModelConfig, RouterConfig,
};
use crate::types::decision::{DecisionAnswer, DecisionQuestion, DecisionQuestions};
use crate::types::io::{DecisionRequest, DecisionResponse};
use crate::types::request::{CandidateRef, Payload, Ranking, RankingSource, RoutingPreferences};
use crate::types::trace::{AttemptStatus, RoutingDecision, TraceStatus};
use async_trait::async_trait;
use serde_json::json;
use std::sync::Mutex;

/// A decision adapter that records every request it receives and answers
/// with either a fixed error or a one-question noul answer.
struct Decider {
    id: String,
    fail_with_status: Option<u16>,
    /// The first `reject_first` calls return `GatewayError::InputRejected`
    /// (SP-DEC-3 D5); later calls behave as `fail_with_status` says.
    reject_first: usize,
    seen: Mutex<Vec<DecisionRequest>>,
}

impl Decider {
    fn ok(id: &str) -> Arc<Self> {
        Arc::new(Self {
            id: id.into(),
            fail_with_status: None,
            reject_first: 0,
            seen: Mutex::new(Vec::new()),
        })
    }
    fn failing(id: &str, status: u16) -> Arc<Self> {
        Arc::new(Self {
            id: id.into(),
            fail_with_status: Some(status),
            reject_first: 0,
            seen: Mutex::new(Vec::new()),
        })
    }
    /// Refuses the input of its first `n` calls (`InputRejected`), then answers.
    fn rejecting_first(id: &str, n: usize) -> Arc<Self> {
        Arc::new(Self {
            id: id.into(),
            fail_with_status: None,
            reject_first: n,
            seen: Mutex::new(Vec::new()),
        })
    }
    fn calls(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

impl crate::adapters::Model for Decider {
    fn id(&self) -> &str {
        &self.id
    }
}

#[async_trait]
impl crate::adapters::DecisionModel for Decider {
    async fn decide(
        &self,
        _cfg: &RouterConfig,
        req: &DecisionRequest,
    ) -> Result<DecisionResponse, GatewayError> {
        let call = {
            let mut seen = self.seen.lock().unwrap();
            seen.push(req.clone());
            seen.len()
        };
        if call <= self.reject_first {
            return Err(GatewayError::InputRejected {
                usage: None,
                adapter: self.id.clone(),
                message: "this host ignores images".into(),
            });
        }
        if let Some(status) = self.fail_with_status {
            return Err(GatewayError::ProviderError {
                adapter: self.id.clone(),
                message: "model is not supported by System One".into(),
                status: Some(status),
            });
        }
        let mut answers = crate::types::decision::DecisionAnswers::new();
        answers.insert("refund".to_string(), DecisionAnswer::Noul { noul: 0.75 });
        Ok(DecisionResponse {
            answers,
            usage: Some(TokenUsage {
                input_tokens: 174,
                output_tokens: 1,
                total_tokens: 175,
                cached_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            }),
            model: req.model.clone(),
            degraded: false,
        })
    }
}

fn router() -> RouterConfig {
    RouterConfig {
        adapter: None,
        plane: Default::default(),
        url: "http://localhost".into(),
        api_key_env: None,
        api_key: None,
        bearer_token: None,
        enabled: true,
        timeout_ms: None,
        headers: HashMap::new(),
    }
}

fn model(id: &str, router: &str, api_model_id: &str, window: u32) -> ModelConfig {
    ModelConfig {
        id: id.into(),
        api_model_id: Some(api_model_id.into()),
        provider: router.into(),
        family: None,
        capabilities: vec![Capability::Decision],
        context_window: window,
        max_output_tokens: 1,
        pricing: None,
        catalog: None,
        supports_structured_output: true,
        supports_tool_calling: true,
        supports_vision: true,
    }
}

/// Two decision candidates — `primary` (priority 1) then `backup` — on
/// distinct routers, in one `Decision` chain.
fn gateway_with(primary_window: u32) -> Gateway {
    let routers = HashMap::from([
        ("ollama".to_string(), router()),
        ("openrouter".to_string(), router()),
    ]);
    let models = HashMap::from([
        (
            "nimble".to_string(),
            model("nimble", "ollama", "nimble:9b", primary_window),
        ),
        (
            "jev".to_string(),
            model("jev", "openrouter", "typesafe/jev-1.13", 65_536),
        ),
    ]);
    let chain = FallbackChainConfig {
        id: "decide".into(),
        capability: Capability::Decision,
        models: vec![
            ChainEntry {
                model: "nimble".into(),
                router: Some("ollama".into()),
                api_model_id: None,
                priority: 1,
                plane: Default::default(),
            },
            ChainEntry {
                model: "jev".into(),
                router: Some("openrouter".into()),
                api_model_id: None,
                priority: 2,
                plane: Default::default(),
            },
        ],
        fallback_triggers: vec![FallbackTrigger::ProviderError],
    };
    let config = GatewayConfig {
        routers,
        models,
        chains: HashMap::from([("decide".to_string(), chain)]),
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    Gateway::new(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
}

fn questions() -> DecisionQuestions {
    DecisionQuestions::from([(
        "refund".to_string(),
        DecisionQuestion::Noul {
            instructions: json!("Is the customer requesting a refund?"),
            criteria: None,
        },
    )])
}

fn decision_request(state: serde_json::Value, questions: DecisionQuestions) -> InferenceRequest {
    InferenceRequest {
        capability: Capability::Decision,
        model: None,
        router: None,
        chain: None,
        payload: Payload::Decision {
            state,
            questions,
            images: vec!["aGVsbG8=".into()],
            keep_alive: Some(json!("5m")),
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

#[tokio::test]
async fn a_decision_request_reaches_the_decision_adapter_and_returns_its_answers() {
    let gw = gateway_with(8192);
    let ollama = Decider::ok("ollama");
    gw.adapters.register_decision(ollama.clone()).await;

    let resp = gw
        .execute(&decision_request(
            json!({"ticket": "charged twice"}),
            questions(),
        ))
        .await
        .expect("decision call succeeds");

    assert!(resp.success);
    let answers = resp.decisions.expect("decisions populated");
    assert_eq!(answers["refund"], DecisionAnswer::Noul { noul: 0.75 });
    assert_eq!(resp.usage.map(|u| u.input_tokens), Some(174));
    assert!(resp.content.is_none() && resp.embeddings.is_none());

    // Every payload field crossed the boundary, and the candidate's
    // api_model_id — not the catalog id — is what the adapter was asked for.
    let seen = ollama.seen.lock().unwrap();
    let req = &seen[0];
    assert_eq!(req.model.as_deref(), Some("nimble:9b"));
    assert_eq!(req.state, json!({"ticket": "charged twice"}));
    assert_eq!(req.questions, questions());
    assert_eq!(req.images, vec!["aGVsbG8=".to_string()]);
    assert_eq!(req.keep_alive, Some(json!("5m")));
}

#[tokio::test]
async fn a_malformed_decision_request_is_rejected_before_any_candidate_is_tried() {
    let gw = gateway_with(8192);
    let ollama = Decider::ok("ollama");
    let openrouter = Decider::ok("openrouter");
    gw.adapters.register_decision(ollama.clone()).await;
    gw.adapters.register_decision(openrouter.clone()).await;

    let err = gw
        .execute(&decision_request(
            json!("a ticket"),
            DecisionQuestions::new(),
        ))
        .await
        .expect_err("no questions is invalid");

    assert!(
        matches!(&err, GatewayError::InvalidRequest { message } if message.contains("1–64")),
        "got {err:?}"
    );
    assert_eq!(
        ollama.calls() + openrouter.calls(),
        0,
        "no candidate dispatched"
    );
}

#[tokio::test]
async fn a_provider_rejection_falls_back_to_the_next_decision_router() {
    let gw = gateway_with(8192);
    let ollama = Decider::failing("ollama", 400);
    let openrouter = Decider::ok("openrouter");
    gw.adapters.register_decision(ollama.clone()).await;
    gw.adapters.register_decision(openrouter.clone()).await;

    let resp = gw
        .execute(&decision_request(json!("a ticket"), questions()))
        .await
        .expect("falls back to openrouter");

    assert_eq!((ollama.calls(), openrouter.calls()), (1, 1));
    assert_eq!(
        openrouter.seen.lock().unwrap()[0].model.as_deref(),
        Some("typesafe/jev-1.13")
    );
    assert!(resp.decisions.is_some());
}

#[tokio::test]
async fn a_state_too_large_for_a_short_context_model_skips_it_without_dispatch() {
    // Tev1-class models have ~2K-token windows; the gate must route around
    // them rather than let the provider fail (gh#72 "short-context constraint").
    // No images: an image alone (MAX_TOKENS_PER_ATTACHMENT) would overflow the
    // window and gate the candidate whether or not the state is counted.
    let text_only = |state: serde_json::Value| {
        let mut req = decision_request(state, questions());
        if let Payload::Decision { images, .. } = &mut req.payload {
            images.clear();
        }
        req
    };

    // Control: a small state fits the same 1024-token window and IS dispatched,
    // so the gate is judging the state, not refusing this candidate outright.
    let gw = gateway_with(1024);
    let ollama = Decider::ok("ollama");
    let openrouter = Decider::ok("openrouter");
    gw.adapters.register_decision(ollama.clone()).await;
    gw.adapters.register_decision(openrouter.clone()).await;
    gw.execute(&text_only(json!("a short ticket")))
        .await
        .expect("small state served by the primary");
    assert_eq!((ollama.calls(), openrouter.calls()), (1, 0));

    // A 20000-char state (~2500 cl100k tokens) cannot fit: skipped without
    // dispatch. (A run of one byte merges ~8 per token.)
    gw.execute(&text_only(json!("x".repeat(20_000))))
        .await
        .expect("served by the large-window candidate");
    assert_eq!(ollama.calls(), 1, "the 1024-token candidate was gated out");
    assert_eq!(openrouter.calls(), 1);
}

#[tokio::test]
async fn the_noop_adapter_answers_decision_as_degraded_not_success() {
    let gw = gateway_with(8192);
    use crate::adapters::RegisterInto;
    let noop = Arc::new(crate::adapters::noop::NoopAdapter);
    // Register noop under the chain's primary router id via the decision map.
    struct Renamed(Arc<crate::adapters::noop::NoopAdapter>);
    impl crate::adapters::Model for Renamed {
        fn id(&self) -> &str {
            "ollama"
        }
    }
    #[async_trait]
    impl crate::adapters::DecisionModel for Renamed {
        async fn decide(
            &self,
            c: &RouterConfig,
            r: &DecisionRequest,
        ) -> Result<DecisionResponse, GatewayError> {
            self.0.decide(c, r).await
        }
    }
    noop.clone().register_into(&gw.adapters).await;
    gw.adapters.register_decision(Arc::new(Renamed(noop))).await;

    let resp = gw
        .execute(&decision_request(json!("a ticket"), questions()))
        .await
        .expect("noop answers");
    assert!(!resp.success, "a degraded decision reply is not a success");
}

#[tokio::test]
async fn streaming_a_decision_is_refused_up_front() {
    let gw = gateway_with(8192);
    gw.adapters.register_decision(Decider::ok("ollama")).await;
    match gw
        .execute_stream(&decision_request(json!("a ticket"), questions()))
        .await
    {
        Err(GatewayError::Unsupported { what, .. }) => assert!(what.contains("streaming")),
        Err(other) => panic!("expected Unsupported, got {other}"),
        Ok(_) => panic!("a decision call must not stream"),
    }
}

#[test]
fn decision_estimates_count_state_every_question_and_each_image() {
    use super::util::{MAX_TOKENS_PER_ATTACHMENT, estimate_input_tokens};
    let payload = |state: &str, qs: DecisionQuestions, images: usize| Payload::Decision {
        state: json!(state),
        questions: qs,
        images: vec!["aGVsbG8=".to_string(); images],
        keep_alive: None,
    };
    let one = questions();
    let mut two = questions();
    two.insert(
        "urgency".into(),
        DecisionQuestion::Score {
            instructions: json!("How urgently does this need a response?"),
            criteria: vec!["Routine".into(), "Soon".into(), "Immediate".into()],
        },
    );
    let state = "y".repeat(300);

    let base = estimate_input_tokens_pessimistic(&payload(&state, one.clone(), 0));
    assert!(
        base >= 100,
        "a 300-char state is at least 100 tokens: {base}"
    );
    // Every question is in the prompt (Tev1 scores each with the whole set).
    let with_two = estimate_input_tokens_pessimistic(&payload(&state, two, 0));
    assert!(with_two > base, "{with_two} should exceed {base}");
    // Images are priced like chat attachments, after the divide.
    assert_eq!(
        estimate_input_tokens_pessimistic(&payload(&state, one.clone(), 2)),
        base + 2 * MAX_TOKENS_PER_ATTACHMENT
    );
    // Criteria text is in the prompt too, for every question type: the same
    // question with 900 more characters of criteria must estimate higher.
    let long = "z".repeat(900);
    let variants = |crit: &str| {
        [
            DecisionQuestion::Choice {
                instructions: json!("which?"),
                criteria: [
                    ("a".to_string(), Some(crit.to_string())),
                    ("b".into(), None),
                ]
                .into_iter()
                .collect(),
            },
            DecisionQuestion::Noul {
                instructions: json!("y?"),
                criteria: Some(crate::types::decision::NoulCriteria {
                    r#false: Some(crit.to_string()),
                    r#true: None,
                }),
            },
            DecisionQuestion::Score {
                instructions: json!("how?"),
                criteria: vec![crit.to_string(), "high".into()],
            },
        ]
    };
    for (short_q, long_q) in variants("s").into_iter().zip(variants(&long)) {
        let est = |q: DecisionQuestion| {
            estimate_input_tokens_pessimistic(&payload(
                "state",
                DecisionQuestions::from([("q".to_string(), q)]),
                0,
            ))
        };
        let (s, l) = (est(short_q.clone()), est(long_q));
        assert!(
            l >= s + 299,
            "criteria must count for {short_q:?}: {s} vs {l}"
        );
    }
    // The cost estimate is non-zero too (it prices input tokens).
    assert!(estimate_input_tokens(&payload(&state, one, 0)) >= 75);
}

/// Live oracle (Ollama 0.35.0 + nimble, 2026-10-03): state `"x"`, N noul
/// questions `"q1".."qN"` each `"ok?"`. Ollama wraps every question in a
/// prompt holding the WHOLE set — 104 + 38·N tokens per prompt — and bills one
/// prompt per question. Measured `input_tokens`: N=1 → 142, N=8 → 3264,
/// N=64 → 165879.
fn tiny_questions(n: usize) -> Payload {
    Payload::Decision {
        state: json!("x"),
        questions: (1..=n)
            .map(|i| {
                (
                    format!("q{i}"),
                    DecisionQuestion::Noul {
                        instructions: json!("ok?"),
                        criteria: None,
                    },
                )
            })
            .collect(),
        images: vec![],
        keep_alive: None,
    }
}

#[test]
fn the_window_estimate_covers_the_prompt_ollama_actually_builds() {
    // Per-prompt size = billed / N: the window must hold one whole prompt.
    for (n, per_prompt) in [(1usize, 142u32), (8, 3264 / 8), (64, 165_879 / 64)] {
        let est = estimate_input_tokens_pessimistic(&tiny_questions(n));
        assert!(
            est >= per_prompt,
            "N={n}: window estimate {est} < measured per-prompt {per_prompt}"
        );
    }
}

#[test]
fn the_cost_estimate_covers_what_a_decision_call_bills() {
    use super::util::estimate_input_tokens;
    for (n, billed) in [(1usize, 142u32), (8, 3264), (64, 165_879)] {
        let est = estimate_input_tokens(&tiny_questions(n));
        assert!(
            est >= billed,
            "N={n}: cost estimate {est} < billed {billed}"
        );
    }
}

// ── SP-DEC-3 D5 / AC8: `InputRejected` is a skip, not a fault ──────────────

/// A `Decision` chain over `entries` (`(model, router)`, in priority order),
/// each model on its own router, with the given triggers and breaker.
fn gateway_chain(
    entries: &[(&str, &str)],
    fallback_triggers: Vec<FallbackTrigger>,
    breaker: CircuitBreakerManager,
) -> Gateway {
    let routers = entries
        .iter()
        .map(|(_, r)| (r.to_string(), router()))
        .collect();
    let models = entries
        .iter()
        .map(|(m, r)| (m.to_string(), model(m, r, &format!("{m}-api"), 65_536)))
        .collect();
    let chain = FallbackChainConfig {
        id: "decide".into(),
        capability: Capability::Decision,
        models: entries
            .iter()
            .enumerate()
            .map(|(i, (m, r))| ChainEntry {
                model: m.to_string(),
                router: Some(r.to_string()),
                api_model_id: None,
                priority: i as u8 + 1,
                plane: Default::default(),
            })
            .collect(),
        fallback_triggers,
    };
    let config = GatewayConfig {
        routers,
        models,
        chains: HashMap::from([("decide".to_string(), chain)]),
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    Gateway::new(config, AdapterRegistry::new(), breaker)
}

/// AC8 breaker neutrality: with a breaker that opens on ONE failure, an input
/// rejection must not count as that failure — the next request to the same
/// single-candidate chain is still dispatched, and served.
#[tokio::test]
async fn an_input_rejection_does_not_open_the_breaker() {
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig {
        threshold: 1,
        ..Default::default()
    });
    let gw = gateway_chain(&[("rejecting", "rejecting-router")], vec![], cb.clone());
    let rejecting = Decider::rejecting_first("rejecting-router", 1);
    gw.adapters.register_decision(rejecting.clone()).await;
    let req = decision_request(json!("a ticket"), questions());

    let first = gw.execute(&req).await;
    assert!(
        first.is_err(),
        "the first call is input-rejected: {first:?}"
    );
    // Not the breaker alone: NO recorder may hear it. The performance recorder
    // would otherwise log a failed verdict and drag the endpoint's
    // `success_rate` — and the default strategy's weighting — down.
    assert!(
        gw.performance_stats("rejecting-router:rejecting").is_none(),
        "an input rejection must record no performance sample: {:?}",
        gw.performance_stats("rejecting-router:rejecting")
    );

    let second = gw.execute(&req).await;
    assert_eq!(
        rejecting.calls(),
        2,
        "the second call must be DISPATCHED, not skipped as breaker-open \
         (breaker state: {}, second: {second:?})",
        cb.get_state("rejecting-router:rejecting").name()
    );
    let resp = second.expect("the second call is served");
    assert!(resp.decisions.is_some());
}

/// AC8 fallback: an input rejection falls back even when the chain names no
/// fallback trigger at all — an ineligible candidate is a skip.
#[tokio::test]
async fn an_input_rejection_falls_back_with_an_empty_trigger_set() {
    let gw = gateway_chain(
        &[("rejecting", "rejecting-router"), ("ok", "ok-router")],
        vec![],
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    let rejecting = Decider::rejecting_first("rejecting-router", usize::MAX);
    let ok = Decider::ok("ok-router");
    gw.adapters.register_decision(rejecting.clone()).await;
    gw.adapters.register_decision(ok.clone()).await;

    let resp = gw
        .execute(&decision_request(json!("a ticket"), questions()))
        .await
        .expect("served by ok-router");

    assert_eq!((rejecting.calls(), ok.calls()), (1, 1));
    let adapters: Vec<&str> = resp.attempts.iter().map(|a| a.adapter.as_str()).collect();
    assert_eq!(adapters, ["rejecting-router", "ok-router"]);
    assert!(resp.attempts[0].fallback_triggered);
}

/// AC8 exhaustion: a chain exhausted only by input rejections is a terminal,
/// NON-retryable `AllAttemptsFailed` — waiting will not change the input, so it
/// is neither retryable nor `AllGated`.
#[tokio::test]
async fn an_exhaustion_of_input_rejections_is_not_retryable_and_not_all_gated() {
    let gw = gateway_chain(
        &[("rejecting", "rejecting-router")],
        vec![FallbackTrigger::ProviderError],
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    gw.adapters
        .register_decision(Decider::rejecting_first("rejecting-router", usize::MAX))
        .await;

    let err = gw
        .execute(&decision_request(json!("a ticket"), questions()))
        .await
        .expect_err("the only candidate rejects the input");

    match err {
        GatewayError::AllAttemptsFailed {
            retryable,
            attempts,
            ..
        } => {
            assert_eq!(attempts, 1);
            assert!(!retryable, "an input rejection must not be retryable");
        }
        other => panic!("expected AllAttemptsFailed {{ retryable: false }}, got {other:?}"),
    }
}

/// AC8, neutral to all-gated: beside a GENUINE gate (a breaker-open candidate),
/// an input rejection does not veto `AllGated` — the exhaustion pauses on that
/// gate. Waiting does fix this chain: after `resume_after` the walk passes the
/// cheap, health-neutral rejection and the recovered candidate serves the
/// request. The same neutrality an over-window skip has (`OverContextWindow`).
#[tokio::test]
async fn an_input_rejection_beside_a_breaker_open_candidate_pauses_on_that_gate() {
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig {
        threshold: 1,
        ..Default::default()
    });
    // Open `gated-router:gated` before the request: selection skips it as
    // breaker-open — a timed gate in `skipped`.
    assert!(cb.can_execute("gated-router:gated"));
    cb.record_failure("gated-router:gated");
    let gw = gateway_chain(
        &[("rejecting", "rejecting-router"), ("gated", "gated-router")],
        vec![],
        cb,
    );
    let rejecting = Decider::rejecting_first("rejecting-router", usize::MAX);
    let gated = Decider::ok("gated-router");
    gw.adapters.register_decision(rejecting.clone()).await;
    gw.adapters.register_decision(gated.clone()).await;

    let err = gw
        .execute(&decision_request(json!("a ticket"), questions()))
        .await
        .expect_err("one candidate rejects the input, the other is breaker-open");

    assert_eq!((rejecting.calls(), gated.calls()), (1, 0));
    match err {
        GatewayError::AllGated {
            resume_after: Some(_),
            ..
        } => {}
        other => panic!("expected AllGated {{ resume_after: Some(_) }}, got {other:?}"),
    }
}

/// AC8, neutral to all-gated, the HOTL class: beside an auth-locked candidate
/// the exhaustion is a no-deadline `AllGated` naming the remedy — rotating the
/// credential fixes the chain, so it must pause for a human, not fail.
#[tokio::test]
async fn an_input_rejection_beside_an_auth_locked_candidate_pauses_for_a_human() {
    use crate::gates::lockout::LockReason;
    use crate::types::error::HumanAction;

    let gw = gateway_chain(
        &[
            ("rejecting", "rejecting-router"),
            ("locked", "locked-router"),
        ],
        vec![],
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    gw.apply_lockout("locked-router:locked", LockReason::Auth, None);
    let rejecting = Decider::rejecting_first("rejecting-router", usize::MAX);
    let locked = Decider::ok("locked-router");
    gw.adapters.register_decision(rejecting.clone()).await;
    gw.adapters.register_decision(locked.clone()).await;

    let err = gw
        .execute(&decision_request(json!("a ticket"), questions()))
        .await
        .expect_err("one candidate rejects the input, the other is auth-locked");

    assert_eq!((rejecting.calls(), locked.calls()), (1, 0));
    match err {
        GatewayError::AllGated {
            resume_after: None,
            human_action: Some(HumanAction::RotateCredential),
            ..
        } => {}
        other => panic!(
            "expected AllGated {{ resume_after: None, human_action: RotateCredential }}, \
             got {other:?}"
        ),
    }
}

/// AC8, beside a hard failure: a 500 may clear on its own, so an exhaustion of
/// `[input rejection, 500]` stays retryable — the rejection must not mask it.
#[tokio::test]
async fn an_input_rejection_beside_a_hard_failure_stays_retryable() {
    let gw = gateway_chain(
        &[
            ("rejecting", "rejecting-router"),
            ("failing", "failing-router"),
        ],
        vec![],
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    let rejecting = Decider::rejecting_first("rejecting-router", usize::MAX);
    let failing = Decider::failing("failing-router", 500);
    gw.adapters.register_decision(rejecting.clone()).await;
    gw.adapters.register_decision(failing.clone()).await;

    let err = gw
        .execute(&decision_request(json!("a ticket"), questions()))
        .await
        .expect_err("one candidate rejects the input, the other 500s");

    assert_eq!((rejecting.calls(), failing.calls()), (1, 1));
    match err {
        GatewayError::AllAttemptsFailed { retryable, .. } => {
            assert!(retryable, "the 500 may clear on its own")
        }
        other => panic!("expected AllAttemptsFailed {{ retryable: true }}, got {other:?}"),
    }
}

// ── the measured ranking (Phase 2 of the System One plan) ─────────────────────
//
// A ranking is a caller-supplied ORDER with provenance, applied after the
// strategy and after any authored `order`. These pin the four things that make
// it a preference rather than a second admission path: it reorders survivors,
// it cannot promote a gated candidate, a ref nobody answers is recorded rather
// than rejected, and carrying both orderings is a caller error.

fn ranked_to(model: &str) -> Option<RoutingPreferences> {
    Some(RoutingPreferences {
        ranking: Some(Ranking {
            category: "planner.select".into(),
            preferred: vec![CandidateRef {
                router: None,
                model: Some(model.into()),
            }],
            source: Some(RankingSource {
                artifact: "torii:catalog.model_rankings".into(),
                revision: Some(7),
                generated_at: None,
            }),
        }),
        ..Default::default()
    })
}

fn routing(resp: &InferenceResponse) -> &RoutingDecision {
    resp.routing
        .as_ref()
        .expect("selection ran on a chain, so a decision is recorded")
}

#[tokio::test]
async fn a_ranking_tries_the_named_model_first_and_records_its_provenance() {
    let gw = gateway_with(8192);
    let ollama = Decider::ok("ollama");
    let openrouter = Decider::ok("openrouter");
    gw.adapters.register_decision(ollama.clone()).await;
    gw.adapters.register_decision(openrouter.clone()).await;

    let mut req = decision_request(json!({"ticket": "charged twice"}), questions());
    req.routing = ranked_to("jev");

    let resp = gw.execute(&req).await.expect("the ranked call succeeds");

    // The chain's authored order is nimble then jev; the ranking reverses it.
    assert_eq!(
        (ollama.calls(), openrouter.calls()),
        (0, 1),
        "jev is tried first and succeeds, so nimble is never called"
    );
    assert_eq!(
        openrouter.seen.lock().unwrap()[0].model.as_deref(),
        Some("typesafe/jev-1.13")
    );

    let decision = routing(&resp);
    assert_eq!(
        decision
            .order
            .iter()
            .map(|c| c.endpoint.as_str())
            .collect::<Vec<_>>(),
        vec!["openrouter:jev", "ollama:nimble"],
        "the trace's order is the order the engine actually tried"
    );
    let applied = decision.ranking.as_ref().expect("the ranking is recorded");
    assert_eq!(applied.category, "planner.select");
    assert_eq!(applied.matched, 1);
    assert!(applied.unmatched.is_empty());
    assert_eq!(
        applied.source.as_ref().and_then(|s| s.revision),
        Some(7),
        "a revision that is recorded is a run whose order can be re-derived"
    );
}

#[tokio::test]
async fn a_ranking_cannot_promote_a_candidate_a_gate_skipped() {
    // A 96-token window is below the minimum decision (the laya-ane case), so
    // nimble is skipped by the context-window gate before ordering runs at all.
    let gw = gateway_with(96);
    let ollama = Decider::ok("ollama");
    let openrouter = Decider::ok("openrouter");
    gw.adapters.register_decision(ollama.clone()).await;
    gw.adapters.register_decision(openrouter.clone()).await;

    let mut req = decision_request(json!({"ticket": "charged twice"}), questions());
    req.routing = ranked_to("nimble");

    let resp = gw.execute(&req).await.expect("falls through to jev");

    assert_eq!(
        ollama.calls(),
        0,
        "a ranking is a preference over survivors, not a way past a gate"
    );
    assert_eq!(openrouter.calls(), 1);

    let applied = routing(&resp).ranking.as_ref().expect("recorded");
    assert_eq!(applied.matched, 0, "the ref matched no admitted candidate");
    assert_eq!(applied.unmatched, vec!["*:nimble".to_string()]);
}

#[tokio::test]
async fn a_ranking_ref_nobody_answers_is_recorded_and_inert() {
    let gw = gateway_with(8192);
    let ollama = Decider::ok("ollama");
    gw.adapters.register_decision(ollama.clone()).await;

    let mut req = decision_request(json!({"ticket": "charged twice"}), questions());
    req.routing = ranked_to("ghost");

    let resp = gw
        .execute(&req)
        .await
        .expect("an unmatched ref is not an error");

    assert_eq!(
        ollama.calls(),
        1,
        "an artifact's roster drifts from availability by design; the chain still runs"
    );
    let applied = routing(&resp).ranking.as_ref().expect("recorded");
    assert_eq!(applied.matched, 0);
    assert_eq!(applied.unmatched, vec!["*:ghost".to_string()]);
    assert_eq!(
        routing(&resp)
            .order
            .iter()
            .map(|c| c.endpoint.as_str())
            .collect::<Vec<_>>(),
        vec!["ollama:nimble", "openrouter:jev"],
        "with no ref matched, the strategy's order survives intact"
    );
}

#[tokio::test]
async fn two_orderings_in_one_call_are_rejected_before_any_candidate_runs() {
    let gw = gateway_with(8192);
    let ollama = Decider::ok("ollama");
    gw.adapters.register_decision(ollama.clone()).await;

    let mut req = decision_request(json!({"ticket": "charged twice"}), questions());
    req.routing = Some(RoutingPreferences {
        order: Some(vec![CandidateRef {
            router: None,
            model: Some("jev".into()),
        }]),
        ..ranked_to("nimble").expect("a ranking")
    });

    let err = gw
        .execute(&req)
        .await
        .expect_err("authored and measured order in one call is a caller bug");

    match err {
        GatewayError::InvalidRequest { message } => {
            assert!(
                message.contains("order"),
                "names the authored field: {message}"
            );
            assert!(
                message.contains("ranking"),
                "names the measured field: {message}"
            );
        }
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
    assert_eq!(ollama.calls(), 0, "rejected before any dispatch");
}

#[tokio::test]
async fn a_request_without_a_ranking_records_none() {
    let gw = gateway_with(8192);
    let ollama = Decider::ok("ollama");
    gw.adapters.register_decision(ollama.clone()).await;

    let resp = gw
        .execute(&decision_request(
            json!({"ticket": "charged twice"}),
            questions(),
        ))
        .await
        .expect("unranked call succeeds");

    assert!(
        routing(&resp).ranking.is_none(),
        "no ranking in, no ranking recorded: the pre-feature behaviour"
    );
}

// ── the recorded trace (System One §9.6) ──────────────────────────────────────
//
// `ExecutionTrace` had no production writer in this workspace, so
// `ExecutionTrace::routing` was forward provision for three plans and a run's
// decision call was durable nowhere: the AC's "the trace shows the category and
// the ranking revision" held only in a boot log. `execute` writes one per call
// it records now — served or exhausted. These pin what lands on it.

/// The AC, at the writer's boundary: a ranked decision call's persisted trace
/// names the ranking in force — category AND revision — and both kinds of "not
/// used": the candidate a gate withheld, and the ranked ref this deployment
/// cannot answer.
#[tokio::test]
async fn a_recorded_trace_carries_the_ranking_revision_and_the_filtered_models() {
    let store = Arc::new(super::tests::RecordingStore::default());
    // 96 tokens is below the minimum decision, so `nimble` is withheld by the
    // context-window gate and `jev` serves. That is the one fixture with BOTH
    // kinds of rejection on one call, which is why it is this one and not 8192.
    let gw = gateway_with(96).with_store(store.clone());
    let ollama = Decider::ok("ollama");
    let openrouter = Decider::ok("openrouter");
    gw.adapters.register_decision(ollama.clone()).await;
    gw.adapters.register_decision(openrouter.clone()).await;

    let mut req = decision_request(json!({"ticket": "charged twice"}), questions());
    req.routing = ranked_to("nimble");
    gw.execute(&req).await.expect("falls through to jev");
    assert_eq!(
        openrouter.calls(),
        1,
        "the ranked ref was gated, jev served"
    );

    let calls = store.calls_for("openrouter");
    assert_eq!(calls.len(), 1, "the call this trace describes");
    let traces = store.traces();
    assert_eq!(traces.len(), 1, "one successful call, exactly one trace");
    let stored = &traces[0];
    let trace = &stored.trace;

    assert_eq!(
        stored.inference_call_id,
        Some(calls[0].id),
        "the trace names the ledger row it describes, so a run's call and its \
         trace are one join apart"
    );
    assert_eq!(trace.capability, Capability::Decision);
    assert!(
        matches!(trace.status, TraceStatus::Success),
        "a served decision is not a failed call: {trace:?}"
    );
    assert_eq!(
        trace.duration_ms, calls[0].duration_ms,
        "one call cannot have two durations"
    );
    assert_eq!(
        trace.request_id,
        calls[0].id.to_string(),
        "same convention as the API's `routes::chat::build_trace`"
    );
    assert_eq!(
        trace.attempts.len(),
        1,
        "which model answered, and how long it took, travel with the trace"
    );
    assert_eq!(trace.attempts[0].adapter, "openrouter");

    // THE AC. Absent this, the trace records a model and nothing about why.
    let applied = trace
        .routing
        .as_ref()
        .and_then(|d| d.ranking.as_ref())
        .expect("the ranking in force is recorded, not just the winner");
    assert_eq!(applied.category, "planner.select");
    assert_eq!(
        applied.source.as_ref().and_then(|s| s.revision),
        Some(7),
        "the revision is what makes a past order re-derivable"
    );
    assert_eq!(
        applied.unmatched,
        vec!["*:nimble".to_string()],
        "a ranked ref this deployment cannot answer is recorded, not dropped"
    );

    // The other half of "filtered out": a candidate a GATE withheld, with its
    // reason — an absence from the candidate list alone would say nothing.
    let withheld = trace
        .skipped
        .iter()
        .find(|s| s.model == "nimble")
        .expect("the window gate withheld nimble");
    assert_eq!(withheld.router, "ollama");
    assert!(
        withheld.reason.contains("context window"),
        "the reason travels with the name: {}",
        withheld.reason
    );

    // The two halves of the trace describe the same order. A trace whose
    // candidate list and stated order disagreed would be worse than either.
    assert_eq!(
        trace
            .candidates
            .iter()
            .map(|c| format!("{}:{}", c.router, c.model))
            .collect::<Vec<_>>(),
        trace
            .routing
            .as_ref()
            .expect("a chain ran, so a decision exists")
            .order
            .iter()
            .map(|c| c.endpoint.clone())
            .collect::<Vec<_>>(),
        "`candidates` is the order the engine would have tried"
    );
}

/// The other half of the writer: an exhausted walk is a call too.
///
/// Before this, only a served candidate produced a trace, so a failed run's call
/// read as "no trace recorded" — the one case where the question is hardest to
/// answer, because the ledger row names only the last error and the walk's order
/// and withheld models were durable nowhere. Asserted here at the writer's
/// boundary: the attempts, the order it was handed, and the measurement that order
/// obeyed all land on a `failed` trace, and the fields that describe a served call
/// are absent rather than faked.
#[tokio::test]
async fn an_exhausted_walk_records_its_attempts_and_the_order_it_was_handed() {
    let store = Arc::new(super::tests::RecordingStore::default());
    let gw = gateway_with(8192).with_store(store.clone());
    let ollama = Decider::failing("ollama", 500);
    let openrouter = Decider::failing("openrouter", 503);
    gw.adapters.register_decision(ollama.clone()).await;
    gw.adapters.register_decision(openrouter.clone()).await;

    let mut req = decision_request(json!({"ticket": "charged twice"}), questions());
    // A measured order, to pin that the ranking travels with a FAILED call too —
    // "which order was this walk given" is not a claim about its outcome.
    req.routing = ranked_to("jev");
    let err = gw
        .execute(&req)
        .await
        .expect_err("every candidate refused the call");

    // The row and its trace name each other. The row is attributed to the LAST
    // attempted candidate — the ranking put jev first, so nimble failed last.
    let calls = store.calls_for("ollama");
    assert_eq!(calls.len(), 1, "the failed terminal call is still recorded");
    assert_eq!(calls[0].status, CallStatus::Failed);
    let traces = store.traces();
    assert_eq!(traces.len(), 1, "and a failed call keeps its trace");
    let stored = &traces[0];
    assert_eq!(
        stored.inference_call_id,
        Some(calls[0].id),
        "one join from the failed ledger row to its explanation"
    );

    let trace = &stored.trace;
    assert!(
        matches!(trace.status, TraceStatus::Failed),
        "the trace states the outcome rather than leaving it to the attempts: {trace:?}"
    );
    assert_eq!(trace.request_id, calls[0].id.to_string());
    assert_eq!(
        trace.duration_ms, calls[0].duration_ms,
        "the trace and the row it describes cannot disagree about the call"
    );
    assert_eq!(trace.attempts.len(), 2, "every step of the walk, in order");
    assert!(
        trace
            .attempts
            .iter()
            .all(|a| matches!(a.status, AttemptStatus::Failed)),
        "a failed trace has no winner among its attempts: {:?}",
        trace.attempts
    );
    assert_eq!(trace.attempts[0].adapter, "openrouter", "the ranked order");
    assert!(
        trace.attempts[0]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("not supported")),
        "the provider's own refusal travels: {:?}",
        trace.attempts[0].error
    );

    // THE REQUEST: the order it was handed, readable on a failed call exactly as on
    // a served one. Absent this, the screen could only list failures.
    let routing = trace
        .routing
        .as_ref()
        .expect("a chain ran, so an order was handed to the walk");
    assert_eq!(routing.strategy, "grouped_weighted");
    assert_eq!(
        routing
            .order
            .iter()
            .map(|c| c.endpoint.clone())
            .collect::<Vec<_>>(),
        vec!["openrouter:jev".to_string(), "ollama:nimble".to_string()],
        "the measured ranking still leads the order it was handed"
    );

    // And the measurement itself, so "which ranking was in force" is answerable
    // from a failed call — a ranking is a claim about the order, not the outcome.
    let applied = routing
        .ranking
        .as_ref()
        .expect("the measured ranking was in force for this walk");
    assert_eq!(applied.category, "planner.select");
    assert_eq!(
        applied.source.as_ref().and_then(|s| s.revision),
        Some(7),
        "the revision is what lets a past failed order be re-derived"
    );

    // Nothing was served, so there is no cost to claim. A zero would read as
    // "the failed call was free", which is a different and wrong statement.
    assert!(
        trace.actual_cost.is_none() && trace.estimated_cost.is_none(),
        "an exhausted walk reports no cost: {trace:?}"
    );
    // 8192 admits both candidates, so nothing was withheld — an empty list is the
    // honest answer here, and the field is written rather than omitted.
    assert!(trace.skipped.is_empty());

    // Tracing did not change what the caller hears.
    assert!(
        matches!(err, GatewayError::AllAttemptsFailed { attempts: 2, .. }),
        "got {err:?}"
    );
}
