use super::{AdmissionGate, CandidateView, GateVerdict, SelectionCtx};
use crate::skip_reason::SkipReason;
use crate::types::config::ModelConfig;

/// Gate: the candidate's estimated cost must not exceed the caller's budget.
///
/// Estimate = `input_tokens * input_per_1k / 1000 + output_tokens *
/// output_per_1k / 1000 + per_request`, mirroring
/// `ModelSelectionService::estimate_cost` in `selection.rs`, where the output
/// term prices the request's `max_tokens` cap when set (gh#107).
///
/// An unpriced model has no estimate, so the estimate cannot prove it fits:
/// with a budget it is SKIPPED (`SkipReason::UnpricedModel`) rather than
/// admitted as free (gh#107) — unpriced is unknown, not zero. Without a
/// budget it still admits (nothing to check against).
pub struct BudgetGate;

impl BudgetGate {
    fn estimate(
        mc: &ModelConfig,
        input_tokens: u32,
        max_output_tokens: Option<u32>,
    ) -> Option<f64> {
        let p = mc.pricing.as_ref()?;
        let output_tokens = max_output_tokens.unwrap_or(mc.max_output_tokens);
        Some(
            input_tokens as f64 * p.input_per_1k / 1000.0
                + output_tokens as f64 * p.output_per_1k / 1000.0
                + p.per_request.unwrap_or(0.0),
        )
    }
}

impl AdmissionGate for BudgetGate {
    fn name(&self) -> &'static str {
        "budget"
    }

    fn evaluate(&self, c: &CandidateView<'_>, x: &SelectionCtx<'_>) -> GateVerdict {
        let estimate = Self::estimate(
            c.model_config,
            x.input_tokens.unwrap_or(0),
            x.max_output_tokens,
        );
        match (x.budget, estimate) {
            (Some(b), Some(est)) if est > b => GateVerdict::Skip(SkipReason::OverBudget {
                estimated: est,
                budget: b,
            }),
            (Some(b), None) => GateVerdict::Skip(SkipReason::UnpricedModel { budget: b }),
            _ => GateVerdict::Admit,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gates::EndpointHealthRead;
    use crate::types::capability::Capability;
    use crate::types::config::{GatewayConfig, ModelPricing, RouterConfig};
    use std::collections::HashMap;
    use std::time::Instant;

    struct NeverOpen;
    impl EndpointHealthRead for NeverOpen {
        fn open_until(&self, _endpoint: &str) -> Option<Instant> {
            None
        }
    }

    /// Router health port stub for tests that don't exercise cooldown.
    struct NeverCooling;
    impl crate::gates::RouterHealthRead for NeverCooling {
        fn cooling_until(&self, _router: &str) -> Option<Instant> {
            None
        }
    }

    struct NeverLocked;
    impl crate::gates::lockout::ModelLockoutRead for NeverLocked {
        fn locked(&self, _endpoint: &str) -> Option<crate::gates::lockout::LockView> {
            None
        }
    }

    fn priced_model_config() -> ModelConfig {
        ModelConfig {
            id: "claude-haiku".to_string(),
            api_model_id: None,
            provider: "anthropic".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 200000,
            max_output_tokens: 8192,
            pricing: Some(ModelPricing {
                input_per_1k: 0.0008,
                output_per_1k: 0.004,
                per_request: None,
                cached_input_per_1k: None,
                cache_write_per_1k: None,
            }),
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        }
    }

    fn unpriced_model_config() -> ModelConfig {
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
            url: "http://localhost".to_string(),
            api_key_env: None,
            api_key: None,
            bearer_token: None,
            enabled: true,
            timeout_ms: None,
            headers: HashMap::new(),
        }
    }

    /// The default caller-credential scope (gh#240), behind a `OnceLock`
    /// because the `ctx` helper returns a borrowing `SelectionCtx`.
    fn default_caller_credentials() -> &'static crate::selection::CallerCredentialScope {
        static SCOPE: std::sync::OnceLock<crate::selection::CallerCredentialScope> =
            std::sync::OnceLock::new();
        SCOPE.get_or_init(crate::selection::CallerCredentialScope::default)
    }

    fn ctx<'a>(
        gateway_config: &'a GatewayConfig,
        health: &'a dyn EndpointHealthRead,
        budget: Option<f64>,
        input_tokens: Option<u32>,
    ) -> SelectionCtx<'a> {
        SelectionCtx {
            capability: Capability::TextChat,
            budget,
            input_tokens,
            // The BUDGET fixture deliberately leaves this `None`: these tests assert what
            // the cost gate does with `input_tokens`, and the window gate's own estimate
            // has no business changing their outcome. `None` admits, so it cannot.
            input_tokens_pessimistic: None,
            max_output_tokens: None,
            needs_structured_output: false,
            needs_tool_calling: false,
            needs_vision: false,
            health,
            now: Instant::now(),
            config: gateway_config,
            router_health: &NeverCooling,
            model_lockout: &NeverLocked,
            preferences: None,
            caller_credentials: default_caller_credentials(),
        }
    }

    #[test]
    fn skips_when_estimate_exceeds_budget() {
        let model_config = priced_model_config();
        let router_config = test_router_config();
        let cand = CandidateView {
            model: "claude-haiku",
            router: "anthropic",
            endpoint: "anthropic:claude-haiku".to_string(),
            model_config: &model_config,
            router_config: &router_config,
        };
        let gateway_config = GatewayConfig::default();
        let health = NeverOpen;
        let x = ctx(&gateway_config, &health, Some(0.001), Some(1000));

        let verdict = BudgetGate.evaluate(&cand, &x);
        assert!(matches!(
            verdict,
            GateVerdict::Skip(SkipReason::OverBudget { .. })
        ));
    }

    #[test]
    fn admits_when_no_budget_specified() {
        let model_config = priced_model_config();
        let router_config = test_router_config();
        let cand = CandidateView {
            model: "claude-haiku",
            router: "anthropic",
            endpoint: "anthropic:claude-haiku".to_string(),
            model_config: &model_config,
            router_config: &router_config,
        };
        let gateway_config = GatewayConfig::default();
        let health = NeverOpen;
        let x = ctx(&gateway_config, &health, None, Some(1000));

        let verdict = BudgetGate.evaluate(&cand, &x);
        assert!(matches!(verdict, GateVerdict::Admit));
    }

    /// gh#107: unpriced is unknown, not free — with a budget the candidate
    /// cannot prove it fits, so it skips instead of admitting as $0.
    #[test]
    fn skips_unpriced_model_when_a_budget_is_set() {
        let model_config = unpriced_model_config();
        let router_config = test_router_config();
        let cand = CandidateView {
            model: "gemma3:27b",
            router: "ollama",
            endpoint: "ollama:gemma3:27b".to_string(),
            model_config: &model_config,
            router_config: &router_config,
        };
        let gateway_config = GatewayConfig::default();
        let health = NeverOpen;
        let x = ctx(&gateway_config, &health, Some(0.0001), Some(1_000_000));

        let verdict = BudgetGate.evaluate(&cand, &x);
        assert!(
            matches!(verdict, GateVerdict::Skip(SkipReason::UnpricedModel { .. })),
            "unpriced with a budget must skip"
        );
    }

    /// Without a budget there is nothing to check against, so an unpriced
    /// model still admits.
    #[test]
    fn admits_unpriced_model_without_a_budget() {
        let model_config = unpriced_model_config();
        let router_config = test_router_config();
        let cand = CandidateView {
            model: "gemma3:27b",
            router: "ollama",
            endpoint: "ollama:gemma3:27b".to_string(),
            model_config: &model_config,
            router_config: &router_config,
        };
        let gateway_config = GatewayConfig::default();
        let health = NeverOpen;
        let x = ctx(&gateway_config, &health, None, Some(1_000_000));

        let verdict = BudgetGate.evaluate(&cand, &x);
        assert!(matches!(verdict, GateVerdict::Admit));
    }

    /// gh#107: the per-request fee is in the estimate, and the request's
    /// `max_tokens` cap prices the output instead of the model's ceiling.
    #[test]
    fn estimate_includes_per_request_fee_and_request_cap() {
        let mut model_config = priced_model_config();
        model_config.pricing = Some(ModelPricing {
            input_per_1k: 0.0,
            output_per_1k: 1.0,
            per_request: Some(2.5),
            cached_input_per_1k: None,
            cache_write_per_1k: None,
        });
        model_config.max_output_tokens = 10_000;
        // 1000 input (free) + 100 output (0.1) + 2.5 fee = 2.6.
        let est = BudgetGate::estimate(&model_config, 1000, Some(100)).unwrap();
        assert!((est - 2.6).abs() < 1e-9, "est {est}");
        // No cap → the model ceiling prices (10000 output → 10.0 + 2.5).
        let est = BudgetGate::estimate(&model_config, 1000, None).unwrap();
        assert!((est - 12.5).abs() < 1e-9, "est {est}");
    }
}
