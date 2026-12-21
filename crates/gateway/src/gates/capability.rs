use super::{AdmissionGate, CandidateView, GateVerdict, SelectionCtx};
use crate::skip_reason::SkipReason;

/// Gate: the candidate model must declare the requested capability AND
/// honor the request's features (gh#97/#103): a schema-constrained
/// request only admits `supports_structured_output` models, a
/// tool-bearing request only admits `supports_tool_calling` models, and
/// an image-bearing request only admits `supports_vision` models.
/// Violations skip with `FeatureUnsupported` (never silently downgraded).
pub struct CapabilityGate;

impl AdmissionGate for CapabilityGate {
    fn name(&self) -> &'static str {
        "capability"
    }

    fn evaluate(&self, c: &CandidateView<'_>, x: &SelectionCtx<'_>) -> GateVerdict {
        if !c.model_config.capabilities.contains(&x.capability) {
            return GateVerdict::Skip(SkipReason::UnsupportedCapability(x.capability.clone()));
        }
        if x.needs_structured_output && !c.model_config.supports_structured_output {
            return GateVerdict::Skip(SkipReason::FeatureUnsupported {
                feature: "structured output",
            });
        }
        if x.needs_tool_calling && !c.model_config.supports_tool_calling {
            return GateVerdict::Skip(SkipReason::FeatureUnsupported {
                feature: "tool calling",
            });
        }
        if x.needs_vision && !c.model_config.supports_vision {
            return GateVerdict::Skip(SkipReason::FeatureUnsupported { feature: "vision" });
        }
        GateVerdict::Admit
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

    fn embed_only_model_config() -> ModelConfig {
        ModelConfig {
            id: "all-minilm".to_string(),
            api_model_id: None,
            provider: "ollama".to_string(),
            family: None,
            capabilities: vec![Capability::TextEmbed],
            context_window: 512,
            max_output_tokens: 0,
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
    fn skips_unsupported_capability() {
        let model_config = embed_only_model_config();
        let router_config = test_router_config();
        let cand = CandidateView {
            model: "all-minilm",
            router: "ollama",
            endpoint: "ollama:all-minilm".to_string(),
            model_config: &model_config,
            router_config: &router_config,
        };
        let gateway_config = GatewayConfig::default();
        let health = NeverOpen;
        let lockout = crate::gates::lockout::ModelLockoutStore::new();
        let caller_credentials = crate::selection::CallerCredentialScope::default();
        let ctx = SelectionCtx {
            capability: Capability::AudioTranscribe,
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

        let verdict = CapabilityGate.evaluate(&cand, &ctx);
        assert!(matches!(
            verdict,
            GateVerdict::Skip(SkipReason::UnsupportedCapability(_))
        ));
    }

    #[test]
    fn admits_supported_capability() {
        let model_config = embed_only_model_config();
        let router_config = test_router_config();
        let cand = CandidateView {
            model: "all-minilm",
            router: "ollama",
            endpoint: "ollama:all-minilm".to_string(),
            model_config: &model_config,
            router_config: &router_config,
        };
        let gateway_config = GatewayConfig::default();
        let health = NeverOpen;
        let lockout = crate::gates::lockout::ModelLockoutStore::new();
        let caller_credentials = crate::selection::CallerCredentialScope::default();
        let ctx = SelectionCtx {
            capability: Capability::TextEmbed,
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

        let verdict = CapabilityGate.evaluate(&cand, &ctx);
        assert!(matches!(verdict, GateVerdict::Admit));
    }

    /// gh#97: a schema/tool/vision need skips a model that declares no
    /// support, with a recorded reason (never a downgrade).
    #[test]
    fn skips_when_model_lacks_a_needed_feature() {
        let mut model_config = embed_only_model_config();
        model_config.capabilities = vec![Capability::TextChat];
        model_config.supports_structured_output = false;
        model_config.supports_tool_calling = false;
        model_config.supports_vision = false;
        let router_config = test_router_config();
        let cand = CandidateView {
            model: "m",
            router: "ollama",
            endpoint: "ollama:m".to_string(),
            model_config: &model_config,
            router_config: &router_config,
        };
        let gateway_config = GatewayConfig::default();
        let health = NeverOpen;
        let lockout = crate::gates::lockout::ModelLockoutStore::new();
        for (needs_schema, needs_tools, needs_vision, feature) in [
            (true, false, false, "structured output"),
            (false, true, false, "tool calling"),
            (false, false, true, "vision"),
        ] {
            let caller_credentials = crate::selection::CallerCredentialScope::default();
            let ctx = SelectionCtx {
                capability: Capability::TextChat,
                budget: None,
                input_tokens: None,
                input_tokens_pessimistic: None,
                max_output_tokens: None,
                needs_structured_output: needs_schema,
                needs_tool_calling: needs_tools,
                needs_vision,
                health: &health,
                now: Instant::now(),
                config: &gateway_config,
                router_health: &NeverCooling,
                model_lockout: &lockout,
                preferences: None,
                caller_credentials: &caller_credentials,
            };
            let verdict = CapabilityGate.evaluate(&cand, &ctx);
            assert!(
                matches!(verdict, GateVerdict::Skip(SkipReason::FeatureUnsupported { feature: f }) if f == feature),
                "need {feature} must skip, got Admit-or-other"
            );
        }
    }
}
