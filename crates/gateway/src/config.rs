use std::collections::HashMap;

use crate::types::config::{
    ConstraintsConfig, FallbackChainConfig, GatewayConfig, ModelConfig, RouterConfig,
    TierConstraints,
};
use crate::types::error::GatewayError;

/// Collect all configuration errors for the given routers/models/chains.
///
/// Shared by [`GatewayBuilder::validate`] (which surfaces the raw strings) and
/// [`validate_config`] (which wraps them in a [`GatewayError`]). Keeping the
/// rules in one place means both entry points stay in lockstep.
pub(crate) fn collect_validation_errors(
    routers: &HashMap<String, RouterConfig>,
    models: &HashMap<String, ModelConfig>,
    chains: &HashMap<String, FallbackChainConfig>,
) -> Vec<String> {
    let mut errors = Vec::new();

    // Rule 1: At least one router
    if routers.is_empty() {
        errors.push("no routers configured".to_string());
    }

    // Rule 2: Each router must have non-empty url
    for (id, router) in routers {
        if router.url.is_empty() {
            errors.push(format!("router '{}' has empty URL", id));
        }
    }

    // Rule 3: Chain models must reference known models
    for (chain_id, chain) in chains {
        for entry in &chain.models {
            if !models.contains_key(&entry.model) {
                errors.push(format!(
                    "chain '{}' references unknown model '{}'",
                    chain_id, entry.model
                ));
            }
        }
    }

    // Rule 4: Model provider must have corresponding router
    for (model_id, model) in models {
        if !routers.contains_key(&model.provider) {
            errors.push(format!(
                "model '{}' provider '{}' has no corresponding router",
                model_id, model.provider
            ));
        }
    }

    // Rule 5: A model must be able to emit at least one output token.
    //
    // `max_output_tokens` is a plain required `u32` with no lower bound, and `0` was
    // accepted — a value several fixtures in this repo already use as don't-care filler,
    // so a hand-written config acquires it easily.
    //
    // Zero is broken for every reader of the field, which is why it is rejected here
    // rather than defended against at each one:
    //
    // - `Gateway::min_max_output_tokens` is a `min` over the chain, so ONE such entry
    //   makes the whole chain's ceiling `Some(0)`. The SP-DATA-5 budget clamp bounds
    //   every budgeted `Chat` request by that ceiling and would emit
    //   `max_tokens: Some(0)`, which providers reject — a run that succeeds unbudgeted
    //   hard-failing the moment `--budget-tokens` is set, the exact regression shape the
    //   ceiling term was added to prevent.
    // - `budget.rs` prices a call as `max_output_tokens * output_per_1k / 1000`, so a
    //   zero-output model costs nothing and wins any cheapest-first selection it enters.
    //
    // This is the CHECKED path only (`GatewayBuilder::build`, `Gateway::try_new`,
    // `try_update_config`). `Gateway::new` and `update_config` stay unchecked by
    // documented design, so this rule narrows where the value can enter rather than
    // making it unrepresentable.
    for (model_id, model) in models {
        if model.max_output_tokens == 0 {
            errors.push(format!(
                "model '{model_id}' has max_output_tokens 0 — a model that can emit no \
                 output cannot serve a chat call"
            ));
        }
    }

    // Rule 6: A model must be able to hold at least one input token.
    //
    // Rule 5 one field over, and added for the same reason at the moment the field
    // acquired a reader that REFUSES on it. Before SP-7a `context_window` was read only
    // by `Gateway::min_context_window` (the SP-DATA-5 clamp's ceiling), where a zero
    // produced a `saturating_sub` of 0 and a budget pause. Since SP-7a the
    // `ContextWindowGate` compares every request's estimate against this number during
    // SELECTION, so a zero makes every non-empty request to that model a skip — and, if
    // it is the only candidate, a terminal `AllGated` whose remedy ("route to a model
    // with a larger context window") points at a lever the operator cannot pull, because
    // the model is not too small; the config is wrong.
    //
    // Zero is reachable by hand for two distinct reasons, and both are why this is a rule
    // rather than a note. `strategy.rs`'s own test fixture pairs `context_window: 0` with
    // `max_output_tokens: 0` as don't-care filler, which is the shape a hand-written
    // config acquires from copying an example; and an operator adding a TTS / image /
    // video model — none of which publishes a context window — has `0` as the natural
    // "not applicable" entry. The gate no longer
    // asks the window question for those payload kinds at all (see
    // `engine::util::estimate_input_tokens_pessimistic`), so this rule is not what makes
    // THEM work; it is what stops a `0` on a CHAT model being discovered one refused
    // request at a time.
    //
    // Same CHECKED-path caveat as Rule 5: `Gateway::new` and `update_config` validate
    // nothing by documented design, so this narrows where the value can enter rather than
    // making it unrepresentable.
    for (model_id, model) in models {
        if model.context_window == 0 {
            errors.push(format!(
                "model '{model_id}' has context_window 0 — a model that can hold no \
                 input is skipped for every request that carries any"
            ));
        }
    }

    // Rule 7: A model's pricing must be COMPARABLE.
    //
    // Same rule as the deserialization boundary — [`ModelPricing::validate`] — CALLED
    // rather than restated. SP-ROUTE-1 shipped a defect where a second derivation of one
    // value drifted from the first, so the rule lives in exactly one place and every site
    // asks it.
    //
    // A `NaN` makes the routing comparator intransitive (`sort_by` panics on that) and a
    // negative price sorts FIRST under `sort: price`, winning the cheapest slot with a
    // number that is not a price. Zero stays valid — it is an explicit price that
    // deliberately ties with `pricing: None` — and so does a large finite value.
    //
    // The boundary already refuses such a price in a config FILE, so this rule fires only
    // on a `GatewayConfig` assembled in code. Same CHECKED-path caveat as Rules 5 and 6:
    // `Gateway::new` and `update_config` validate nothing by documented design. The
    // production path is `Facade::build`, which drops the model instead (SP-ROUTE-1.1
    // Task 4).
    for (model_id, model) in models {
        if let Some(pricing) = &model.pricing
            && let Err(reason) = pricing.validate()
        {
            errors.push(format!("model '{model_id}' has unusable pricing: {reason}"));
        }
    }

    errors
}

/// Validate an already-assembled [`GatewayConfig`], returning a single
/// [`GatewayError::InvalidConfig`] carrying all discovered problems.
///
/// This is the checked counterpart to the unchecked `Gateway::new` /
/// `update_config` paths, reusing the exact same rules as [`GatewayBuilder`].
pub(crate) fn validate_config(config: &GatewayConfig) -> Result<(), GatewayError> {
    let errors = collect_validation_errors(&config.routers, &config.models, &config.chains);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(GatewayError::InvalidConfig(errors.join("; ")))
    }
}

/// Does this constraint catalog actually declare any limits? A tier that is
/// present but empty (no `quota`, no per-capability entries) enforces
/// nothing, so it must not force a store.
fn constraints_have_limits(constraints: &ConstraintsConfig) -> bool {
    fn tier_has_limits(tier: &TierConstraints) -> bool {
        !tier.quota.is_empty() || tier.per_capability.values().any(|v| !v.is_empty())
    }
    constraints.tiers.values().any(tier_has_limits)
        || constraints.default.as_ref().is_some_and(tier_has_limits)
}

/// The quota/store tie (gh#198): quota limits WITHOUT a store fail open —
/// the declared hard cap never engages — so the checked construction paths
/// refuse the pairing. No limits at all stays legal without a store (the
/// common store-less configuration). Checked ONLY where the store is known:
/// [`Gateway::try_new_with_store`](crate::engine::Gateway::try_new_with_store).
/// `Gateway::new` / `try_new` / `update_config` stay unchecked by documented
/// design (they never see the store), and there `reserve_quota` fails
/// closed at request time instead.
pub(crate) fn validate_quota_store_pair(
    constraints: &ConstraintsConfig,
    store: Option<&dyn crate::store::GatewayStore>,
) -> Result<(), GatewayError> {
    if store.is_none() && constraints_have_limits(constraints) {
        return Err(GatewayError::InvalidConfig(
            "quota constraints are configured but no GatewayStore will be attached — a hard \
             limit with nothing to enforce it against fails open silently; attach a store \
             (with_store / try_new_with_store) or remove the limits"
                .to_string(),
        ));
    }
    // gh#241 S12: a DOLLAR limit also needs a store that holds — the
    // soft check read-then-compares, so concurrent calls jointly
    // overshoot it. Refused here at the checked build site; the
    // request-time twin is `preflight_limits`.
    if let Some(store) = store
        && !store.enforces_hard_caps()
        && constraints_have_dollar_limits(constraints)
    {
        return Err(GatewayError::InvalidConfig(
            "a dollar (CostUsdMillis) quota limit requires a store that holds \
             reservations atomically — this GatewayStore does not; attach a holding \
             store or remove the dollar limits"
                .to_string(),
        ));
    }
    Ok(())
}

/// Whether any configured limit is dollar-denominated (gh#241 S12).
fn constraints_have_dollar_limits(constraints: &ConstraintsConfig) -> bool {
    fn tier_has_dollar(tier: &TierConstraints) -> bool {
        let any_dollar = |ls: &[crate::types::config::QuotaLimit]| {
            ls.iter()
                .any(|l| l.unit == crate::types::config::MeterUnit::CostUsdMillis)
        };
        any_dollar(&tier.quota) || tier.per_capability.values().any(|v| any_dollar(v))
    }
    constraints.tiers.values().any(tier_has_dollar)
        || constraints.default.as_ref().is_some_and(tier_has_dollar)
}

/// Fluent builder for constructing and validating a [`GatewayConfig`].
pub struct GatewayBuilder {
    routers: HashMap<String, RouterConfig>,
    models: HashMap<String, ModelConfig>,
    chains: HashMap<String, FallbackChainConfig>,
    constraints: ConstraintsConfig,
}

impl GatewayBuilder {
    pub fn new() -> Self {
        Self {
            routers: HashMap::new(),
            models: HashMap::new(),
            chains: HashMap::new(),
            constraints: ConstraintsConfig::default(),
        }
    }

    /// Add a router configuration.
    pub fn add_router(mut self, id: &str, config: RouterConfig) -> Self {
        self.routers.insert(id.to_string(), config);
        self
    }

    /// Add a model configuration (keyed by `config.id`).
    pub fn add_model(mut self, config: ModelConfig) -> Self {
        self.models.insert(config.id.clone(), config);
        self
    }

    /// Add a fallback chain configuration (keyed by `config.id`).
    pub fn add_chain(mut self, config: FallbackChainConfig) -> Self {
        self.chains.insert(config.id.clone(), config);
        self
    }

    /// Set the subscription/quota constraints (AUTH). Optional — defaults to an
    /// empty catalog (no enforcement).
    pub fn constraints(mut self, constraints: ConstraintsConfig) -> Self {
        self.constraints = constraints;
        self
    }

    /// Validate the current builder state, returning ALL errors found.
    pub fn validate(&self) -> Vec<String> {
        collect_validation_errors(&self.routers, &self.models, &self.chains)
    }

    /// Validate and build the [`GatewayConfig`].
    ///
    /// Returns `Err` with all validation errors if any rules fail.
    pub fn build(self) -> Result<GatewayConfig, Vec<String>> {
        let errors = self.validate();
        if !errors.is_empty() {
            return Err(errors);
        }

        Ok(GatewayConfig {
            routers: self.routers,
            models: self.models,
            chains: self.chains,
            constraints: self.constraints,
            panels: Default::default(),
            consensus: Default::default(),
        })
    }

    /// Reconstitute a builder from an existing [`GatewayConfig`].
    pub fn from_config(config: GatewayConfig) -> Self {
        Self {
            routers: config.routers,
            models: config.models,
            chains: config.chains,
            constraints: config.constraints,
        }
    }
}

impl Default for GatewayBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::capability::Capability;
    use crate::types::config::{
        ChainEntry, FallbackChainConfig, FallbackTrigger, ModelConfig, ModelPricing, RouterConfig,
    };
    use std::collections::HashMap;

    fn ollama_router() -> RouterConfig {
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

    fn gemma_model() -> ModelConfig {
        ModelConfig {
            id: "gemma3:27b".to_string(),
            api_model_id: None,
            provider: "ollama".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat, Capability::TextEmbed],
            context_window: 128000,
            max_output_tokens: 8192,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        }
    }

    #[test]
    fn builder_carries_constraints_into_config() {
        use crate::types::config::{
            ConstraintsConfig, MeterUnit, QuotaLimit, TierConstraints, Window,
        };
        let constraints = ConstraintsConfig {
            tiers: HashMap::from([(
                "free".to_string(),
                TierConstraints {
                    quota: vec![QuotaLimit {
                        unit: MeterUnit::Requests,
                        window: Window::Day,
                        limit: 100,
                    }],
                    per_capability: HashMap::new(),
                },
            )]),
            default: None,
            require_auth: false,
        };
        let config = GatewayBuilder::new()
            .add_router("ollama", ollama_router())
            .add_model(gemma_model())
            .constraints(constraints)
            .build()
            .expect("valid config");
        assert_eq!(config.constraints.tiers["free"].quota[0].limit, 100);
    }

    fn chat_chain() -> FallbackChainConfig {
        FallbackChainConfig {
            id: "chat_chain".to_string(),
            capability: Capability::TextChat,
            models: vec![ChainEntry {
                model: "gemma3:27b".to_string(),
                router: None,
                api_model_id: None,
                priority: 1,
                plane: Default::default(),
            }],
            fallback_triggers: vec![FallbackTrigger::RateLimit, FallbackTrigger::Timeout],
        }
    }

    #[test]
    fn valid_config_builds() {
        let result = GatewayBuilder::new()
            .add_router("ollama", ollama_router())
            .add_model(gemma_model())
            .add_chain(chat_chain())
            .build();

        assert!(result.is_ok());
        let config = result.unwrap();
        assert_eq!(config.routers.len(), 1);
        assert_eq!(config.models.len(), 1);
        assert_eq!(config.chains.len(), 1);
    }

    #[test]
    fn fails_with_no_routers() {
        let result = GatewayBuilder::new().add_model(gemma_model()).build();

        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.iter().any(|e| e.contains("no routers")));
    }

    #[test]
    fn fails_with_empty_router_url() {
        let mut router = ollama_router();
        router.url = String::new();

        let result = GatewayBuilder::new()
            .add_router("ollama", router)
            .add_model(gemma_model())
            .build();

        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.iter().any(|e| e.contains("empty URL")));
    }

    #[test]
    fn fails_with_dangling_model_ref_in_chain() {
        let bad_chain = FallbackChainConfig {
            id: "bad_chain".to_string(),
            capability: Capability::TextChat,
            models: vec![ChainEntry {
                model: "nonexistent".to_string(),
                router: None,
                api_model_id: None,
                priority: 1,
                plane: Default::default(),
            }],
            fallback_triggers: vec![],
        };

        let result = GatewayBuilder::new()
            .add_router("ollama", ollama_router())
            .add_model(gemma_model())
            .add_chain(bad_chain)
            .build();

        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("unknown model") && e.contains("nonexistent"))
        );
    }

    #[test]
    fn fails_with_model_missing_router() {
        let mut model = gemma_model();
        model.provider = "nonexistent".to_string();

        let result = GatewayBuilder::new()
            .add_router("ollama", ollama_router())
            .add_model(model)
            .build();

        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.iter().any(|e| e.contains("no corresponding router")));
    }

    /// A model that declares it can emit ZERO output tokens is not a model, and the
    /// validator used to accept it.
    ///
    /// It is not a hypothetical value: this repo's own fixtures write
    /// `max_output_tokens: 0` as a don't-care filler (`selection.rs`,
    /// `gates/capability.rs`, `strategy.rs`), so it is a shape a hand-written config can
    /// easily acquire, and nothing anywhere rejected it.
    ///
    /// The consequence is not merely cosmetic, which is why it is worth a rule of its
    /// own. `Gateway::min_max_output_tokens` is a `min` over the chain, so ONE such entry
    /// makes the whole chain's ceiling `Some(0)`, and the SP-DATA-5 budget clamp bounds
    /// every budgeted `Chat` request by that ceiling — emitting `max_tokens: Some(0)`,
    /// which providers reject outright. The failure shape is the one the clamp exists to
    /// avoid: a run that succeeds unbudgeted hard-fails the moment an operator sets
    /// `--budget-tokens`. The clamp's floor check cannot catch it either, because the
    /// floor runs BEFORE the ceiling (deliberately — a model whose own limit is genuinely
    /// small is not a budget problem) and so never sees this number.
    ///
    /// Rejected at config time rather than special-cased in the clamp because zero output
    /// is broken for every reader of the field, not just that one: `budget.rs`'s cost
    /// estimate is `max_output_tokens * output_per_1k / 1000`, which prices such a model
    /// at zero and makes it win any cheapest-first selection it enters.
    #[test]
    fn fails_with_a_model_that_can_emit_no_output() {
        let mut model = gemma_model();
        model.max_output_tokens = 0;

        let result = GatewayBuilder::new()
            .add_router("ollama", ollama_router())
            .add_model(model)
            .add_chain(chat_chain())
            .build();

        let errors = result.expect_err("a zero output limit is not a usable model");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("gemma3:27b") && e.contains("max_output_tokens")),
            "the error must name the model and the field: {errors:?}"
        );
    }

    /// A model whose `context_window` is ZERO cannot hold any request at all, and since
    /// SP-7a that is a REFUSAL rather than a number nobody reads.
    ///
    /// The exact shape of Rule 5, one field over. Before SP-7a `context_window` was read
    /// by `Gateway::min_context_window` alone — the SP-DATA-5 clamp's ceiling — where a
    /// zero merely produced a `saturating_sub` of 0 and the clamp's floor check refused a
    /// budgeted call. Now `ContextWindowGate` compares every request's estimate against
    /// it during SELECTION, so a zero window means every non-empty request to that model
    /// is skipped and, if it is the only candidate, terminally `AllGated` with a remedy
    /// ("route to a model with a larger context window") naming a lever the operator
    /// cannot pull — the model is not too small, the config is wrong.
    ///
    /// And it is a value a hand-written config acquires easily, for the same reason
    /// Rule 5 records: `strategy.rs`'s test fixture pairs `context_window: 0` with
    /// `max_output_tokens: 0` as don't-care filler, and an operator adding a TTS or image
    /// model — for which no context window is published — has `0` as the natural "not
    /// applicable" entry. The gate no longer asks
    /// the window question for those payload kinds (see
    /// `engine::util::estimate_input_tokens_pessimistic`), so `0` there is inert rather
    /// than fatal; this rule is what makes it inert on the CHAT path too, by refusing it
    /// at the door instead of at every request.
    #[test]
    fn fails_with_a_model_whose_context_window_is_zero() {
        let mut model = gemma_model();
        model.context_window = 0;

        let result = GatewayBuilder::new()
            .add_router("ollama", ollama_router())
            .add_model(model)
            .add_chain(chat_chain())
            .build();

        let errors = result.expect_err("a zero context window can hold no request");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("gemma3:27b") && e.contains("context_window")),
            "the error must name the model and the field: {errors:?}"
        );
    }

    /// A model's pricing must be COMPARABLE on the checked paths too.
    ///
    /// SP-ROUTE-1.1 Task 2 already refuses such a price at the deserialization
    /// boundary, so a config FILE can no longer carry one. A `GatewayConfig`
    /// assembled in code still can — which is why the bad price here is planted
    /// PROGRAMMATICALLY, after `build()`. That is the point of the rule: the
    /// checked entry points (`GatewayBuilder::build`, `Gateway::try_new`,
    /// `try_update_config`) must report the same problem the boundary does,
    /// by CALLING `ModelPricing::validate` rather than restating it.
    ///
    /// The green half of this test is load-bearing too: an explicit `Some(0.0)`
    /// is a valid price (it deliberately ties with `pricing: None` under
    /// `sort: price`), so a rule that swept up every `Some(_)` would be caught
    /// here rather than in production.
    #[test]
    fn validate_config_rejects_a_model_whose_pricing_cannot_be_compared() {
        let mut well_priced = gemma_model();
        well_priced.id = "well-priced".to_string();
        well_priced.pricing = Some(ModelPricing {
            input_per_1k: 0.0008,
            output_per_1k: 0.004,
            per_request: Some(0.0),
            cached_input_per_1k: None,
            cache_write_per_1k: None,
        });

        let mut config = GatewayBuilder::new()
            .add_router("ollama", ollama_router())
            .add_model(gemma_model())
            .add_model(well_priced)
            .build()
            .expect("comparable pricing — including an explicit zero — must still build");
        assert!(
            validate_config(&config).is_ok(),
            "a config whose prices are all comparable must pass"
        );

        config.models.get_mut("gemma3:27b").unwrap().pricing = Some(ModelPricing {
            input_per_1k: -0.001,
            output_per_1k: 0.004,
            per_request: None,
            cached_input_per_1k: None,
            cache_write_per_1k: None,
        });

        match validate_config(&config) {
            Err(GatewayError::InvalidConfig(msg)) => {
                assert!(msg.contains("gemma3:27b"), "must name the model: {msg}");
                assert!(msg.contains("input_per_1k"), "must name the field: {msg}");
                assert!(msg.contains("-0.001"), "must name the value: {msg}");
                assert!(
                    !msg.contains("well-priced"),
                    "must not blame the comparable model: {msg}"
                );
            }
            other => panic!("expected InvalidConfig, got {other:?}"),
        }
    }

    #[test]
    fn collects_all_errors() {
        // Empty URL router + dangling chain ref + model with missing router provider
        let mut bad_router = ollama_router();
        bad_router.url = String::new();

        let mut model = gemma_model();
        model.provider = "nonexistent".to_string();

        let bad_chain = FallbackChainConfig {
            id: "bad_chain".to_string(),
            capability: Capability::TextChat,
            models: vec![ChainEntry {
                model: "ghost".to_string(),
                router: None,
                api_model_id: None,
                priority: 1,
                plane: Default::default(),
            }],
            fallback_triggers: vec![],
        };

        let result = GatewayBuilder::new()
            .add_router("ollama", bad_router)
            .add_model(model)
            .add_chain(bad_chain)
            .build();

        assert!(result.is_err());
        let errors = result.unwrap_err();
        // At least 3 errors: empty URL, dangling chain ref, model missing router
        assert!(
            errors.len() >= 3,
            "Expected >= 3 errors, got {}: {:?}",
            errors.len(),
            errors
        );
    }

    #[test]
    fn from_config_roundtrip() {
        let original = GatewayBuilder::new()
            .add_router("ollama", ollama_router())
            .add_model(gemma_model())
            .add_chain(chat_chain())
            .build()
            .unwrap();

        let rebuilt = GatewayBuilder::from_config(original).build().unwrap();

        assert_eq!(rebuilt.routers.len(), 1);
        assert_eq!(rebuilt.models.len(), 1);
        assert_eq!(rebuilt.chains.len(), 1);
    }

    #[test]
    fn default_builder_is_empty() {
        // Exercises the Default impl (lines 107-108)
        let builder = GatewayBuilder::default();
        let errors = builder.validate();
        // Should have at least "no routers configured"
        assert!(errors.iter().any(|e| e.contains("no routers")));
    }

    #[test]
    fn validate_config_accepts_valid_and_rejects_invalid() {
        // A valid config passes.
        let valid = GatewayBuilder::new()
            .add_router("ollama", ollama_router())
            .add_model(gemma_model())
            .add_chain(chat_chain())
            .build()
            .unwrap();
        assert!(validate_config(&valid).is_ok());

        // An empty config fails with a single joined InvalidConfig error.
        match validate_config(&GatewayConfig::default()) {
            Err(GatewayError::InvalidConfig(msg)) => {
                assert!(msg.contains("no routers"), "unexpected message: {msg}");
            }
            other => panic!("Expected InvalidConfig, got: {other:?}"),
        }
    }

    #[test]
    fn validate_config_joins_all_errors() {
        // Config with a chain that references an unknown model AND a model
        // whose provider has no router — both problems surface in one message.
        let mut config = GatewayBuilder::new()
            .add_router("ollama", ollama_router())
            .add_model(gemma_model())
            .build()
            .unwrap();
        config.chains.insert(
            "bad".to_string(),
            FallbackChainConfig {
                id: "bad".to_string(),
                capability: Capability::TextChat,
                models: vec![ChainEntry {
                    model: "ghost".to_string(),
                    router: None,
                    api_model_id: None,
                    priority: 1,
                    plane: Default::default(),
                }],
                fallback_triggers: vec![],
            },
        );

        match validate_config(&config) {
            Err(GatewayError::InvalidConfig(msg)) => {
                assert!(msg.contains("unknown model") && msg.contains("ghost"));
            }
            other => panic!("Expected InvalidConfig, got: {other:?}"),
        }
    }
}
