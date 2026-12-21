//! Batteries-included composition root — one call to stand up a [`Gateway`]
//! with cloud providers registered (feature `cloud`) and the local provisioning
//! supervisor wired (feature `local`), over a single shared [`AdapterRegistry`].
//!
//! The low-level [`Gateway::new`] / [`Gateway::with_store`] /
//! [`Gateway::with_readiness`] stay public for hand-wiring; this builder is the
//! ergonomic default. Cloud adapters that need setup the builder can't do from
//! config alone (e.g. `bedrock`'s AWS SDK) are registered by the caller into the
//! shared [`FacadeBuilder::registry`] before [`FacadeBuilder::build`].

#[cfg(any(feature = "cloud", feature = "local"))]
use std::sync::Arc;

use crate::adapters::AdapterRegistry;
use crate::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
use crate::engine::Gateway;
use crate::types::config::GatewayConfig;
#[cfg(feature = "cloud")]
use crate::types::error::GatewayError;

#[cfg(feature = "local")]
use local_engine::{ProvisionPlan, ProvisioningSupervisor};
#[cfg(feature = "local")]
use std::collections::HashMap;

/// Fluent composition root. See the module docs.
pub struct FacadeBuilder {
    config: GatewayConfig,
    breaker: CircuitBreakerConfig,
    registry: AdapterRegistry,
    /// When `true`, [`Self::try_build`] fails if any router failed to build
    /// or any model was dropped; [`Self::build`] stays lenient (logs and
    /// skips) for backwards compatibility (gh#113). Never fails by default.
    strict: bool,
    #[cfg(feature = "local")]
    plans: HashMap<String, ProvisionPlan>,
    #[cfg(feature = "local")]
    max_concurrent_provisioning: usize,
}

/// What [`FacadeBuilder::build`] skipped while composing (gh#113): routers
/// whose adapters failed to build and models dropped for an uncomparable
/// price. Empty for a fully-wired build. [`FacadeBuilder::build`] only logs
/// these, so a production deploy can silently run partial — use
/// [`Facade::skipped`] or [`FacadeBuilder::try_build`] (with
/// [`FacadeBuilder::strict`]) to surface them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildSkipped {
    /// `"router '<id>': <error>"` entries, one per failed router.
    pub routers: Vec<String>,
    /// `"model '<id>': <reason>"` entries, one per dropped model.
    pub models: Vec<String>,
}

impl BuildSkipped {
    /// `None` when nothing was skipped (a fully-wired build).
    pub fn is_empty(&self) -> bool {
        self.routers.is_empty() && self.models.is_empty()
    }
}

/// The composed [`Gateway`], plus (feature `local`) the supervisor handle the
/// caller drives with `ensure`/`status` and whose `ProvisionHandle::events()`
/// it relays to clients.
pub struct Facade {
    /// The wired gateway — ready to `execute` / `execute_stream`.
    pub gateway: Gateway,
    /// Routers that failed to build and models dropped during composition.
    /// Empty for a fully-wired build (gh#113).
    pub skipped: BuildSkipped,
    /// The provisioning supervisor backing the gateway's readiness probe.
    #[cfg(feature = "local")]
    pub supervisor: Arc<ProvisioningSupervisor>,
}

impl FacadeBuilder {
    /// Start from a [`GatewayConfig`] (validate it yourself via
    /// [`GatewayBuilder`](crate::GatewayBuilder) or [`Gateway::try_new`] first if
    /// you want the checked path).
    pub fn new(config: GatewayConfig) -> Self {
        Self {
            config,
            breaker: CircuitBreakerConfig::default(),
            registry: AdapterRegistry::new(),
            strict: false,
            #[cfg(feature = "local")]
            plans: HashMap::new(),
            #[cfg(feature = "local")]
            max_concurrent_provisioning: 2,
        }
    }

    /// Fail [`Self::try_build`] when anything is skipped in [`Self::build`]
    /// (a router that failed to build, or a model dropped for an
    /// uncomparable price). [`Self::build`] stays lenient regardless
    /// (gh#113): production deploys that need loud misconfiguration set
    /// `strict` and call `try_build`.
    pub fn strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }

    /// Override the circuit-breaker policy (defaults to
    /// [`CircuitBreakerConfig::default`]).
    pub fn circuit_breaker(mut self, breaker: CircuitBreakerConfig) -> Self {
        self.breaker = breaker;
        self
    }

    /// The shared registry. Register any adapters the auto-wiring doesn't cover
    /// (e.g. `bedrock`, or custom routers) here before [`Self::build`]; the
    /// composed gateway dispatches to whatever ends up registered.
    pub fn registry(&self) -> &AdapterRegistry {
        &self.registry
    }

    /// Provisioning plans keyed by model id (feature `local`).
    #[cfg(feature = "local")]
    pub fn plans(mut self, plans: HashMap<String, ProvisionPlan>) -> Self {
        self.plans = plans;
        self
    }

    /// Cap on concurrent provisioning jobs (feature `local`; default 2).
    #[cfg(feature = "local")]
    pub fn max_concurrent_provisioning(mut self, n: usize) -> Self {
        self.max_concurrent_provisioning = n;
        self
    }

    /// Compose the gateway: register cloud providers from config (feature
    /// `cloud`), then wire the provisioning supervisor via
    /// [`Gateway::with_readiness`] (feature `local`), all over the one shared
    /// registry. Cloud adapters that fail to build (e.g. a missing key) are
    /// logged and skipped — construction never fails on a single bad router.
    /// What was skipped is on [`Facade::skipped`] (gh#113).
    pub async fn build(self) -> Facade {
        // `build` is lenient by design (backwards compatible); `try_build`
        // carries the strict variant. Both share one composition path via
        // `compose`, so they cannot diverge.
        self.compose().await
    }

    /// Strict composition: like [`Self::build`], but `Err(skipped)` when
    /// anything was skipped — enabled via [`Self::strict`] (or read
    /// [`Facade::skipped`] after the fact). Without `strict`, the same
    /// composition succeeds and reports the skips (gh#113).
    pub async fn try_build(self) -> Result<Facade, BuildSkipped> {
        let strict = self.strict;
        let facade = self.compose().await;
        if strict && !facade.skipped.is_empty() {
            Err(facade.skipped)
        } else {
            Ok(facade)
        }
    }

    /// Shared composition for [`Self::build`] / [`Self::try_build`].
    async fn compose(self) -> Facade {
        let mut skipped = BuildSkipped::default();
        #[cfg(feature = "cloud")]
        for (router, err) in register_cloud_from_config(&self.registry, &self.config).await {
            tracing::warn!(router = %router, error = %err, "cloud adapter not registered (skipped)");
            skipped.routers.push(format!("router '{router}': {err}"));
        }

        // A model whose price cannot be COMPARED is not safely routable, so drop
        // it. This is the production path — `Gateway::new` below is unchecked by
        // documented design, and `collect_validation_errors` guards only the
        // checked entry points — so without this a programmatically-assembled
        // `GatewayConfig` carrying a negative or non-finite price reaches routing
        // untouched. (A config FILE cannot: `ModelPricing`'s deserializer already
        // refuses one.)
        //
        // DROP rather than null its pricing. The tempting repair is
        // `model.pricing = None` — carry on without the bad price — and that is
        // the hazard, not the fix: `None` means FREE, `PriceStrategy`'s
        // `price_key` maps it to `0.0`, and free sorts FIRST, so "cleaning" a
        // broken price hands it the cheapest slot. It is the same reasoning
        // SP-ROUTE-1 used when it mapped a non-finite `PriceStrategy` key to
        // `+inf` rather than to zero. A chain still referencing a dropped model
        // reports `SkipReason::ModelNotFound`, which is `Structural` and surfaces
        // in the selection diagnostics — traceable, and it cannot silently win
        // anything.
        //
        // Matches the stance the facade already takes for a cloud router that
        // fails to build: logged at `warn`, skipped, construction still succeeds.
        // `build`'s signature is unchanged; it may simply build with fewer models.
        // Pinned by `pricing_tests::a_dropped_model_never_outranks_a_priced_one`.
        let mut config = self.config;
        // Collect the drop reasons beside the retain so they reach
        // `Facade::skipped` (gh#113) instead of dying in a warn log.
        let mut dropped_models: Vec<String> = Vec::new();
        config.models.retain(
            |id, model| match model.pricing.as_ref().map(|p| p.validate()) {
                Some(Err(reason)) => {
                    tracing::warn!(model = %id, error = %reason,
                        "model dropped: its pricing cannot be compared");
                    dropped_models.push(format!("model '{id}': {reason}"));
                    false
                }
                _ => true,
            },
        );
        skipped.models = dropped_models;

        let breaker = CircuitBreakerManager::new(self.breaker);
        let gateway = Gateway::new(config, self.registry.clone(), breaker);

        #[cfg(feature = "local")]
        {
            let supervisor = Arc::new(ProvisioningSupervisor::new(
                self.plans,
                self.max_concurrent_provisioning,
            ));
            let gateway = gateway.with_readiness(supervisor.clone());
            Facade {
                gateway,
                skipped,
                supervisor,
            }
        }
        #[cfg(not(feature = "local"))]
        {
            Facade { gateway, skipped }
        }
    }
}

/// Register the cloud adapter matching each router's adapter kind from config
/// — `RouterConfig::adapter`, defaulting to the router id (gh#201), so a
/// second router of the same kind (a second OpenAI-compatible endpoint)
/// wires under its own id. (`openrouter` gets both its OpenAI-wire chat
/// adapter and a System One decision adapter; `typesafe`, `cloudflare`,
/// `llamacpp`, `sglang` and `laya` are decision-only),
/// returning `(router, error)` for any that failed to build. `bedrock` (which
/// needs explicit AWS SDK setup) is a known kind the caller registers manually
/// via the shared registry — it is neither built nor reported skipped. A
/// router whose kind matches nothing is reported as a failure (it reaches
/// `Facade::skipped` and fails `strict` `try_build`); so is a fixed-id
/// adapter whose kind differs from the router id (it cannot register under
/// any id but its kind, so it cannot serve this router).
#[cfg(feature = "cloud")]
async fn register_cloud_from_config(
    registry: &AdapterRegistry,
    config: &GatewayConfig,
) -> Vec<(String, GatewayError)> {
    use crate::adapters::RegisterInto;
    use cloud_providers as cp;

    // Build then register an adapter, or bubble the build error.
    async fn reg<A: RegisterInto + 'static>(
        registry: &AdapterRegistry,
        built: Result<A, GatewayError>,
    ) -> Result<(), GatewayError> {
        registry.register(Arc::new(built?)).await;
        Ok(())
    }

    let mut failures = Vec::new();
    for (id, router) in &config.routers {
        // The adapter kind selects the wire; the router id is where the
        // adapter registers (the engine dispatches by router id). An absent
        // `adapter` means the kind IS the router id (pre-gh#201 configs).
        let kind = router.adapter.as_deref().unwrap_or(id.as_str());
        // Only the OpenAI-compatible and System One families can register
        // under a router id other than their kind. A fixed-id kind under a
        // different router id would register under the kind and leave the
        // router undispatched — report it instead of building it.
        let renamable = matches!(
            kind,
            "openai" | "openrouter" | "typesafe" | "llamacpp" | "sglang" | "laya"
        );
        if kind != "bedrock" && id.as_str() != kind && !renamable {
            failures.push((
                id.clone(),
                GatewayError::InvalidConfig(format!(
                    "adapter kind '{kind}' cannot be registered under router id '{id}'"
                )),
            ));
            continue;
        }
        let outcome: Option<Result<(), GatewayError>> = match kind {
            "anthropic" => Some(
                reg(
                    registry,
                    cp::anthropic::AnthropicAdapter::from_config(router),
                )
                .await,
            ),
            // Registers under the ROUTER id (gh#201): a second
            // OpenAI-compatible endpoint (`groq`, `azure`) dispatches
            // separately while speaking this wire.
            "openai" => Some(
                reg(
                    registry,
                    cp::openai::OpenAIAdapter::from_config_with_id(id, router),
                )
                .await,
            ),
            "gemini" => Some(reg(registry, cp::gemini::GeminiAdapter::from_config(router)).await),
            "grok" => Some(reg(registry, cp::grok::GrokAdapter::from_config(router)).await),
            "ollama" => Some(reg(registry, cp::ollama::OllamaAdapter::from_config(router)).await),
            "huggingface" => Some(
                reg(
                    registry,
                    cp::huggingface::HuggingFaceAdapter::from_config(router),
                )
                .await,
            ),
            "together" => {
                Some(reg(registry, cp::together::TogetherAdapter::from_config(router)).await)
            }
            "fal" => Some(reg(registry, cp::fal::FalAdapter::from_config(router)).await),
            "flux" => Some(reg(registry, cp::flux::FluxAdapter::from_config(router)).await),
            "kling" => Some(reg(registry, cp::kling::KlingAdapter::from_config(router)).await),
            "luma" => Some(reg(registry, cp::luma::LumaAdapter::from_config(router)).await),
            "runway" => Some(reg(registry, cp::runway::RunwayAdapter::from_config(router)).await),
            "stability" => Some(
                reg(
                    registry,
                    cp::stability::StabilityAdapter::from_config(router),
                )
                .await,
            ),
            "recraft" => {
                Some(reg(registry, cp::recraft::RecraftAdapter::from_config(router)).await)
            }
            "replicate" => Some(
                reg(
                    registry,
                    cp::replicate::ReplicateAdapter::from_config(router),
                )
                .await,
            ),
            // OpenRouter speaks the OpenAI wire for chat/embed and System One
            // for decisions — two adapters under one router id (SP-DEC-1).
            "openrouter" => Some(
                match reg(
                    registry,
                    cp::openai::OpenAIAdapter::from_config_with_id(id, router),
                )
                .await
                {
                    Ok(()) => {
                        reg(
                            registry,
                            cp::systemone::SystemOneAdapter::from_config_with_id(id, router),
                        )
                        .await
                    }
                    err => err,
                },
            ),
            "typesafe" => Some(
                reg(
                    registry,
                    cp::systemone::SystemOneAdapter::from_config_with_id(id, router),
                )
                .await,
            ),
            // SP-DEC-2: Cloudflare Workers AI (clef / clef-flash) and the
            // self-hosted System One servers — decision-only; a chat adapter the
            // caller registers under the same id lives in its own map, untouched.
            // SP-DEC-3: `laya` (laya-coreml-serve) is one more self-hosted id.
            "cloudflare" => Some(
                reg(
                    registry,
                    cp::cloudflare::CloudflareAdapter::from_config(router),
                )
                .await,
            ),
            "llamacpp" | "sglang" | "laya" => Some(
                reg(
                    registry,
                    cp::systemone::SystemOneAdapter::from_config_with_id(id, router),
                )
                .await,
            ),
            // A known kind the caller builds and registers manually (AWS SDK
            // setup): neither built here nor reported skipped.
            "bedrock" => None,
            _ => Some(Err(GatewayError::InvalidConfig(format!(
                "unknown adapter kind '{kind}'"
            )))),
        };
        if let Some(Err(e)) = outcome {
            failures.push((id.clone(), e));
        }
    }
    failures
}

#[cfg(all(test, feature = "local"))]
mod tests {
    use super::*;
    use crate::pruning::Availability;
    use crate::types::capability::Capability;
    use crate::types::config::{ChainEntry, FallbackChainConfig, ModelConfig, RouterConfig};
    use crate::types::error::GatewayError;
    use crate::types::request::{InferenceRequest, Message, MessageRole, Payload};
    use local_engine::{EnsureOpts, ScriptedPlan};

    fn router(enabled: bool) -> RouterConfig {
        RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: "http://localhost".to_string(),
            api_key_env: None,
            api_key: None,
            bearer_token: None,
            enabled,
            timeout_ms: None,
            headers: HashMap::new(),
        }
    }

    fn model(id: &str, provider: &str) -> ModelConfig {
        ModelConfig {
            id: id.to_string(),
            api_model_id: None,
            provider: provider.to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        }
    }

    /// Chain [m@local (provisioning), c1@cloudy (unavailable)].
    fn two_candidate_config() -> GatewayConfig {
        let routers = HashMap::from([
            ("local".to_string(), router(true)),
            ("cloudy".to_string(), router(true)),
        ]);
        let models = HashMap::from([
            ("m".to_string(), model("m", "local")),
            ("c1".to_string(), model("c1", "cloudy")),
        ]);
        let chains = HashMap::from([(
            "chat".to_string(),
            FallbackChainConfig {
                id: "chat".to_string(),
                capability: Capability::TextChat,
                models: vec![
                    ChainEntry {
                        model: "m".to_string(),
                        router: Some("local".to_string()),
                        api_model_id: None,
                        priority: 1,
                        plane: Default::default(),
                    },
                    ChainEntry {
                        model: "c1".to_string(),
                        router: Some("cloudy".to_string()),
                        api_model_id: None,
                        priority: 2,
                        plane: Default::default(),
                    },
                ],
                fallback_triggers: vec![],
            },
        )]);
        GatewayConfig {
            routers,
            models,
            chains,
            constraints: Default::default(),
            panels: Default::default(),
            consensus: Default::default(),
        }
    }

    fn chat_request_on_chain(chain: &str) -> InferenceRequest {
        InferenceRequest {
            capability: Capability::TextChat,
            model: None,
            router: None,
            chain: Some(chain.to_string()),
            payload: Payload::Chat {
                messages: vec![Message::text(MessageRole::User, "hi")],
                system: None,
                max_tokens: None,
                temperature: None,
                tools: Vec::new(),
                response_format: None,
                tool_choice: None,
                top_p: None,
                stop: Vec::new(),
                seed: None,
                cacheable: false,
                thinking: None,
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
    async fn facade_wires_readiness_probe_and_pruning() {
        // A plan that parks the model in `Downloading` (in-flight, never Ready).
        let plans = HashMap::from([(
            "m".to_string(),
            ProvisionPlan::Scripted(ScriptedPlan::new(vec![
                kernel::ProvisionPhase::Downloading {
                    done: 1,
                    total: Some(2),
                },
            ])),
        )]);

        let facade = FacadeBuilder::new(two_candidate_config())
            .plans(plans)
            .build()
            .await;

        // Kick provisioning: the model is now in-flight (Queued → Downloading).
        facade.supervisor.ensure("m", EnsureOpts::default());

        // No adapters are registered, so both candidates miss and the chain
        // exhausts — but the wired probe degrades the in-flight `m` to a terminal
        // ModelNotReady rather than AllAttemptsFailed. This proves `with_readiness`
        // was wired through the facade.
        match facade.gateway.execute(&chat_request_on_chain("chat")).await {
            Err(GatewayError::ModelNotReady { model, phase }) => {
                assert_eq!(model, "m");
                assert!(phase.is_in_flight());
            }
            other => panic!("expected ModelNotReady, got: {other:?}"),
        }

        // Pruning runs through the composed gateway: the judge marks the cloudy
        // router unavailable (no key), so its candidate is dropped with a warning.
        let warnings = facade
            .gateway
            .prune_unavailable(|router, _model| {
                if router == "cloudy" {
                    Availability::Unavailable {
                        reason: "no api key".to_string(),
                    }
                } else {
                    Availability::Pending
                }
            })
            .await;
        assert!(
            warnings
                .iter()
                .any(|w| w.router == "cloudy" && w.model == "c1"),
            "expected a warning for the pruned cloudy/c1 candidate, got: {warnings:?}"
        );
    }
}

// Cloud-path tests run under the default (`cloud`) feature set — the one the
// coverage job measures — exercising `register_cloud_from_config` + the
// non-`local` `build` branch.
#[cfg(all(test, feature = "cloud"))]
mod cloud_tests {
    use super::*;
    use crate::types::config::RouterConfig;
    use std::collections::HashMap;

    fn router() -> RouterConfig {
        RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: "https://example.test".to_string(),
            api_key_env: None,
            api_key: None,
            bearer_token: None,
            enabled: true,
            timeout_ms: None,
            headers: HashMap::new(),
        }
    }

    #[tokio::test]
    async fn build_registers_known_cloud_routers_and_skips_unknown() {
        // `openai` / `anthropic` are recognised (their `from_config` builds a
        // client without needing a key); an unrecognised router is skipped
        // (gh#201: recorded in `Facade::skipped`), not treated as a failure.
        let routers = HashMap::from([
            ("openai".to_string(), router()),
            ("anthropic".to_string(), router()),
            ("totally-unknown-router".to_string(), router()),
        ]);
        let config = GatewayConfig {
            routers,
            ..Default::default()
        };

        let facade = FacadeBuilder::new(config).build().await;
        let adapters = facade.gateway.list_adapters().await;

        assert!(
            adapters.iter().any(|a| a == "openai"),
            "openai should register, got {adapters:?}"
        );
        assert!(
            adapters.iter().any(|a| a == "anthropic"),
            "anthropic should register, got {adapters:?}"
        );
        assert!(
            !adapters.iter().any(|a| a == "totally-unknown-router"),
            "unknown router must be skipped, got {adapters:?}"
        );
        assert_eq!(
            facade.skipped.routers.len(),
            1,
            "the unmatched router must be recorded as skipped, got: {:?}",
            facade.skipped
        );
        assert!(
            facade.skipped.routers[0].contains("totally-unknown-router"),
            "the skip names the router: {:?}",
            facade.skipped.routers
        );
    }

    /// SP-DEC-1 T5: the System One routers come up with no manual wiring —
    /// `openrouter` for chat AND decisions, `typesafe` decision-only, and
    /// `ollama` gains decisions beside its chat/embed.
    #[tokio::test]
    async fn build_registers_decision_routers() {
        let routers = HashMap::from([
            ("openrouter".to_string(), router()),
            ("typesafe".to_string(), router()),
            ("ollama".to_string(), router()),
        ]);
        let builder = FacadeBuilder::new(GatewayConfig {
            routers,
            ..Default::default()
        });
        let registry = builder.registry().clone();
        builder.build().await;

        assert!(registry.decision("openrouter").await.is_some());
        assert!(registry.chat("openrouter").await.is_some());
        assert!(registry.decision("typesafe").await.is_some());
        assert!(
            registry.chat("typesafe").await.is_none(),
            "typesafe serves decisions only"
        );
        assert!(registry.decision("ollama").await.is_some());
        assert!(registry.chat("ollama").await.is_some());
    }

    /// SP-DEC-2 D6: Cloudflare Workers AI and the self-hosted System One
    /// servers come up decision-only, each wired to the RIGHT adapter — proven
    /// by calling it: `cloudflare` must speak the Workers AI dialect
    /// (`/run/@cf/cloudflare/<model>`, enveloped result), `llamacpp`/`sglang`
    /// plain System One (`/v1/systemone`). A chat adapter the caller registered
    /// under the same id (e.g. llama.cpp's /v1/chat/completions via an
    /// OpenAI-compatible adapter) is untouched — decisions live in their own map.
    #[tokio::test]
    async fn build_registers_the_sp_dec_2_decision_routers_decision_only() {
        use crate::types::decision::{DecisionQuestion, DecisionQuestions};
        use crate::types::io::DecisionRequest;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let answer = serde_json::json!({
            "model": "m",
            "answers": {"q": {"type": "noul", "noul": 0.5}},
            "usage": {"input_tokens": 1, "output_tokens": 0}
        });
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/client/v4/accounts/acct/ai/run/@cf/cloudflare/clef"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": answer, "success": true, "errors": [], "messages": []
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer.clone()))
            .expect(2)
            .mount(&server)
            .await;

        let at = |url: String| RouterConfig {
            adapter: None,
            url,
            ..router()
        };
        let cloudflare = at(format!("{}/client/v4/accounts/acct/ai", server.uri()));
        let self_hosted = at(server.uri());
        let routers = HashMap::from([
            ("cloudflare".to_string(), cloudflare.clone()),
            ("llamacpp".to_string(), self_hosted.clone()),
            ("sglang".to_string(), self_hosted.clone()),
        ]);
        let builder = FacadeBuilder::new(GatewayConfig {
            routers,
            ..Default::default()
        });
        let registry = builder.registry().clone();
        let callers_chat =
            Arc::new(cloud_providers::openai::OpenAIAdapter::with_id("llamacpp").unwrap());
        registry.register_chat(callers_chat).await;
        builder.build().await;

        let req = |model: &str| DecisionRequest {
            model: Some(model.into()),
            state: serde_json::json!("x"),
            questions: DecisionQuestions::from([(
                "q".to_string(),
                DecisionQuestion::Noul {
                    instructions: serde_json::json!("y?"),
                    criteria: None,
                },
            )]),
            images: vec![],
            keep_alive: None,
        };
        for (id, cfg, model) in [
            ("cloudflare", &cloudflare, "clef"),
            ("llamacpp", &self_hosted, "nimble-v3"),
            ("sglang", &self_hosted, "qwen"),
        ] {
            let adapter = registry
                .decision(id)
                .await
                .unwrap_or_else(|| panic!("{id} decides"));
            adapter
                .decide(cfg, &req(model))
                .await
                .unwrap_or_else(|e| panic!("{id} reached the wrong wire: {e}"));
        }
        assert!(registry.chat("cloudflare").await.is_none());
        assert!(registry.chat("sglang").await.is_none());
        assert!(
            registry.chat("llamacpp").await.is_some(),
            "the caller's own llamacpp chat adapter survives build()"
        );
    }

    /// SP-DEC-3 D1: `laya` comes up decision-only as a `SystemOneAdapter` —
    /// proven by calling it (plain `/v1/systemone`) and by its D2 behaviour,
    /// which only the `laya` id has: an image is refused before sending.
    #[tokio::test]
    async fn build_registers_laya_decision_only() {
        use crate::types::decision::{DecisionQuestion, DecisionQuestions};
        use crate::types::io::DecisionRequest;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "laya-rl-agent",
                "answers": {"q": {"type": "noul", "noul": 0.5}},
                "usage": {"input_tokens": 1, "output_tokens": 0}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let laya = RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: server.uri(),
            ..router()
        };
        let builder = FacadeBuilder::new(GatewayConfig {
            routers: HashMap::from([("laya".to_string(), laya.clone())]),
            ..Default::default()
        });
        let registry = builder.registry().clone();
        builder.build().await;

        let req = |images: Vec<String>| DecisionRequest {
            model: Some("english".into()),
            state: serde_json::json!("x"),
            questions: DecisionQuestions::from([(
                "q".to_string(),
                DecisionQuestion::Noul {
                    instructions: serde_json::json!("y?"),
                    criteria: None,
                },
            )]),
            images,
            keep_alive: None,
        };
        let adapter = registry.decision("laya").await.expect("laya decides");
        adapter
            .decide(&laya, &req(vec![]))
            .await
            .expect("laya speaks plain /v1/systemone");
        let err = adapter
            .decide(&laya, &req(vec!["iVBORw0KGgo=".into()]))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, GatewayError::InputRejected { adapter, message, .. }
                if adapter == "laya" && message.contains("does not read images")),
            "{err:?}"
        );
        assert!(registry.chat("laya").await.is_none(), "decision-only");
    }

    #[tokio::test]
    async fn build_with_no_routers_yields_a_gateway_with_no_adapters() {
        let facade = FacadeBuilder::new(GatewayConfig::default()).build().await;
        assert!(facade.gateway.list_adapters().await.is_empty());
    }

    #[tokio::test]
    async fn circuit_breaker_override_is_accepted() {
        // Exercises the builder override + the non-local `build` branch.
        let facade = FacadeBuilder::new(GatewayConfig::default())
            .circuit_breaker(CircuitBreakerConfig::default())
            .build()
            .await;
        assert!(!facade.gateway.is_configured().await);
    }

    /// gh#201: two routers sharing ONE adapter kind both wire under their own
    /// router ids and dispatch — a second OpenAI-compatible endpoint
    /// (`groq`, `azure`) is no longer unwireable.
    #[tokio::test]
    async fn two_routers_sharing_openai_kind_both_wire_and_dispatch() {
        use crate::types::io::ChatRequest;
        use crate::types::request::{Message, MessageRole};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server_a = MockServer::start().await;
        let server_b = MockServer::start().await;
        let canned = serde_json::json!({
            "choices": [{
                "message": {"content": "Hello from mock OpenAI!"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 12,
                "completion_tokens": 6,
                "total_tokens": 18
            }
        });
        for server in [&server_a, &server_b] {
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(ResponseTemplate::new(200).set_body_json(&canned))
                .expect(1)
                .mount(server)
                .await;
        }

        let groq = RouterConfig {
            url: server_a.uri(),
            api_key: Some("test-groq-key".to_string()),
            adapter: Some("openai".to_string()),
            plane: Default::default(),
            ..router()
        };
        let azure = RouterConfig {
            url: server_b.uri(),
            api_key: Some("test-azure-key".to_string()),
            adapter: Some("openai".to_string()),
            plane: Default::default(),
            ..router()
        };
        let routers = HashMap::from([
            ("groq".to_string(), groq.clone()),
            ("azure".to_string(), azure.clone()),
        ]);
        let builder = FacadeBuilder::new(GatewayConfig {
            routers,
            ..Default::default()
        });
        let registry = builder.registry().clone();
        let facade = builder.build().await;

        assert!(
            facade.skipped.is_empty(),
            "both shared-kind routers must wire, got: {:?}",
            facade.skipped
        );
        let adapters = facade.gateway.list_adapters().await;
        for id in ["groq", "azure"] {
            assert!(
                adapters.iter().any(|a| a == id),
                "router '{id}' must register under its own id, got {adapters:?}"
            );
        }

        let req = ChatRequest {
            model: Some("gpt-4o-mini".to_string()),
            messages: vec![Message::text(MessageRole::User, "hi")],
            system: None,
            max_tokens: Some(128),
            temperature: None,
            tools: Vec::new(),
            response_format: None,
            tool_choice: None,
            top_p: None,
            stop: Vec::new(),
            seed: None,
            cacheable: false,
            thinking: None,
        };
        for (id, cfg) in [("groq", &groq), ("azure", &azure)] {
            let adapter = registry
                .chat(id)
                .await
                .unwrap_or_else(|| panic!("router '{id}' must wire"));
            let resp = adapter
                .chat(cfg, &req)
                .await
                .unwrap_or_else(|e| panic!("router '{id}' must dispatch: {e}"));
            assert_eq!(
                resp.content.as_deref(),
                Some("Hello from mock OpenAI!"),
                "router '{id}' answered through the OpenAI wire"
            );
        }
    }

    /// gh#201: a router whose adapter kind matches nothing is recorded in
    /// `Facade::skipped`, and `try_build` fails it under `strict`.
    #[tokio::test]
    async fn unmatched_router_kind_is_skipped_and_strict_try_build_fails() {
        let routers = HashMap::from([("totally-unknown-router".to_string(), router())]);
        let config = GatewayConfig {
            routers,
            ..Default::default()
        };

        let facade = FacadeBuilder::new(config).build().await;
        assert_eq!(
            facade.skipped.routers.len(),
            1,
            "the unmatched router must be recorded as skipped, got: {:?}",
            facade.skipped
        );
        assert!(
            facade.skipped.routers[0].contains("totally-unknown-router"),
            "the skip names the router: {:?}",
            facade.skipped.routers
        );
        assert!(
            facade.skipped.routers[0].contains("unknown adapter kind"),
            "the skip names the unknown kind: {:?}",
            facade.skipped.routers
        );
        assert!(
            facade.gateway.list_adapters().await.is_empty(),
            "no adapter may register for an unmatched kind"
        );

        let routers = HashMap::from([("totally-unknown-router".to_string(), router())]);
        let config = GatewayConfig {
            routers,
            ..Default::default()
        };
        let err = FacadeBuilder::new(config)
            .strict(true)
            .try_build()
            .await
            .err()
            .expect("strict try_build must fail on an unwired router");
        assert_eq!(
            err.routers.len(),
            1,
            "strict Err carries the skips: {err:?}"
        );

        let routers = HashMap::from([("totally-unknown-router".to_string(), router())]);
        let config = GatewayConfig {
            routers,
            ..Default::default()
        };
        let facade = FacadeBuilder::new(config)
            .try_build()
            .await
            .expect("non-strict try_build stays lenient");
        assert_eq!(facade.skipped.routers.len(), 1);
    }

    /// gh#201: an adapter whose id is fixed (no per-router registration) cannot
    /// serve a router id that differs from its kind — that combination is
    /// recorded as skipped instead of silently registering under the kind id.
    #[tokio::test]
    async fn fixed_id_adapter_under_a_different_router_id_is_skipped() {
        let claude_alt = RouterConfig {
            adapter: Some("anthropic".to_string()),
            ..router()
        };
        let routers = HashMap::from([("claude-alt".to_string(), claude_alt)]);
        let config = GatewayConfig {
            routers,
            ..Default::default()
        };

        let facade = FacadeBuilder::new(config).build().await;
        assert_eq!(
            facade.skipped.routers.len(),
            1,
            "a fixed-id adapter under another router id must be skipped, got: {:?}",
            facade.skipped
        );
        assert!(
            facade.skipped.routers[0].contains("claude-alt"),
            "the skip names the router: {:?}",
            facade.skipped.routers
        );
        assert!(
            !facade
                .gateway
                .list_adapters()
                .await
                .iter()
                .any(|a| a == "anthropic"),
            "the adapter must not silently register under the kind id"
        );
    }
    /// Every adapter kind the facade builds declares that it presents the
    /// per-call credential (gh#240 S4) — including the SystemOne kinds and
    /// any kind an `openai_compat` macro generates. A key-reading adapter
    /// missed here would serve caller-keyed attempts on ambient auth.
    #[tokio::test]
    async fn every_adapter_the_facade_builds_presents_router_credentials() {
        // (router id == kind, capability map that holds it)
        let chat_kinds = [
            "anthropic",
            "openai",
            "gemini",
            "grok",
            "ollama",
            "huggingface",
            "together",
            "openrouter",
        ];
        let image_kinds = ["fal", "flux", "stability", "recraft", "replicate"];
        let video_kinds = ["kling", "luma", "runway"];
        let decision_kinds = ["cloudflare", "typesafe", "llamacpp", "sglang", "laya"];

        let mut routers = HashMap::new();
        for kind in chat_kinds
            .iter()
            .chain(image_kinds.iter())
            .chain(video_kinds.iter())
            .chain(decision_kinds.iter())
        {
            routers.insert(kind.to_string(), router());
        }
        let config = GatewayConfig {
            routers,
            models: HashMap::new(),
            chains: HashMap::new(),
            constraints: Default::default(),
            panels: Default::default(),
            consensus: Default::default(),
        };

        let facade = FacadeBuilder::new(config).build().await;
        assert!(
            facade.skipped.is_empty(),
            "every kind builds: {:?}",
            facade.skipped.routers
        );

        for kind in chat_kinds {
            let adapter = facade
                .gateway
                .adapters
                .chat(kind)
                .await
                .unwrap_or_else(|| panic!("facade registered a chat adapter for {kind}"));
            assert!(
                adapter.uses_router_credential(),
                "facade kind {kind} must declare it presents the per-call credential"
            );
        }
        for kind in image_kinds {
            let adapter = facade
                .gateway
                .adapters
                .image(kind)
                .await
                .unwrap_or_else(|| panic!("facade registered an image adapter for {kind}"));
            assert!(
                adapter.uses_router_credential(),
                "facade kind {kind} must declare it presents the per-call credential"
            );
        }
        for kind in decision_kinds {
            let adapter = facade
                .gateway
                .adapters
                .decision(kind)
                .await
                .unwrap_or_else(|| panic!("facade registered a decision adapter for {kind}"));
            assert!(
                adapter.uses_router_credential(),
                "facade kind {kind} must declare it presents the per-call credential"
            );
        }
        for kind in video_kinds {
            let adapter = facade
                .gateway
                .adapters
                .video(kind)
                .await
                .unwrap_or_else(|| panic!("facade registered a video adapter for {kind}"));
            assert!(
                adapter.uses_router_credential(),
                "facade kind {kind} must declare it presents the per-call credential"
            );
        }
    }
}

/// SP-ROUTE-1.1 Task 4 — the production path drops a model whose price cannot be
/// compared, and must NOT make it free.
///
/// Deliberately a plain `#[cfg(test)]` module rather than joining the
/// `#[cfg(all(test, feature = "local"))]` one above: that module is not compiled
/// by a default `cargo test`, so tests placed there would never run and would
/// guard nothing. This module compiles under every feature combination.
#[cfg(test)]
mod pricing_tests {
    use super::*;
    use crate::types::capability::Capability;
    use crate::types::config::{
        ChainEntry, FallbackChainConfig, ModelConfig, ModelPricing, RouterConfig,
    };
    use crate::types::error::GatewayError;
    use crate::types::request::{
        InferenceRequest, Message, MessageRole, Payload, RoutingPreferences, SortKey,
    };
    use std::collections::HashMap;

    /// A router whose id matches no well-known cloud provider, so
    /// `register_cloud_from_config` registers no adapter for it under the default
    /// `cloud` feature. Every candidate therefore fails with "no adapter
    /// registered" — which still records an `Attempt`, in the order the strategy
    /// produced.
    fn bench_router() -> RouterConfig {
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

    fn model(id: &str, pricing: Option<ModelPricing>) -> ModelConfig {
        ModelConfig {
            id: id.to_string(),
            api_model_id: None,
            provider: "bench".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        }
    }

    /// `good` is genuinely priced (`0.5`/1k output over a 1024-token ceiling ⇒ an
    /// estimate of ~0.512); `bad` carries a NEGATIVE price, which no config file
    /// can express since SP-ROUTE-1.1 Task 2 but a programmatic `GatewayConfig`
    /// still can — the exact input `Facade::build` is the last line against.
    ///
    /// The chain authors `good` FIRST (priority 1). That is deliberate: it means
    /// a passing AC5 cannot be explained by chain order alone — anything that
    /// puts `bad` in front had to be the price sort actively promoting it.
    fn config_with_a_bad_price() -> GatewayConfig {
        let models = HashMap::from([
            (
                "good".to_string(),
                model(
                    "good",
                    Some(ModelPricing {
                        input_per_1k: 0.5,
                        output_per_1k: 0.5,
                        per_request: None,
                        cached_input_per_1k: None,
                        cache_write_per_1k: None,
                    }),
                ),
            ),
            (
                "bad".to_string(),
                model(
                    "bad",
                    Some(ModelPricing {
                        input_per_1k: -1.0,
                        output_per_1k: -1.0,
                        per_request: None,
                        cached_input_per_1k: None,
                        cache_write_per_1k: None,
                    }),
                ),
            ),
        ]);
        let chains = HashMap::from([(
            "chat".to_string(),
            FallbackChainConfig {
                id: "chat".to_string(),
                capability: Capability::TextChat,
                models: vec![
                    ChainEntry {
                        model: "good".to_string(),
                        router: Some("bench".to_string()),
                        api_model_id: None,
                        priority: 1,
                        plane: Default::default(),
                    },
                    ChainEntry {
                        model: "bad".to_string(),
                        router: Some("bench".to_string()),
                        api_model_id: None,
                        priority: 2,
                        plane: Default::default(),
                    },
                ],
                fallback_triggers: vec![],
            },
        )]);
        GatewayConfig {
            routers: HashMap::from([("bench".to_string(), bench_router())]),
            models,
            chains,
            constraints: Default::default(),
            panels: Default::default(),
            consensus: Default::default(),
        }
    }

    fn price_sorted_chat_request() -> InferenceRequest {
        InferenceRequest {
            capability: Capability::TextChat,
            model: None,
            router: None,
            chain: Some("chat".to_string()),
            payload: Payload::Chat {
                messages: vec![Message::text(MessageRole::User, "hi")],
                system: None,
                max_tokens: None,
                temperature: None,
                tools: Vec::new(),
                response_format: None,
                tool_choice: None,
                top_p: None,
                stop: Vec::new(),
                seed: None,
                cacheable: false,
                thinking: None,
            },
            budget: None,
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: true,
            credentials: Default::default(),
            credential_policy: Default::default(),
            routing: Some(RoutingPreferences {
                sort: Some(SortKey::Price),
                ..Default::default()
            }),
            correlation_id: None,
            timeout_ms: None,
            session_id: None,
            project_id: None,
        }
    }

    /// AC4 — a programmatically-constructed bad price does not reach routing.
    ///
    /// The facade drops the model and still builds, matching how it already logs
    /// and skips a cloud router that fails to construct. Its signature is
    /// unchanged: `build` still returns `Facade`, not `Result`.
    #[tokio::test]
    async fn the_facade_drops_a_model_whose_pricing_cannot_be_compared() {
        let facade = FacadeBuilder::new(config_with_a_bad_price()).build().await;

        let models = facade
            .gateway
            .list_models()
            .await
            .expect("the facade must still build and serve");
        let ids: Vec<String> = models
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_string())
            .collect();

        assert!(
            !ids.contains(&"bad".to_string()),
            "the unusable model must be dropped: {ids:?}"
        );
        assert!(
            ids.contains(&"good".to_string()),
            "and the rest must survive: {ids:?}"
        );
    }

    /// AC5 — the SHARP one. A dropped model must not come back as FREE.
    ///
    /// `pricing: None` means free, `price_key` maps it to `0.0`, and free sorts
    /// FIRST — so "repairing" a bad price by nulling it would hand it the
    /// cheapest slot. That is the exact hazard SP-ROUTE-1 avoided when it chose
    /// `+inf` over `0.0` for a non-finite `PriceStrategy` key.
    ///
    /// The observable is the walk order the engine actually attempted, read off
    /// `AllAttemptsFailed::attempts_detail` (no adapter is registered for the
    /// `bench` router, so every candidate is attempted and recorded in strategy
    /// order). Three outcomes are distinguishable:
    ///
    /// - drop (correct): `bad` is not a model at all, the chain entry skips as
    ///   `ModelNotFound`, and the order is `["good"]`;
    /// - `pricing = None` (the tempting repair): `bad` is free, sorts ahead of
    ///   `good`'s 0.512, order is `["bad", "good"]`;
    /// - no handling at all: `bad`'s negative estimate also sorts first, order is
    ///   `["bad", "good"]`.
    ///
    /// Every other test in this slice fails when the feature is ABSENT. This one
    /// fails when the feature is implemented the WRONG way, which is why it
    /// exists.
    #[tokio::test]
    async fn a_dropped_model_never_outranks_a_priced_one() {
        let facade = FacadeBuilder::new(config_with_a_bad_price()).build().await;

        let order: Vec<String> = match facade.gateway.execute(&price_sorted_chat_request()).await {
            Err(GatewayError::AllAttemptsFailed {
                attempts_detail, ..
            }) => attempts_detail.iter().map(|a| a.model.clone()).collect(),
            other => {
                panic!("expected AllAttemptsFailed carrying the walk order, got: {other:?}")
            }
        };

        assert_eq!(
            order,
            vec!["good".to_string()],
            "the dropped model must be absent, not free-and-first"
        );
    }
}
