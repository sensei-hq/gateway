use super::{AdmissionGate, CandidateView, GateVerdict, SelectionCtx};
use crate::skip_reason::SkipReason;
use crate::types::credential::CredentialPolicy;

/// Gate: under [`CredentialPolicy::CallerOnly`] a candidate is admitted only
/// when the request carries a caller credential for its router (gh#240).
/// Under the default policy every candidate is admitted, exactly as before
/// this gate existed.
pub struct CallerCredentialGate;

impl AdmissionGate for CallerCredentialGate {
    fn name(&self) -> &'static str {
        "caller_credential"
    }

    fn evaluate(&self, cand: &CandidateView<'_>, x: &SelectionCtx<'_>) -> GateVerdict {
        if x.caller_credentials.policy == CredentialPolicy::CallerOnly
            && !x.caller_credentials.routers.contains(cand.router)
        {
            return GateVerdict::Skip(SkipReason::CallerCredentialRequired);
        }
        GateVerdict::Admit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gates::EndpointHealthRead;
    use crate::selection::CallerCredentialScope;
    use crate::skip_reason::SkipReason;
    use crate::types::capability::Capability;
    use crate::types::config::{GatewayConfig, ModelConfig, RouterConfig};
    use crate::types::credential::CredentialPolicy;
    use std::collections::{HashMap, HashSet};
    use std::time::Instant;

    /// Health port stub for tests that don't exercise the circuit breaker.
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

    fn model_config() -> ModelConfig {
        ModelConfig {
            id: "m".to_string(),
            api_model_id: None,
            provider: "ollama".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 0,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        }
    }

    fn router_config() -> RouterConfig {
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

    fn ctx<'a>(
        scope: &'a CallerCredentialScope,
        health: &'a NeverOpen,
        config: &'a GatewayConfig,
        lockout: &'a crate::gates::lockout::ModelLockoutStore,
    ) -> SelectionCtx<'a> {
        SelectionCtx {
            capability: Capability::TextChat,
            budget: None,
            input_tokens: None,
            input_tokens_pessimistic: None,
            max_output_tokens: None,
            needs_structured_output: false,
            needs_tool_calling: false,
            needs_vision: false,
            health,
            now: Instant::now(),
            config,
            router_health: &NeverCooling,
            model_lockout: lockout,
            preferences: None,
            caller_credentials: scope,
        }
    }

    fn candidate<'a>(
        model_config: &'a ModelConfig,
        router_config: &'a RouterConfig,
    ) -> CandidateView<'a> {
        CandidateView {
            model: "m",
            router: "ollama",
            endpoint: "ollama:m".to_string(),
            model_config,
            router_config,
        }
    }

    #[test]
    fn caller_only_skips_a_router_without_a_caller_credential() {
        let model_config = model_config();
        let router_config = router_config();
        let cand = candidate(&model_config, &router_config);
        let gateway_config = GatewayConfig::default();
        let health = NeverOpen;
        let lockout = crate::gates::lockout::ModelLockoutStore::new();
        let scope = CallerCredentialScope {
            routers: HashSet::new(),
            policy: CredentialPolicy::CallerOnly,
        };
        let verdict =
            CallerCredentialGate.evaluate(&cand, &ctx(&scope, &health, &gateway_config, &lockout));
        assert!(
            matches!(
                verdict,
                GateVerdict::Skip(SkipReason::CallerCredentialRequired)
            ),
            "CallerOnly with no credential for the router must skip, got Admit-or-other"
        );
    }

    #[test]
    fn caller_only_admits_a_router_with_one() {
        let model_config = model_config();
        let router_config = router_config();
        let cand = candidate(&model_config, &router_config);
        let gateway_config = GatewayConfig::default();
        let health = NeverOpen;
        let lockout = crate::gates::lockout::ModelLockoutStore::new();
        let scope = CallerCredentialScope {
            routers: HashSet::from(["ollama".to_string()]),
            policy: CredentialPolicy::CallerOnly,
        };
        let verdict =
            CallerCredentialGate.evaluate(&cand, &ctx(&scope, &health, &gateway_config, &lockout));
        assert!(
            matches!(verdict, GateVerdict::Admit),
            "a router named in the caller's credentials is admitted under CallerOnly"
        );
    }

    #[test]
    fn operator_fallback_admits_everything() {
        let model_config = model_config();
        let router_config = router_config();
        let cand = candidate(&model_config, &router_config);
        let gateway_config = GatewayConfig::default();
        let health = NeverOpen;
        let lockout = crate::gates::lockout::ModelLockoutStore::new();
        let scope = CallerCredentialScope::default();
        let verdict =
            CallerCredentialGate.evaluate(&cand, &ctx(&scope, &health, &gateway_config, &lockout));
        assert!(
            matches!(verdict, GateVerdict::Admit),
            "the default policy admits every candidate, as before gh#240"
        );
    }
}
