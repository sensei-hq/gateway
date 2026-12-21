#[cfg(test)]
use super::AttemptPhase;
use super::{
    AdmissionGate, AttemptOutcome, CandidateView, GateVerdict, HealthRecorder, SelectionCtx,
};
use crate::circuit_breaker::CircuitBreakerManager;
use crate::skip_reason::SkipReason;

/// Gate: the candidate's endpoint must not be circuit-broken open.
pub struct CircuitBreakerGate;

impl AdmissionGate for CircuitBreakerGate {
    fn name(&self) -> &'static str {
        "circuit_breaker"
    }

    fn evaluate(&self, c: &CandidateView<'_>, x: &SelectionCtx<'_>) -> GateVerdict {
        match x.health.open_until(&c.endpoint) {
            Some(until) => GateVerdict::Skip(SkipReason::CircuitOpen { until }),
            None => GateVerdict::Admit,
        }
    }
}

/// Behavior-preserving breaker write-side: success→record_success, failure→record_failure.
///
/// The observers are best-effort (gh#197): after each write the sink fires
/// the endpoint's NEW state so a caller can persist it and re-seed peers via
/// `Gateway::apply_breaker_state`. The circuit logic itself is untouched.
pub struct CircuitBreakerSink {
    breaker: CircuitBreakerManager,
    observers: crate::circuit_breaker::BreakerBroadcaster,
}

impl CircuitBreakerSink {
    pub fn new(
        breaker: CircuitBreakerManager,
        observers: crate::circuit_breaker::BreakerBroadcaster,
    ) -> Self {
        Self { breaker, observers }
    }
}

/// Whether a failure is a caller fault, not endpoint evidence (gh#108):
/// an input the candidate cannot serve, a malformed request, or a 4xx
/// provider rejection (bad request, unknown model, validation — 401/429
/// already map to their own variants upstream). Such errors cast NO breaker
/// vote: counting them would trip the breaker on caller mistakes and then
/// block healthy traffic. Server faults (5xx), transport (`Network` /
/// `Timeout`), rate limits, and auth still count — they say something
/// about the endpoint or its credentials.
fn is_client_error(e: Option<&crate::types::error::GatewayError>) -> bool {
    match e {
        Some(crate::types::error::GatewayError::InputRejected { .. })
        | Some(crate::types::error::GatewayError::InvalidRequest { .. }) => true,
        Some(crate::types::error::GatewayError::ProviderError {
            status: Some(s), ..
        }) => (400..500).contains(s),
        _ => false,
    }
}

impl HealthRecorder for CircuitBreakerSink {
    fn on_outcome(&self, o: &AttemptOutcome<'_>) -> Option<std::time::Instant> {
        // A `StreamAcquired` outcome is a latency observation, not a verdict —
        // the completion dispatch for this same attempt (or nothing, if the
        // consumer abandoned the stream) is the one that gets a vote. Without
        // this guard, `success: true` at acquisition reached `record_success`
        // on EVERY streaming attempt, resetting `Closed { failure_count }` to
        // 0 right before the completion dispatch could increment it — the
        // breaker could never reach `threshold` no matter how many streams
        // failed mid-way (SP-ROUTE-1 Task 5 review, Critical 3).
        if !o.phase.is_verdict() {
            return None;
        }
        if o.success {
            self.breaker.record_success(o.endpoint);
            // Announce the new state best-effort (gh#197, mirroring the
            // lockout sink's fire on every set). A success that resets the
            // failure count also announces, so a peer re-seeded from it
            // clears the count too.
            self.observers
                .fire(o.endpoint, self.breaker.get_state(o.endpoint));
            None
        } else if is_client_error(o.error) {
            // Caller fault — the endpoint said nothing about its health.
            // No vote in either direction (gh#108). No announce: the state
            // did not change.
            None
        } else {
            self.breaker.record_failure(o.endpoint);
            // Read the resulting state PURELY via `get_state` (no Open→HalfOpen
            // side effect, unlike `open_until`/`can_execute`). If this failure
            // just tripped the breaker Open, surface its `next_retry`.
            let state = self.breaker.get_state(o.endpoint);
            self.observers.fire(o.endpoint, state);
            match state {
                crate::circuit_breaker::BreakerState::Open { next_retry } => Some(next_retry),
                _ => None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gates::EndpointHealthRead;
    use crate::types::capability::Capability;
    use crate::types::config::{GatewayConfig, ModelConfig, RouterConfig};
    use std::collections::HashMap;
    use std::time::Instant;

    /// Fake health port returning a fixed value regardless of endpoint.
    struct FakeHealth(Option<Instant>);
    impl EndpointHealthRead for FakeHealth {
        fn open_until(&self, _endpoint: &str) -> Option<Instant> {
            self.0
        }
    }

    /// Router health port stub for tests that don't exercise cooldown.
    struct NeverCooling;
    impl crate::gates::RouterHealthRead for NeverCooling {
        fn cooling_until(&self, _router: &str) -> Option<Instant> {
            None
        }
    }

    fn test_model_config() -> ModelConfig {
        ModelConfig {
            id: "gemma3:27b".to_string(),
            api_model_id: None,
            provider: "ollama".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 128000,
            max_output_tokens: 8192,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        }
    }

    fn test_router_config() -> RouterConfig {
        RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: "http://localhost:11434".to_string(),
            api_key_env: None,
            api_key: None,
            bearer_token: None,
            enabled: true,
            timeout_ms: None,
            headers: HashMap::new(),
        }
    }

    #[test]
    fn skips_when_endpoint_reports_open_until() {
        let model_config = test_model_config();
        let router_config = test_router_config();
        let cand = CandidateView {
            model: "gemma3:27b",
            router: "ollama",
            endpoint: "ollama:gemma3:27b".to_string(),
            model_config: &model_config,
            router_config: &router_config,
        };
        let gateway_config = GatewayConfig::default();
        let health = FakeHealth(Some(Instant::now()));
        let lockout = crate::gates::lockout::ModelLockoutStore::new();
        let caller_credentials = crate::selection::CallerCredentialScope::default();
        let ctx = SelectionCtx {
            capability: Capability::TextChat,
            budget: None,
            input_tokens: None,
            // Not a window test — `None` admits, so this fixture is unaffected by
            // `ContextWindowGate`.
            input_tokens_pessimistic: None,
            max_output_tokens: None,
            needs_structured_output: false,
            needs_tool_calling: false,
            needs_vision: false,
            health: &health,
            now: Instant::now(),
            config: &gateway_config,
            router_health: &NeverCooling,
            model_lockout: &lockout,
            preferences: None,
            caller_credentials: &caller_credentials,
        };

        let verdict = CircuitBreakerGate.evaluate(&cand, &ctx);
        assert!(matches!(
            verdict,
            GateVerdict::Skip(SkipReason::CircuitOpen { .. })
        ));
    }

    #[test]
    fn admits_when_endpoint_reports_none() {
        let model_config = test_model_config();
        let router_config = test_router_config();
        let cand = CandidateView {
            model: "gemma3:27b",
            router: "ollama",
            endpoint: "ollama:gemma3:27b".to_string(),
            model_config: &model_config,
            router_config: &router_config,
        };
        let gateway_config = GatewayConfig::default();
        let health = FakeHealth(None);
        let lockout = crate::gates::lockout::ModelLockoutStore::new();
        let caller_credentials = crate::selection::CallerCredentialScope::default();
        let ctx = SelectionCtx {
            capability: Capability::TextChat,
            budget: None,
            input_tokens: None,
            // Not a window test — `None` admits, so this fixture is unaffected by
            // `ContextWindowGate`.
            input_tokens_pessimistic: None,
            max_output_tokens: None,
            needs_structured_output: false,
            needs_tool_calling: false,
            needs_vision: false,
            health: &health,
            now: Instant::now(),
            config: &gateway_config,
            router_health: &NeverCooling,
            model_lockout: &lockout,
            preferences: None,
            caller_credentials: &caller_credentials,
        };

        let verdict = CircuitBreakerGate.evaluate(&cand, &ctx);
        assert!(matches!(verdict, GateVerdict::Admit));
    }

    #[test]
    fn circuit_breaker_sink_records_success_and_failure() {
        use crate::circuit_breaker::{
            BreakerBroadcaster, BreakerState, CircuitBreakerConfig, CircuitBreakerManager,
        };
        let cb = CircuitBreakerManager::new(CircuitBreakerConfig {
            threshold: 1,
            ..Default::default()
        });
        cb.can_execute("r:m"); // init
        let sink = CircuitBreakerSink::new(cb.clone(), BreakerBroadcaster::new());
        // A failure that trips the breaker to Open returns the `next_retry` it
        // just wrote (read purely via `get_state`, not the side-effecting reads).
        let returned = sink.on_outcome(&AttemptOutcome {
            endpoint: "r:m",
            router: "r",
            success: false,
            error: None,
            duration_ms: 1,
            output_tokens: None,
            phase: AttemptPhase::Complete,
        });
        assert_eq!(cb.get_state("r:m").name(), "open"); // threshold 1 → opens on one failure
        let next_retry = match cb.get_state("r:m") {
            BreakerState::Open { next_retry } => next_retry,
            other => panic!("expected Open, got {}", other.name()),
        };
        assert_eq!(returned, Some(next_retry));

        cb.can_execute("r:n");
        let returned = sink.on_outcome(&AttemptOutcome {
            endpoint: "r:n",
            router: "r",
            success: true,
            error: None,
            duration_ms: 1,
            output_tokens: None,
            phase: AttemptPhase::Complete,
        });
        assert_eq!(returned, None, "success returns no wake-up instant");
        assert_eq!(cb.get_state("r:n").name(), "closed");

        // A below-threshold failure (higher threshold) stays Closed → None.
        let cb2 = CircuitBreakerManager::new(CircuitBreakerConfig {
            threshold: 5,
            ..Default::default()
        });
        cb2.can_execute("r:o");
        let sink2 = CircuitBreakerSink::new(cb2.clone(), BreakerBroadcaster::new());
        let returned = sink2.on_outcome(&AttemptOutcome {
            endpoint: "r:o",
            router: "r",
            success: false,
            error: None,
            duration_ms: 1,
            output_tokens: None,
            phase: AttemptPhase::Complete,
        });
        assert_eq!(cb2.get_state("r:o").name(), "closed");
        assert_eq!(
            returned, None,
            "below-threshold failure stays closed → None"
        );
    }

    /// gh#108: 4xx provider rejections and request faults cast no breaker
    /// vote; server/transport faults still trip it.
    #[test]
    fn sink_ignores_client_errors_but_counts_server_faults() {
        use crate::circuit_breaker::{
            BreakerBroadcaster, CircuitBreakerConfig, CircuitBreakerManager,
        };
        use crate::types::error::GatewayError;
        let cb = CircuitBreakerManager::new(CircuitBreakerConfig {
            threshold: 1,
            ..Default::default()
        });
        cb.can_execute("r:m");
        let sink = CircuitBreakerSink::new(cb.clone(), BreakerBroadcaster::new());
        // 400 → client error → no vote → still Closed.
        let returned = sink.on_outcome(&AttemptOutcome {
            endpoint: "r:m",
            router: "r",
            success: false,
            error: Some(&GatewayError::ProviderError {
                adapter: "r".into(),
                message: "bad request".into(),
                status: Some(400),
            }),
            duration_ms: 1,
            output_tokens: None,
            phase: AttemptPhase::Complete,
        });
        assert_eq!(cb.get_state("r:m").name(), "closed");
        assert_eq!(returned, None);
        // 500 → server fault → trips (threshold 1).
        sink.on_outcome(&AttemptOutcome {
            endpoint: "r:m",
            router: "r",
            success: false,
            error: Some(&GatewayError::ProviderError {
                adapter: "r".into(),
                message: "boom".into(),
                status: Some(500),
            }),
            duration_ms: 1,
            output_tokens: None,
            phase: AttemptPhase::Complete,
        });
        assert_eq!(cb.get_state("r:m").name(), "open");
    }
}
