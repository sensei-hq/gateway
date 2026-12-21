use super::*;
use crate::adapters::noop::NoopAdapter;
use crate::circuit_breaker::CircuitBreakerConfig;
use crate::gates::RouterHealthRead;
use crate::store::InMemoryStore;
use crate::types::capability::Capability;
use crate::types::config::{
    ChainEntry, ConstraintsConfig, FallbackChainConfig, FallbackTrigger, GatewayConfig, MeterUnit,
    ModelConfig, ModelPricing, QuotaLimit, RouterConfig, TierConstraints, Window,
};
use crate::types::cost::TokenUsage;
use crate::types::request::{AuthContext, Message, MessageContent, MessageRole, Payload};
use std::collections::HashMap;
use std::sync::Arc;

use crate::test_support::noop_chat_chain;

pub(super) fn test_config_with_noop() -> GatewayConfig {
    let mut routers = HashMap::new();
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

    let mut models = HashMap::new();
    models.insert(
        "noop".to_string(),
        ModelConfig {
            id: "noop".to_string(),
            api_model_id: None,
            provider: "noop".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat, Capability::TextEmbed],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );

    let mut chains = HashMap::new();
    chains.insert("chat_chain".to_string(), noop_chat_chain());

    GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    }
}

pub(super) fn test_gateway() -> Gateway {
    let config = test_config_with_noop();
    let adapters = AdapterRegistry::new();
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());

    Gateway::new(config, adapters, cb)
}

pub(super) async fn register_noop(gw: &Gateway) {
    use crate::adapters::RegisterInto;
    // NoopAdapter implements every capability trait + RegisterInto, so this
    // lands it in all six capability maps in one call.
    Arc::new(NoopAdapter).register_into(&gw.adapters).await;
}

pub(super) fn chat_request() -> InferenceRequest {
    InferenceRequest {
        capability: Capability::TextChat,
        model: None,
        router: None,
        chain: None,
        payload: Payload::Chat {
            messages: vec![Message::text(MessageRole::User, "Hello, world!")],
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

/// A GatewayConfig with a single "priced" router+model (`TextChat`, no
/// chain, priced at $0.0008/1k input and $0.004/1k output), shared by the
/// tests that assert on `Cost::from_usage x pricing` / persisted spend.
pub(super) fn priced_gateway_config() -> GatewayConfig {
    let mut routers = HashMap::new();
    routers.insert(
        "priced".to_string(),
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
    let mut models = HashMap::new();
    models.insert(
        "priced".to_string(),
        ModelConfig {
            id: "priced".to_string(),
            api_model_id: None,
            provider: "priced".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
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
        },
    );
    GatewayConfig {
        routers,
        models,
        chains: HashMap::new(),
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    }
}

/// A chat request pinned directly at the "priced" router/model (no chain).
pub(super) fn priced_chat_request() -> InferenceRequest {
    InferenceRequest {
        capability: Capability::TextChat,
        model: Some("priced".to_string()),
        router: Some("priced".to_string()),
        chain: None,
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

/// Chat adapter that reports a fixed, non-trivial token usage (1000 in /
/// 500 out), so callers can assert cost = usage x pricing (or persisted
/// spend) without a live provider.
pub(super) struct UsageAdapter;
impl crate::adapters::capability::Model for UsageAdapter {
    fn id(&self) -> &str {
        "priced"
    }
}
#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for UsageAdapter {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        Ok(crate::types::io::ChatResponse {
            content: Some("ok".to_string()),
            tool_calls: Vec::new(),
            usage: Some(TokenUsage {
                input_tokens: 1000,
                output_tokens: 500,
                total_tokens: 1500,
                cached_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            }),
            model: Some("priced".to_string()),
            finish_reason: None,
            degraded: false,
        })
    }
}

/// gh#208 — a `RerankModel` adapter returning a deterministic ranking:
/// score decreases with index, so the ranked order is the input order.
pub(super) struct FakeReranker {
    pub(super) id: String,
}

impl crate::adapters::capability::Model for FakeReranker {
    fn id(&self) -> &str {
        &self.id
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::RerankModel for FakeReranker {
    async fn rerank(
        &self,
        _cfg: &RouterConfig,
        req: &crate::types::io::RerankRequest,
    ) -> Result<crate::types::io::RerankResponse, GatewayError> {
        Ok(crate::types::io::RerankResponse {
            ranked: req
                .documents
                .iter()
                .enumerate()
                .map(|(index, _)| crate::types::io::RerankedDocument {
                    index,
                    score: 1.0 - index as f64,
                })
                .collect(),
            usage: None,
            degraded: false,
        })
    }
}

/// gh#208 — `Capability::TextRerank` dispatches through the registered
/// `RerankModel` adapter and lands its ranking on `InferenceResponse`.
#[tokio::test]
async fn execute_dispatches_rerank_through_the_registered_adapter() {
    let mut config = test_config_with_noop();
    config.routers.insert(
        "rerank".to_string(),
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
    config.models.insert(
        "rerank".to_string(),
        ModelConfig {
            id: "rerank".to_string(),
            api_model_id: None,
            provider: "rerank".to_string(),
            family: None,
            capabilities: vec![Capability::TextRerank],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );
    let gw = Gateway::new(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    gw.adapters
        .register_rerank(Arc::new(FakeReranker {
            id: "rerank".to_string(),
        }))
        .await;

    let request = InferenceRequest {
        capability: Capability::TextRerank,
        model: Some("rerank".to_string()),
        router: Some("rerank".to_string()),
        chain: None,
        payload: Payload::Rerank {
            query: "cats".into(),
            documents: vec!["dogs".into(), "cats".into(), "birds".into()],
            top_n: None,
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
    };
    let response = gw.execute(&request).await.unwrap();
    assert!(response.success);
    let ranked = response.reranked.expect("ranked docs on the response");
    assert_eq!(ranked.len(), 3);
    assert_eq!(ranked[0].index, 0);
    assert!(response.content.is_none(), "rerank carries no chat content");
}

/// gh#208 — a rerank request on a router with NO registered rerank adapter is
/// a no-adapter miss, not an `Unsupported` for the capability: the capability
/// is real, the adapter is merely absent.
#[tokio::test]
async fn rerank_without_adapter_is_a_miss_not_unsupported() {
    let mut config = test_config_with_noop();
    config.models.insert(
        "rerank".to_string(),
        ModelConfig {
            id: "rerank".to_string(),
            api_model_id: None,
            provider: "noop".to_string(),
            family: None,
            capabilities: vec![Capability::TextRerank],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );
    let gw = Gateway::new(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    let request = InferenceRequest {
        capability: Capability::TextRerank,
        model: Some("rerank".to_string()),
        router: Some("noop".to_string()),
        chain: None,
        payload: Payload::Rerank {
            query: "cats".into(),
            documents: vec!["cats".into()],
            top_n: None,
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
    };
    let err = gw.execute(&request).await.unwrap_err();
    assert!(
        !matches!(err, GatewayError::Unsupported { .. }),
        "a real capability with no adapter must not report Unsupported: {err:?}"
    );
}

// Adapter that records the model it receives via `chat`, so we can assert the
// engine injects the chain-selected api_model_id rather than passing None.
pub(super) struct RecordingAdapter {
    pub(super) seen_model: Arc<std::sync::Mutex<Option<String>>>,
}

impl crate::adapters::capability::Model for RecordingAdapter {
    fn id(&self) -> &str {
        "noop"
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for RecordingAdapter {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        *self.seen_model.lock().unwrap() = req.model.clone();
        Ok(crate::types::io::ChatResponse {
            content: Some("ok".to_string()),
            tool_calls: Vec::new(),
            usage: None,
            model: req.model.clone(),
            finish_reason: None,
            degraded: false,
        })
    }

    async fn chat_stream(
        &self,
        _cfg: &RouterConfig,
        req: &crate::types::io::ChatRequest,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<Item = Result<crate::types::request::StreamChunk, GatewayError>>
                    + Send,
            >,
        >,
        GatewayError,
    > {
        *self.seen_model.lock().unwrap() = req.model.clone();
        let done = crate::types::request::StreamChunk {
            content: String::new(),
            finish_reason: Some("stop".to_string()),
            usage: None,
            tool_calls: Vec::new(),
        };
        Ok(Box::pin(futures::stream::iter(vec![Ok(done)])))
    }
}

#[tokio::test]
async fn chain_selection_injects_resolved_api_model_id() {
    // Model whose api_model_id ("noop-v2") differs from its registry id
    // ("noop"); the chain entry leaves api_model_id None so it must resolve
    // from the model config. The caller pins no model.
    let mut routers = HashMap::new();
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
    let mut models = HashMap::new();
    models.insert(
        "noop".to_string(),
        ModelConfig {
            id: "noop".to_string(),
            api_model_id: Some("noop-v2".to_string()),
            provider: "noop".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );
    let mut chains = HashMap::new();
    chains.insert(
        "chat_chain".to_string(),
        FallbackChainConfig {
            id: "chat_chain".to_string(),
            capability: Capability::TextChat,
            models: vec![ChainEntry {
                model: "noop".to_string(),
                router: Some("noop".to_string()),
                api_model_id: None,
                priority: 1,
                plane: Default::default(),
            }],
            fallback_triggers: vec![],
        },
    );
    let config = GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);

    let seen_model = Arc::new(std::sync::Mutex::new(None));
    gw.adapters
        .register_chat(Arc::new(RecordingAdapter {
            seen_model: seen_model.clone(),
        }))
        .await;

    let request = InferenceRequest {
        capability: Capability::TextChat,
        model: None,
        router: None,
        chain: Some("chat_chain".to_string()),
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
    };
    gw.execute(&request).await.unwrap();

    assert_eq!(
        seen_model.lock().unwrap().clone(),
        Some("noop-v2".to_string()),
        "adapter should receive the chain-resolved api_model_id, not None or a default"
    );
}

/// The `noop` config with the model's provider-facing id ("noop-v2") set apart
/// from its registry id ("noop"), so a test can tell which of the two reached
/// the adapter.
pub(super) fn aliased_noop_config() -> GatewayConfig {
    let mut config = test_config_with_noop();
    config
        .models
        .get_mut("noop")
        .expect("the noop model is configured")
        .api_model_id = Some("noop-v2".to_string());
    config
}

/// A direct request for the aliased `noop` model on the `noop` router.
pub(super) fn direct_aliased_noop_request() -> InferenceRequest {
    let mut request = chat_request();
    request.router = Some("noop".to_string());
    request.model = Some("noop".to_string());
    request
}

/// gh#241 I0: the model that is priced, held and attributed is the model that
/// is sent. Without a router a request that names a chain AND a model walks the
/// chain, so the model it names is one the walk neither selected nor priced.
/// Refused at both entry points, before any provider call.
#[tokio::test]
async fn a_chain_request_cannot_pin_a_different_model() {
    use std::sync::atomic::Ordering;

    let mut config = test_config_with_noop();
    config.chains.insert(
        "cheap".to_string(),
        one_model_chain("cheap", "noop", "noop"),
    );
    let (gw, hits) = counting_gateway(config).await;

    let names_both = |err: &GatewayError| {
        matches!(
            err,
            GatewayError::InvalidRequest { message }
                if message.contains("`chain`") && message.contains("`model`")
        )
    };

    let mut request = chat_request();
    request.chain = Some("cheap".to_string());
    request.model = Some("dear-id".to_string());

    let err = match gw.execute(&request).await {
        Ok(response) => panic!("execute served a chain request that pins a model: {response:?}"),
        Err(err) => err,
    };
    assert!(
        names_both(&err),
        "execute must refuse chain + model as InvalidRequest: {err:?}"
    );

    let stream_err = stream_refusal(&gw, &request).await;
    assert!(
        names_both(&stream_err),
        "execute_stream must refuse chain + model as InvalidRequest: {stream_err:?}"
    );

    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a refused request must never reach a provider"
    );
}

/// The other half of the rule above. A `router` beside the pair is a direct
/// request: selection resolves `router` + `model` and never reads the chain, so
/// the model priced is already the model sent (gh#241 I0) and there is nothing
/// to refuse. The provider is asked for that candidate's `api_model_id`, on
/// either entry point.
#[tokio::test]
async fn a_router_beside_a_chain_and_a_model_is_served_as_a_direct_pair() {
    let mut config = quorum_config(&[]);
    config
        .models
        .get_mut("m-qwen")
        .expect("the qwen model is configured")
        .api_model_id = Some("qwen-v2".to_string());
    let gw = gw_from(config);
    let seen_model = Arc::new(std::sync::Mutex::new(None));
    gw.adapters
        .register_chat(Arc::new(RecordingAdapter {
            seen_model: seen_model.clone(),
        }))
        .await;

    // The chain names m-gemma; the direct pair names m-qwen.
    let mut request = chat_request();
    request.router = Some("noop".to_string());
    request.model = Some("m-qwen".to_string());
    request.chain = Some("c-gemma".to_string());

    let response = gw
        .execute(&request)
        .await
        .expect("execute serves router + model as a direct pair, whatever the chain");
    assert_eq!(
        response.model.as_deref(),
        Some("m-qwen"),
        "the direct pair is served, not the chain's candidate"
    );
    assert_eq!(
        seen_model.lock().unwrap().take(),
        Some("qwen-v2".to_string()),
        "execute sends the direct candidate's api_model_id"
    );

    let events = collect_stream(&gw, &request).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Done { .. })),
        "execute_stream serves the direct pair too: {events:?}"
    );
    assert_eq!(
        seen_model.lock().unwrap().take(),
        Some("qwen-v2".to_string()),
        "execute_stream sends the direct candidate's api_model_id"
    );
}

/// gh#241 I0, direct tier: selection resolves the candidate's `api_model_id`
/// and prices that model, so that id — not the registry key the caller named —
/// is what the provider must be asked for.
#[tokio::test]
async fn a_direct_request_sends_the_resolved_api_model_id() {
    let gw = gw_from(aliased_noop_config());
    let seen_model = Arc::new(std::sync::Mutex::new(None));
    gw.adapters
        .register_chat(Arc::new(RecordingAdapter {
            seen_model: seen_model.clone(),
        }))
        .await;

    let response = gw.execute(&direct_aliased_noop_request()).await.unwrap();

    assert_eq!(
        seen_model.lock().unwrap().clone(),
        Some("noop-v2".to_string()),
        "the adapter must receive the candidate's api_model_id, not the registry id"
    );
    assert_eq!(
        response.model.as_deref(),
        Some("noop"),
        "the response still names the model by its registry id"
    );
}

/// The streaming half of [`a_direct_request_sends_the_resolved_api_model_id`]:
/// `execute_stream` resolves the outbound model on its own code path.
#[tokio::test]
async fn a_direct_stream_sends_the_resolved_api_model_id() {
    let gw = gw_from(aliased_noop_config());
    let seen_model = Arc::new(std::sync::Mutex::new(None));
    gw.adapters
        .register_chat(Arc::new(RecordingAdapter {
            seen_model: seen_model.clone(),
        }))
        .await;

    let events = collect_stream(&gw, &direct_aliased_noop_request()).await;

    assert!(
        matches!(events.last(), Some(StreamEvent::Done { .. })),
        "the stream should finish: {events:?}"
    );
    assert_eq!(
        seen_model.lock().unwrap().clone(),
        Some("noop-v2".to_string()),
        "the adapter must receive the candidate's api_model_id, not the registry id"
    );
}

// --- The request checks, at every entry point ---
//
// What each entry point does with a request that is wrong before any candidate
// is looked at: a malformed decision payload, a payload of the wrong kind, two
// orderings, a chain beside a model. `execute` and `execute_stream` refuse it
// themselves; a panel and a
// consensus never judge the request they are handed, only the requests they
// build for their legs.
//
// The three workflow tests at the end of this block characterise 0.16
// behaviour so that a change to it is seen. They are not a contract the 0.17.0
// work keeps: gh#241 S17 refuses an anonymous panel as a whole, gh#239 S10
// refuses a panel's bad schema once and a consensus's `response_format`, and
// gh#240 S8 and gh#241 S18 make a consensus read its caller from the request.
// Those slices extend or rewrite these tests.

/// Both orderings at once, the pair `engine::util::validate_routing` refuses.
pub(super) fn two_orderings() -> crate::types::request::RoutingPreferences {
    use crate::types::request::{CandidateRef, Ranking, RoutingPreferences};
    let noop = vec![CandidateRef {
        router: None,
        model: Some("noop".to_string()),
    }];
    RoutingPreferences {
        order: Some(noop.clone()),
        ranking: Some(Ranking {
            category: "test".to_string(),
            preferred: noop,
            source: None,
        }),
        ..Default::default()
    }
}

/// A decision payload with no questions, which `validate_decision` refuses.
pub(super) fn decision_without_questions() -> Payload {
    Payload::Decision {
        state: serde_json::json!("a ticket"),
        questions: Default::default(),
        images: Vec::new(),
        keep_alive: None,
    }
}

pub(super) fn refuses_the_decision(err: &GatewayError) -> bool {
    matches!(
        err,
        GatewayError::InvalidRequest { message } if message.contains("decision `questions`")
    )
}

pub(super) fn refuses_two_orderings(err: &GatewayError) -> bool {
    matches!(
        err,
        GatewayError::InvalidRequest { message }
            if message.contains("`order`") && message.contains("`ranking`")
    )
}

/// The setup error `execute_stream` returns for `request`; panics if a stream
/// opens instead.
pub(super) async fn stream_refusal(gw: &Gateway, request: &InferenceRequest) -> GatewayError {
    match gw.execute_stream(request).await {
        Ok(_) => panic!("execute_stream opened a stream for a request it must refuse"),
        Err(err) => err,
    }
}

/// `config` served by one chat adapter on the `noop` router that counts every
/// provider call it receives.
pub(super) async fn counting_gateway(
    config: GatewayConfig,
) -> (Gateway, Arc<std::sync::atomic::AtomicUsize>) {
    let gw = gw_from(config);
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "noop".to_string(),
            hits: hits.clone(),
        }))
        .await;
    (gw, hits)
}

/// [`quorum_config`] with its debate panel registered as `board` and a
/// judge-less consensus over that panel registered as `debate`.
pub(super) fn workflow_config() -> GatewayConfig {
    use crate::types::config::{ConsensusConfig, RoleSpec};

    let mut config = quorum_config(&[]);
    config.panels.insert("board".to_string(), debate_panel());
    config.consensus.insert(
        "debate".to_string(),
        ConsensusConfig {
            id: "debate".to_string(),
            capability: Capability::TextChat,
            panel: debate_panel(),
            synthesizer: RoleSpec {
                chain: "c-synth".to_string(),
                system_prompt: None,
            },
            judge: None,
            judge_quorum: None,
        },
    );
    config
}

#[tokio::test]
async fn two_orderings_are_refused_at_both_call_entry_points() {
    use std::sync::atomic::Ordering;

    let (gw, hits) = counting_gateway(test_config_with_noop()).await;
    let mut request = chat_request();
    request.routing = Some(two_orderings());

    let err = gw
        .execute(&request)
        .await
        .expect_err("execute must refuse two orderings");
    assert!(refuses_two_orderings(&err), "execute: {err:?}");

    let err = stream_refusal(&gw, &request).await;
    assert!(refuses_two_orderings(&err), "execute_stream: {err:?}");

    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a refused request must never reach a provider"
    );
}

/// A request wrong in more than one way reports ONE of its faults, and which
/// one is part of the contract: the decision payload, then the payload's kind,
/// then the orderings, then the chain beside a model.
#[tokio::test]
async fn a_request_wrong_in_several_ways_reports_the_earliest_check() {
    let (gw, _hits) = counting_gateway(test_config_with_noop()).await;

    let mut request = chat_request();
    request.chain = Some("chat_chain".to_string());
    request.model = Some("noop".to_string());
    request.routing = Some(two_orderings());

    let err = gw
        .execute(&request)
        .await
        .expect_err("execute must refuse the request");
    assert!(
        refuses_two_orderings(&err),
        "execute reports the orderings ahead of chain + model: {err:?}"
    );
    let err = stream_refusal(&gw, &request).await;
    assert!(
        refuses_two_orderings(&err),
        "execute_stream reports the orderings ahead of chain + model: {err:?}"
    );

    let [(_, embed), _] = payloads_a_chat_capability_does_not_take();
    request.payload = embed;
    let err = gw
        .execute(&request)
        .await
        .expect_err("execute must refuse the request");
    assert!(
        refuses_the_payload_kind(&err),
        "execute reports the payload's kind ahead of the orderings: {err:?}"
    );
    let err = stream_refusal(&gw, &request).await;
    assert!(
        refuses_the_payload_kind(&err),
        "execute_stream reports the payload's kind ahead of the orderings: {err:?}"
    );

    // A malformed decision under a chat capability is also the wrong kind of
    // payload. What is wrong inside it is reported first.
    request.payload = decision_without_questions();
    let err = gw
        .execute(&request)
        .await
        .expect_err("execute must refuse the request");
    assert!(
        refuses_the_decision(&err),
        "execute reports the decision payload ahead of its kind: {err:?}"
    );
}

/// A malformed decision payload is the caller's fault on either entry point.
/// `execute_stream` has to say so before a stream exists, and ahead of the
/// orderings and the chain beside a model, exactly as `execute` does; opening
/// a stream that can only end in an error tells the caller nothing about what
/// to fix.
#[tokio::test]
async fn a_malformed_decision_is_refused_before_a_stream_opens() {
    use std::sync::atomic::Ordering;

    let (gw, hits) = counting_gateway(test_config_with_noop()).await;

    let mut request = chat_request();
    request.payload = decision_without_questions();
    let err = stream_refusal(&gw, &request).await;
    assert!(refuses_the_decision(&err), "execute_stream: {err:?}");

    request.chain = Some("chat_chain".to_string());
    request.model = Some("noop".to_string());
    request.routing = Some(two_orderings());
    let err = stream_refusal(&gw, &request).await;
    assert!(
        refuses_the_decision(&err),
        "execute_stream reports the decision payload ahead of the orderings: {err:?}"
    );

    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a refused request must never reach a provider"
    );
}

/// A payload of each kind a chat capability is most likely to be handed by
/// mistake: another capability's, and a well-formed decision.
pub(super) fn payloads_a_chat_capability_does_not_take() -> [(&'static str, Payload); 2] {
    use crate::types::decision::{DecisionQuestion, DecisionQuestions};
    [
        (
            "embed",
            Payload::Embed {
                texts: vec!["hello".to_string()],
            },
        ),
        (
            "decision",
            Payload::Decision {
                state: serde_json::json!("a ticket"),
                questions: DecisionQuestions::from([(
                    "refund".to_string(),
                    DecisionQuestion::Noul {
                        instructions: serde_json::json!("Is this a refund request?"),
                        criteria: None,
                    },
                )]),
                images: Vec::new(),
                keep_alive: None,
            },
        ),
    ]
}

pub(super) fn refuses_the_payload_kind(err: &GatewayError) -> bool {
    matches!(
        err,
        GatewayError::InvalidRequest { message }
            if message.contains("payload") && message.contains("`chat`")
    )
}

/// A payload of the wrong kind for the capability cannot be served by any
/// candidate, and it is the caller's mistake. `execute` says so before
/// selection instead of walking the chain to a failure that reads as the
/// providers' fault.
#[tokio::test]
async fn a_payload_of_the_wrong_kind_is_refused_before_selection() {
    use std::sync::atomic::Ordering;

    let (gw, hits) = counting_gateway(test_config_with_noop()).await;

    for (kind, payload) in payloads_a_chat_capability_does_not_take() {
        let mut request = chat_request();
        request.payload = payload;

        let err = match gw.execute(&request).await {
            Ok(response) => panic!("execute served a `{kind}` payload as chat: {response:?}"),
            Err(err) => err,
        };
        assert!(
            refuses_the_payload_kind(&err),
            "execute must refuse a `{kind}` payload under a chat capability as \
             InvalidRequest: {err:?}"
        );
    }

    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a refused request must never reach a provider"
    );
}

/// The streaming half: the refusal comes back from `execute_stream` itself,
/// before a stream exists.
#[tokio::test]
async fn a_payload_of_the_wrong_kind_never_opens_a_stream() {
    let (gw, _hits) = counting_gateway(test_config_with_noop()).await;

    for (kind, payload) in payloads_a_chat_capability_does_not_take() {
        let mut request = chat_request();
        request.payload = payload;

        let err = stream_refusal(&gw, &request).await;
        assert!(
            refuses_the_payload_kind(&err),
            "execute_stream must refuse a `{kind}` payload under a chat capability as \
             InvalidRequest: {err:?}"
        );
    }
}

/// A wrong payload says nothing about an endpoint's health, so it must not
/// count against one. It used to fail inside every candidate's attempt as a
/// provider error with no status, which the circuit breaker counts: a caller
/// repeating one malformed request could open the breaker on every candidate
/// of a chain, for every other caller.
#[tokio::test]
async fn a_payload_of_the_wrong_kind_casts_no_breaker_vote() {
    use crate::circuit_breaker::BreakerState;
    use futures::StreamExt;

    let (gw, _hits) = counting_gateway(test_config_with_noop()).await;

    for (_kind, payload) in payloads_a_chat_capability_does_not_take() {
        let mut request = chat_request();
        request.payload = payload;

        // Whatever each entry point answers, run it to its end: a stream casts
        // its vote when it finishes.
        let _ = gw.execute(&request).await;
        if let Ok(mut stream) = gw.execute_stream(&request).await {
            while stream.next().await.is_some() {}
        }
    }

    let state = gw.circuit_breaker.get_state("noop:noop");
    assert!(
        matches!(state, BreakerState::Closed { failure_count: 0 }),
        "the one candidate must have no failure counted against it, got {state:?}"
    );
}

/// An unconfigured gateway says so, whatever else is wrong with the request.
#[tokio::test]
async fn an_empty_config_is_reported_ahead_of_every_request_check() {
    let gw = gw_from(GatewayConfig::default());

    let mut request = chat_request();
    request.payload = decision_without_questions();
    request.chain = Some("chat_chain".to_string());
    request.model = Some("noop".to_string());
    request.routing = Some(two_orderings());

    let err = gw
        .execute(&request)
        .await
        .expect_err("nothing is configured");
    assert!(
        matches!(err, GatewayError::NotConfigured),
        "execute: {err:?}"
    );
    let err = stream_refusal(&gw, &request).await;
    assert!(
        matches!(err, GatewayError::NotConfigured),
        "execute_stream: {err:?}"
    );
}

/// `execute_stream` settles whether the capability streams at all before it
/// reads the rest of the request.
#[tokio::test]
async fn a_capability_that_cannot_stream_is_reported_ahead_of_the_request_checks() {
    let (gw, _hits) = counting_gateway(test_config_with_noop()).await;

    let mut request = chat_request();
    request.capability = Capability::TextEmbed;
    request.chain = Some("chat_chain".to_string());
    request.model = Some("noop".to_string());
    request.routing = Some(two_orderings());

    let err = stream_refusal(&gw, &request).await;
    assert!(
        matches!(err, GatewayError::Unsupported { .. }),
        "execute_stream: {err:?}"
    );
}

/// The panel a test reaches through `execute_panel_addressed`, or hands to
/// `execute_panel` itself: both entry points must treat a request alike.
pub(super) async fn run_panel(
    gw: &Gateway,
    request: &InferenceRequest,
    addressed: bool,
) -> Result<crate::panel::PanelResponse, GatewayError> {
    if addressed {
        let mut request = request.clone();
        request.panel = Some("board".to_string());
        gw.execute_panel_addressed(&request).await
    } else {
        gw.execute_panel(request, &debate_panel()).await
    }
}

/// Today a panel does not judge the request it is handed, by either entry
/// point. Each slot runs `execute` on its own copy, so a fault every slot
/// shares comes back once per slot, inside an `Ok` panel, and not as the
/// panel's own error.
#[tokio::test]
async fn a_panel_reports_a_request_fault_in_each_slot_not_as_a_whole() {
    use std::sync::atomic::Ordering;

    type Refusal = fn(&GatewayError) -> bool;

    let (gw, hits) = counting_gateway(workflow_config()).await;

    let mut two_orders = chat_request();
    two_orders.routing = Some(two_orderings());
    let mut malformed = chat_request();
    malformed.payload = decision_without_questions();

    let faults: [(&str, InferenceRequest, Refusal); 2] = [
        ("two orderings", two_orders, refuses_two_orderings),
        ("malformed decision", malformed, refuses_the_decision),
    ];
    for (fault, request, refuses) in faults {
        for addressed in [true, false] {
            let panel = run_panel(&gw, &request, addressed)
                .await
                .unwrap_or_else(|err| {
                    panic!(
                        "{fault} (addressed: {addressed}): the panel itself must not fail: \
                         {err:?}"
                    )
                });

            assert_eq!(panel.slots.len(), 2, "{fault} (addressed: {addressed})");
            for slot in &panel.slots {
                match &slot.result {
                    Err(err) if refuses(err) => {}
                    other => panic!(
                        "{fault} (addressed: {addressed}): slot '{}' must carry the refusal, \
                         got {other:?}",
                        slot.chain
                    ),
                }
            }
        }
    }

    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a refused slot must never reach a provider"
    );
}

/// A panel overwrites `chain`, `model` and `router` on every slot's request,
/// so the chain-or-model rule has nothing to refuse: a request naming both is
/// served by the panel's own chains, by either entry point.
#[tokio::test]
async fn a_panel_serves_a_request_that_names_a_chain_and_a_model() {
    use std::sync::atomic::Ordering;

    let (gw, hits) = counting_gateway(workflow_config()).await;

    let mut request = chat_request();
    request.chain = Some("c-synth".to_string());
    request.model = Some("m-gemma".to_string());

    for addressed in [true, false] {
        let panel = run_panel(&gw, &request, addressed)
            .await
            .unwrap_or_else(|err| panic!("the panel runs (addressed: {addressed}): {err:?}"));

        for slot in &panel.slots {
            assert!(
                slot.result.is_ok(),
                "slot '{}' must be served (addressed: {addressed}): {:?}",
                slot.chain,
                slot.result
            );
        }
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        4,
        "one provider call per slot, for each of the two runs"
    );
}

/// Today an addressed consensus takes the prompt text from its request and
/// nothing else: the legs are built fresh, so the request's routing, chain and
/// model are never read, and never checked.
#[tokio::test]
async fn an_addressed_consensus_reads_only_the_prompt_of_its_request() {
    use std::sync::atomic::Ordering;

    let (gw, hits) = counting_gateway(workflow_config()).await;

    let mut request = chat_request();
    request.consensus = Some("debate".to_string());
    request.chain = Some("c-synth".to_string());
    request.model = Some("m-gemma".to_string());
    request.routing = Some(two_orderings());

    let result = gw
        .execute_consensus_addressed(&request)
        .await
        .expect("the consensus runs");

    assert!(
        result.debate.iter().all(|slot| slot.result.is_ok()),
        "every debater is served"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        3,
        "two debaters and the synthesizer"
    );

    // A decision payload has no prompt text. That is what the consensus
    // reports, without ever reading the payload as a decision.
    request.payload = decision_without_questions();
    let err = gw
        .execute_consensus_addressed(&request)
        .await
        .expect_err("a decision payload carries no prompt");
    assert!(
        matches!(&err, GatewayError::InvalidConfig(message) if message.contains("no text input")),
        "got {err:?}"
    );
}

/// Chat adapter reporting only cache writes: 10_000 written, nothing else.
pub(super) struct CacheWritingAdapter;
impl crate::adapters::capability::Model for CacheWritingAdapter {
    fn id(&self) -> &str {
        "priced"
    }
}
#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for CacheWritingAdapter {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        Ok(crate::types::io::ChatResponse {
            content: Some("ok".to_string()),
            tool_calls: Vec::new(),
            usage: Some(TokenUsage {
                input_tokens: 0,
                output_tokens: 0,
                total_tokens: 0,
                cached_read_tokens: 0,
                cache_write_tokens: 10_000,
                reasoning_tokens: 0,
            }),
            model: Some("priced".to_string()),
            finish_reason: None,
            degraded: false,
        })
    }
}

#[tokio::test]
async fn a_cacheable_prompt_is_charged_for_what_it_wrote() {
    // #241 S3c: cache writes are billed at the input rate, so a prompt
    // the provider wrote into its cache is charged for the writing.
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(priced_gateway_config(), AdapterRegistry::new(), cb);
    gw.adapters
        .register_chat(Arc::new(CacheWritingAdapter))
        .await;

    let response = gw.execute(&priced_chat_request()).await.unwrap();
    let cost = response
        .actual_cost
        .expect("actual_cost from usage x pricing");
    // priced_gateway_config prices input at 0.0008/1k: 10_000 writes = 0.008.
    assert!(
        (cost.input_cost - 0.008).abs() < 1e-12,
        "cache writes charged at the input rate: got {}",
        cost.input_cost
    );
}

#[tokio::test]
async fn execute_fills_actual_cost_from_usage_and_pricing() {
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(priced_gateway_config(), AdapterRegistry::new(), cb);
    gw.adapters.register_chat(Arc::new(UsageAdapter)).await;

    let response = gw.execute(&priced_chat_request()).await.unwrap();

    // input 1000/1000 * 0.0008 = 0.0008; output 500/1000 * 0.004 = 0.002; total 0.0028
    let cost = response
        .actual_cost
        .expect("actual_cost should be computed from usage x pricing");
    assert!(
        (cost.total_cost - 0.0028).abs() < 1e-9,
        "got {}",
        cost.total_cost
    );
    assert_eq!(cost.input_tokens, 1000);
    // The recorded attempt carries the same dollar cost.
    assert_eq!(response.attempts[0].cost, Some(cost.total_cost));
}

/// Chat adapter reporting 1000 input (800 cached) / 500 output, so callers
/// can assert the cached-read price flows into `actual_cost` (gh#203).
pub(super) struct CachedUsageAdapter;
impl crate::adapters::capability::Model for CachedUsageAdapter {
    fn id(&self) -> &str {
        "priced"
    }
}
#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for CachedUsageAdapter {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        Ok(crate::types::io::ChatResponse {
            content: Some("ok".to_string()),
            tool_calls: Vec::new(),
            usage: Some(TokenUsage {
                input_tokens: 1000,
                output_tokens: 500,
                total_tokens: 1500,
                cached_read_tokens: 800,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            }),
            model: Some("priced".to_string()),
            finish_reason: None,
            degraded: false,
        })
    }
}

#[tokio::test]
async fn execute_prices_cached_reads_at_the_cached_rate() {
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let mut config = priced_gateway_config();
    // Cached reads at 1/8 of the input rate: 0.0001 vs 0.0008.
    config.models.get_mut("priced").unwrap().pricing = Some(ModelPricing {
        input_per_1k: 0.0008,
        output_per_1k: 0.004,
        per_request: None,
        cached_input_per_1k: Some(0.0001),
        cache_write_per_1k: None,
    });
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);
    gw.adapters
        .register_chat(Arc::new(CachedUsageAdapter))
        .await;

    let response = gw.execute(&priced_chat_request()).await.unwrap();

    // input: 200 fresh * 0.0008 + 800 cached * 0.0001 = 0.00024
    // output: 500 * 0.004 = 0.002; total = 0.00224
    let cost = response
        .actual_cost
        .expect("actual_cost should price cached reads at the cached rate");
    assert!(
        (cost.total_cost - 0.00224).abs() < 1e-9,
        "got {}",
        cost.total_cost
    );
    assert_eq!(cost.input_tokens, 1000);
}

#[tokio::test]
async fn execute_records_successful_call_into_store() {
    // With a store attached, a successful call is persisted so burn-rate
    // (`get_spend_since`) has data — the deferred store-wiring, now live.
    use crate::store::{GatewayStore, InMemoryStore};

    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let store = Arc::new(InMemoryStore::default());
    let gw =
        Gateway::new(priced_gateway_config(), AdapterRegistry::new(), cb).with_store(store.clone());
    gw.adapters.register_chat(Arc::new(UsageAdapter)).await;

    gw.execute(&priced_chat_request()).await.unwrap();

    // input 1000/1000*0.0008 + output 500/1000*0.004 = 0.0028; a row was
    // persisted, so the windowed spend reflects it.
    let since = chrono::Utc::now() - chrono::Duration::hours(1);
    let spend = store.get_spend_since(since).await.unwrap();
    assert!(
        (spend - 0.0028).abs() < 1e-9,
        "recorded spend should match the call cost, got {spend}"
    );
}

#[tokio::test]
async fn execute_without_store_is_unchanged() {
    // No store attached ⇒ recording is a no-op and execute behaves as before.
    let gw = test_gateway();
    register_noop(&gw).await;
    let response = gw.execute(&chat_request()).await.unwrap();
    assert!(!response.attempts.is_empty());
}

// --- AUTH quota enforcement ---

/// gh#208 — the ledger row carries the request's session/project attribution
/// and the pre-call estimate, so the session-keyed read returns it.
/// `RecordingStore` cannot pin this (its `get_inference_calls_by_session` is
/// deliberately `unimplemented!()`), so the test reads through
/// `InMemoryStore` — the read that returns whole rows.
#[tokio::test]
async fn execute_populates_session_project_and_estimated_cost_on_the_recorded_row() {
    use crate::store::{GatewayStore, InMemoryStore};

    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let store = Arc::new(InMemoryStore::default());
    let gw =
        Gateway::new(priced_gateway_config(), AdapterRegistry::new(), cb).with_store(store.clone());
    gw.adapters.register_chat(Arc::new(UsageAdapter)).await;

    let session_id = Uuid::new_v4();
    let project_id = Uuid::new_v4();
    let mut request = priced_chat_request();
    request.session_id = Some(session_id);
    request.project_id = Some(project_id);

    let response = gw.execute(&request).await.unwrap();
    let expected_estimate = response
        .estimated_cost
        .as_ref()
        .map(|e| e.estimated)
        .expect("a priced model carries a pre-call estimate");

    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("in-memory store never errors");
    assert_eq!(
        rows.len(),
        1,
        "a call with a session must be returned by get_inference_calls_by_session"
    );
    let row = &rows[0];
    assert_eq!(row.session_id, Some(session_id));
    assert_eq!(row.project_id, Some(project_id));
    assert_eq!(
        row.cost_estimated,
        Some(expected_estimate),
        "the row's estimate is the selection-time estimate the response carried"
    );

    // An unattributed request records no session and matches no session read.
    let other = Uuid::new_v4();
    let rows = store
        .get_inference_calls_by_session(other)
        .await
        .expect("in-memory store never errors");
    assert!(rows.is_empty(), "an unknown session matches nothing");
}

/// A noop gateway with a store and the given constraints attached.
pub(super) fn constrained_gateway(
    constraints: ConstraintsConfig,
    store: Arc<InMemoryStore>,
) -> Gateway {
    let mut config = test_config_with_noop();
    config.constraints = constraints;
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    Gateway::new(config, AdapterRegistry::new(), cb).with_store(store)
}

pub(super) fn authed(subject: Uuid, tier: Option<&str>) -> InferenceRequest {
    let mut r = chat_request();
    r.auth = Some(AuthContext {
        subject_id: subject,
        tier: tier.map(Into::into),

        caller: None,
    });
    r
}

pub(super) fn requests_per_day(limit: u64) -> Vec<QuotaLimit> {
    vec![QuotaLimit {
        unit: MeterUnit::Requests,
        window: Window::Day,
        limit,
    }]
}

#[tokio::test]
async fn execute_enforces_request_quota_as_hard_stop() {
    // Tier "free": 1 request/day. First authed call records one request;
    // the second is refused pre-flight with QuotaExceeded.
    let store = Arc::new(InMemoryStore::default());
    let constraints = ConstraintsConfig {
        tiers: HashMap::from([(
            "free".to_string(),
            TierConstraints {
                quota: requests_per_day(1),
                per_capability: HashMap::new(),
            },
        )]),
        default: None,
        require_auth: false,
    };
    let gw = constrained_gateway(constraints, store.clone());
    register_noop(&gw).await;

    let subject = Uuid::new_v4();
    let req = authed(subject, Some("free"));

    gw.execute(&req).await.unwrap(); // within quota, records 1
    let err = gw.execute(&req).await.unwrap_err(); // exceeds
    match err {
        GatewayError::QuotaExceeded {
            unit,
            window,
            limit,
            used,
            subject: refused_subject,
            requested,
        } => {
            assert_eq!(unit, MeterUnit::Requests);
            assert_eq!(window, Window::Day);
            assert_eq!(limit, 1);
            assert_eq!(used, 1);
            assert_eq!(
                refused_subject, subject,
                "the refusal names the subject (gh#241 S11)"
            );
            assert_eq!(requested, 1, "and what the call asked for");
        }
        other => panic!("expected QuotaExceeded, got {other:?}"),
    }
    // The blocked call contacted no provider, so only the first recorded.
    let usage = store
        .get_usage_since(subject, Utc::now() - chrono::Duration::hours(1))
        .await
        .unwrap();
    assert_eq!(usage.requests, 1);
}

#[tokio::test]
async fn execute_without_auth_bypasses_quota() {
    // A default tier exists, but an unauthenticated request is never
    // quota-checked — recorded without a subject, always allowed.
    let store = Arc::new(InMemoryStore::default());
    let constraints = ConstraintsConfig {
        tiers: HashMap::new(),
        default: Some(TierConstraints {
            quota: requests_per_day(1),
            per_capability: HashMap::new(),
        }),
        require_auth: false,
    };
    let gw = constrained_gateway(constraints, store);
    register_noop(&gw).await;
    for _ in 0..3 {
        gw.execute(&chat_request()).await.unwrap();
    }
}

#[tokio::test]
async fn execute_uses_default_tier_when_tier_absent() {
    // The request's tier isn't in the catalog, so the default applies.
    let store = Arc::new(InMemoryStore::default());
    let constraints = ConstraintsConfig {
        tiers: HashMap::new(),
        default: Some(TierConstraints {
            quota: requests_per_day(1),
            per_capability: HashMap::new(),
        }),
        require_auth: false,
    };
    let gw = constrained_gateway(constraints, store);
    register_noop(&gw).await;

    let subject = Uuid::new_v4();
    let req = authed(subject, Some("no-such-tier"));
    gw.execute(&req).await.unwrap();
    let err = gw.execute(&req).await.unwrap_err();
    assert!(
        matches!(err, GatewayError::QuotaExceeded { .. }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn execute_enforces_per_capability_override() {
    // No tier-wide quota, but a per-capability cap on TextChat of 1/day.
    let store = Arc::new(InMemoryStore::default());
    let constraints = ConstraintsConfig {
        tiers: HashMap::from([(
            "free".to_string(),
            TierConstraints {
                quota: Vec::new(),
                per_capability: HashMap::from([(Capability::TextChat, requests_per_day(1))]),
            },
        )]),
        default: None,
        require_auth: false,
    };
    let gw = constrained_gateway(constraints, store);
    register_noop(&gw).await;

    let subject = Uuid::new_v4();
    let req = authed(subject, Some("free"));
    gw.execute(&req).await.unwrap();
    let err = gw.execute(&req).await.unwrap_err();
    assert!(
        matches!(err, GatewayError::QuotaExceeded { .. }),
        "got {err:?}"
    );
}

// --- gh#198: fail-closed construction + reserved quota under concurrency ---
#[test]
fn try_new_with_store_rejects_quota_constraints_without_a_store() {
    // A config that declares hard limits with nothing to enforce them against
    // is silently unenforced — the exact fail-open #198 names. Construction
    // must refuse it at the checked build site.
    let mut config = test_config_with_noop();
    config.constraints = ConstraintsConfig {
        tiers: HashMap::new(),
        default: Some(TierConstraints {
            quota: requests_per_day(1),
            per_capability: HashMap::new(),
        }),
        require_auth: false,
    };
    let err = match Gateway::try_new_with_store(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        None,
    ) {
        Ok(_) => panic!("quota constraints without a store must fail construction"),
        Err(err) => err,
    };
    assert!(
        matches!(err, GatewayError::InvalidConfig(_)),
        "expected InvalidConfig, got {err:?}"
    );
}

#[test]
fn try_new_with_store_accepts_no_quota_without_a_store() {
    // Back-compat: no quota constraints and no store stays legal — the
    // unchecked-then-checked pair must not grow a new refusal for the common
    // store-less metering configuration.
    let config = test_config_with_noop();
    Gateway::try_new_with_store(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        None,
    )
    .expect("no quota constraints and no store stays legal");
}

#[test]
fn try_new_with_store_refuses_a_dollar_tier_on_a_soft_store() {
    // gh#241 S12: a dollar cap needs a store that holds reservations;
    // the checked construction refuses the pairing up front.
    let mut config = test_config_with_noop();
    config.constraints = ConstraintsConfig {
        tiers: HashMap::new(),
        default: Some(TierConstraints {
            quota: vec![QuotaLimit {
                unit: crate::types::config::MeterUnit::CostUsdMillis,
                window: crate::types::config::Window::Day,
                limit: 1_000_000,
            }],
            per_capability: HashMap::new(),
        }),
        require_auth: false,
    };
    let soft: Arc<dyn crate::store::GatewayStore> =
        Arc::new(SoftOnlyStore(Arc::new(InMemoryStore::default())));
    let err = match Gateway::try_new_with_store(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        Some(soft),
    ) {
        Ok(_) => panic!("a dollar tier on a soft store must fail construction"),
        Err(err) => err,
    };
    assert!(
        matches!(err, GatewayError::InvalidConfig(_)),
        "expected InvalidConfig, got {err:?}"
    );
}

#[test]
fn try_new_with_store_accepts_a_dollar_tier_on_a_holding_store() {
    let mut config = test_config_with_noop();
    config.constraints = ConstraintsConfig {
        tiers: HashMap::new(),
        default: Some(TierConstraints {
            quota: vec![QuotaLimit {
                unit: crate::types::config::MeterUnit::CostUsdMillis,
                window: crate::types::config::Window::Day,
                limit: 1_000_000,
            }],
            per_capability: HashMap::new(),
        }),
        require_auth: false,
    };
    let holding: Arc<dyn crate::store::GatewayStore> = Arc::new(InMemoryStore::default());
    Gateway::try_new_with_store(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        Some(holding),
    )
    .expect("a dollar tier on a holding store is accepted");
}

#[test]
fn try_new_with_store_accepts_quota_constraints_with_a_store() {
    let mut config = test_config_with_noop();
    config.constraints = ConstraintsConfig {
        tiers: HashMap::new(),
        default: Some(TierConstraints {
            quota: requests_per_day(1),
            per_capability: HashMap::new(),
        }),
        require_auth: false,
    };
    let store: Arc<dyn crate::store::GatewayStore> = Arc::new(InMemoryStore::default());
    Gateway::try_new_with_store(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        Some(store),
    )
    .expect("quota constraints with a store builds");
}

#[tokio::test]
async fn execute_fails_closed_when_quotas_are_configured_but_no_store_is_attached() {
    // The unchecked `Gateway::new` path can still assemble the bad state
    // (quotas, no store) — but the first authed request must fail loudly
    // instead of silently serving unenforced.
    let mut config = test_config_with_noop();
    config.constraints = ConstraintsConfig {
        tiers: HashMap::new(),
        default: Some(TierConstraints {
            quota: requests_per_day(1),
            per_capability: HashMap::new(),
        }),
        require_auth: false,
    };
    let gw = Gateway::new(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    register_noop(&gw).await;

    let err = gw
        .execute(&authed(Uuid::new_v4(), None))
        .await
        .expect_err("quota + no store must fail closed, not silently pass");
    assert!(
        matches!(err, GatewayError::InvalidConfig(_)),
        "expected InvalidConfig, got {err:?}"
    );
}

#[tokio::test]
async fn concurrent_reserved_calls_cannot_exceed_a_hard_limit() {
    // Twenty concurrent authed calls against a 5/day limit: exactly the
    // limit may pass, the rest must be refused pre-flight, and the recorded
    // requests must equal the limit — no TOCTOU overshoot.
    let store = Arc::new(InMemoryStore::default());
    let constraints = ConstraintsConfig {
        tiers: HashMap::new(),
        default: Some(TierConstraints {
            quota: requests_per_day(5),
            per_capability: HashMap::new(),
        }),
        require_auth: false,
    };
    let gw = constrained_gateway(constraints, store.clone());
    register_noop(&gw).await;
    let gw = Arc::new(gw);

    let subject = Uuid::new_v4();
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let gw = gw.clone();
        let req = authed(subject, None);
        tasks.push(tokio::spawn(async move { gw.execute(&req).await }));
    }
    let (mut ok, mut quota) = (0, 0);
    for task in tasks {
        match task.await.unwrap() {
            Ok(_) => ok += 1,
            Err(GatewayError::QuotaExceeded { .. }) => quota += 1,
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }
    assert_eq!(ok, 5, "exactly the limit may pass");
    assert_eq!(quota, 15);
    let usage = store
        .get_usage_since(subject, Utc::now() - chrono::Duration::hours(1))
        .await
        .unwrap();
    assert_eq!(usage.requests, 5);
}

/// A store that does NOT override `reserve`/`commit`/`release` — the default
/// trait bodies (soft path) serve it. Pins that pre-existing implementors
/// keep compiling AND keep working: sequential quota enforcement still
/// refuses the over-limit call, exactly as the soft check did before.
pub(super) struct SoftOnlyStore(pub(super) Arc<InMemoryStore>);

#[async_trait::async_trait]
impl crate::store::GatewayStore for SoftOnlyStore {
    async fn insert_inference_call(
        &self,
        call: &crate::store::InferenceCall,
    ) -> Result<Uuid, GatewayError> {
        self.0.insert_inference_call(call).await
    }

    async fn get_inference_calls_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<crate::store::InferenceCall>, GatewayError> {
        self.0.get_inference_calls_by_session(session_id).await
    }

    async fn get_spend_since(&self, since: chrono::DateTime<Utc>) -> Result<f64, GatewayError> {
        self.0.get_spend_since(since).await
    }

    async fn get_spend_by_model_since(
        &self,
        since: chrono::DateTime<Utc>,
    ) -> Result<Vec<(String, f64)>, GatewayError> {
        self.0.get_spend_by_model_since(since).await
    }

    async fn get_usage_since(
        &self,
        subject_id: Uuid,
        since: chrono::DateTime<Utc>,
    ) -> Result<crate::store::UsageTotals, GatewayError> {
        self.0.get_usage_since(subject_id, since).await
    }

    async fn insert_execution_trace(
        &self,
        trace: &crate::store::StoredTrace,
    ) -> Result<Uuid, GatewayError> {
        self.0.insert_execution_trace(trace).await
    }

    async fn get_execution_trace(
        &self,
        id: Uuid,
    ) -> Result<Option<crate::store::StoredTrace>, GatewayError> {
        self.0.get_execution_trace(id).await
    }

    async fn get_traces_by_call(
        &self,
        inference_call_id: Uuid,
    ) -> Result<Vec<crate::store::StoredTrace>, GatewayError> {
        self.0.get_traces_by_call(inference_call_id).await
    }
}

#[tokio::test]
async fn default_reserve_falls_back_to_the_soft_check() {
    let soft: Arc<dyn crate::store::GatewayStore> =
        Arc::new(SoftOnlyStore(Arc::new(InMemoryStore::default())));
    let mut config = test_config_with_noop();
    config.constraints = ConstraintsConfig {
        tiers: HashMap::new(),
        default: Some(TierConstraints {
            quota: requests_per_day(1),
            per_capability: HashMap::new(),
        }),
        require_auth: false,
    };
    let gw = Gateway::new(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(soft);
    register_noop(&gw).await;

    let req = authed(Uuid::new_v4(), None);
    gw.execute(&req).await.unwrap();
    let err = gw.execute(&req).await.unwrap_err();
    assert!(
        matches!(err, GatewayError::QuotaExceeded { .. }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn in_memory_holds_count_against_the_limit_until_released_or_committed() {
    use crate::store::GatewayStore;
    let store = InMemoryStore::default();
    let subject = Uuid::new_v4();
    let limits = requests_per_day(1);
    let deltas = [(MeterUnit::Requests, Window::Day, 1_u64)];

    // First reservation holds the slot.
    let first = store.reserve(subject, &deltas, &limits).await.unwrap();
    assert_eq!(first.subject_id, subject);

    // A second concurrent reservation against the same limit is refused
    // while the first hold is live.
    let err = store.reserve(subject, &deltas, &limits).await.unwrap_err();
    assert!(
        matches!(err, GatewayError::QuotaExceeded { .. }),
        "held capacity must count, got {err:?}"
    );

    // Releasing the hold frees the slot again.
    store.release(&first).await.unwrap();
    let second = store.reserve(subject, &deltas, &limits).await.unwrap();

    // Committing drops the hold; the recorded call row is what counts from
    // here on, so the next reservation still fails against the limit.
    store
        .commit(&second, &crate::store::UsageTotals::default())
        .await
        .unwrap();
    store
        .insert_inference_call(&crate::store::InferenceCall {
            cost_basis: None,
            charged_usd_micros: None,
            id: Uuid::new_v4(),
            session_id: None,
            project_id: None,
            capability: Capability::TextChat,
            chain_id: None,
            adapter: "noop".to_string(),
            model: "noop".to_string(),
            api_model_id: None,
            input_tokens: Some(1),
            output_tokens: Some(1),
            cost_usd: 0.0,
            cost_estimated: None,
            duration_ms: 1,
            status: crate::store::CallStatus::Success,
            error_type: None,
            fallback_sequence: 0,
            recorded_at: Utc::now(),
            subject_id: Some(subject),
            tier: None,
            run_id: None,
            credential_source: None,
            reservations: Vec::new(),
            caller_id: None,
        })
        .await
        .unwrap();
    let err = store.reserve(subject, &deltas, &limits).await.unwrap_err();
    assert!(
        matches!(err, GatewayError::QuotaExceeded { .. }),
        "recorded usage must count, got {err:?}"
    );

    // Release is idempotent — releasing an already-committed reservation is
    // a no-op, not an error.
    store.release(&second).await.unwrap();
}

#[tokio::test]
async fn reserved_capability_returns_unsupported_not_no_adapter() {
    // A model may declare a deprecated capability; a request for it must
    // surface an honest "not supported" error rather than the misleading
    // "no adapter registered" (gh#208 — rerank left this set when it was
    // implemented; the three below remain, deliberately — see `Capability`).
    let mut routers = HashMap::new();
    routers.insert(
        "r".to_string(),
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
    let mut models = HashMap::new();
    models.insert(
        "m".to_string(),
        ModelConfig {
            id: "m".to_string(),
            api_model_id: None,
            provider: "r".to_string(),
            family: None,
            capabilities: vec![
                Capability::TextModerate,
                Capability::ImageEdit,
                Capability::ImageAnalyze,
            ],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );
    let config = GatewayConfig {
        routers,
        models,
        chains: HashMap::new(),
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);

    for capability in [
        Capability::TextModerate,
        Capability::ImageEdit,
        Capability::ImageAnalyze,
    ] {
        let request = InferenceRequest {
            capability: capability.clone(),
            model: Some("m".to_string()),
            router: Some("r".to_string()),
            chain: None,
            // No payload exists for any of these; any constructible payload
            // works — the deprecated arm errors before the payload is
            // inspected.
            payload: Payload::ImageGenerate {
                prompt: "x".to_string(),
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
        };
        let err = gw.execute(&request).await.unwrap_err();
        // `execute` aggregates the per-candidate `Unsupported` into
        // `AllAttemptsFailed` (it triggers fallback); the honest error
        // survives as the attempt detail, and it must NOT read as a
        // missing-adapter miss.
        let msg = err.to_string();
        assert!(
            msg.contains("(deprecated capability)"),
            "expected an honest deprecated-capability error, got: {msg}"
        );
        assert!(
            !msg.contains("no adapter registered"),
            "a deprecated capability must not read as a missing adapter, got: {msg}"
        );
    }
}

#[tokio::test]
async fn execute_with_noop_adapter() {
    let gw = test_gateway();
    register_noop(&gw).await;

    let response = gw.execute(&chat_request()).await.unwrap();

    // The noop marks its responses `degraded: true`, which the dispatch
    // boundary propagates to `success: false` — the placeholder is not a
    // real provider result. The canned "No inference provider" content is
    // still returned.
    assert!(!response.success);
    assert!(
        response
            .content
            .as_ref()
            .unwrap()
            .contains("No inference provider")
    );
}

#[tokio::test]
async fn execute_with_only_noop_reports_degraded_success_false() {
    // With only the NoopAdapter registered, the response is a placeholder,
    // so `success` must be false (degraded) even though the call is `Ok`.
    let gw = test_gateway();
    register_noop(&gw).await;

    let response = gw.execute(&chat_request()).await.unwrap();

    assert!(!response.success);
}

#[tokio::test]
async fn execute_no_candidates_errors() {
    let gw = test_gateway();
    register_noop(&gw).await;

    // AudioTranscribe has no chain configured. The payload is the kind the
    // capability takes, so the request reaches selection.
    let request = InferenceRequest {
        capability: Capability::AudioTranscribe,
        model: None,
        router: None,
        chain: None,
        payload: Payload::Stt {
            audio: vec![0, 1, 2],
            language: None,
            format: "wav".to_string(),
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
    };

    let result = gw.execute(&request).await;
    assert!(result.is_err());
    match result.unwrap_err() {
        GatewayError::NoCandidates { capability, .. } => {
            assert_eq!(capability, Capability::AudioTranscribe);
        }
        other => panic!("Expected NoCandidates, got: {other}"),
    }
}

/// A caller's `routing` preferences must actually REACH selection. The two
/// production `SelectionCriteria` sites (`execute.rs`, `stream.rs`) are the only
/// path, and before SP-ROUTE-1 Task 10 wired them they hardcoded
/// `preferences: None` — so the whole feature could be built and stay inert with
/// a green suite. Un-ignored at Task 10 Step 4; it is now the regression guard
/// that catches the entire feature going inert again.
#[tokio::test]
async fn a_requests_routing_preferences_reach_selection() {
    let gw = test_gateway();
    register_noop(&gw).await;

    // `test_config_with_noop`'s only chain has exactly one candidate: router
    // "noop", model "noop". An `only` naming a router that does not exist
    // excludes it — and once excluded, nothing is left to try.
    let mut request = chat_request();
    request.routing = Some(crate::types::request::RoutingPreferences {
        only: Some(crate::types::request::CandidateSet {
            routers: vec!["nonexistent".to_string()],
            models: vec![],
        }),
        ..Default::default()
    });

    // The BEFORE state, so the failure below is attributable. `is_err()` alone
    // cannot tell "the `only` filter excluded the sole candidate" from any other
    // failure on this path — including a fixture that was never able to succeed.
    let unfiltered = gw.execute(&chat_request()).await;
    assert!(
        unfiltered.is_ok(),
        "the same request without preferences must succeed, or the assertion \
         below proves nothing about the filter: {unfiltered:?}"
    );

    match gw.execute(&request).await {
        // Every candidate is `ExcludedByPolicy`, which is Structural — so this
        // is terminal `NoCandidates`, NOT `AllGated`. The distinction is the
        // point: an excluded candidate has no deadline and no human remedy, so
        // turning this into a pausable error would park the run forever.
        Err(err @ GatewayError::NoCandidates { .. }) => {
            let GatewayError::NoCandidates {
                ref capability,
                ref skipped,
            } = err
            else {
                unreachable!()
            };
            assert_eq!(*capability, Capability::TextChat);
            // The whole-slice review's Minor 3: `result.skipped` held the
            // per-candidate reasons and `execute` threw them away, so a typo'd
            // `only: {routers: ["anthorpic"]}` — the likeliest first-use failure
            // of the whole feature — surfaced as "no candidates available for
            // capability 'TextChat'" and was undiagnosable. The filter must be
            // visible in the error the caller actually receives.
            assert_eq!(
                skipped.len(),
                1,
                "the one excluded candidate must be carried: {skipped:?}"
            );
            assert!(
                skipped[0].contains("noop:noop")
                    && skipped[0].contains("excluded by request routing preferences"),
                "the diagnostic must name the candidate AND the filter that \
                 rejected it: {skipped:?}"
            );
            // Asserted on the RENDERED error too: a field nothing displays is a
            // field an operator reading a log still cannot see.
            let rendered = err.to_string();
            assert!(
                rendered.contains("excluded by request routing preferences"),
                "Display must surface the filter, not just the capability: {rendered}"
            );
        }
        Err(other) => panic!(
            "the only-router filter excludes every candidate structurally, so this \
             must be NoCandidates rather than a gated/pausable error: {other}"
        ),
        Ok(response) => panic!(
            "the only-router filter names a router absent from the chain, so the \
             sole candidate must be excluded and the call must fail rather than \
             succeed (degraded or not) against the noop adapter: {response:?}"
        ),
    }
}

#[tokio::test]
async fn execute_with_direct_model() {
    let gw = test_gateway();
    register_noop(&gw).await;

    let request = InferenceRequest {
        capability: Capability::TextChat,
        model: Some("noop".to_string()),
        router: Some("noop".to_string()),
        chain: None,
        payload: Payload::Chat {
            messages: vec![Message::text(MessageRole::User, "Hello".to_string())],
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
    };

    let response = gw.execute(&request).await.unwrap();
    assert_eq!(response.model, Some("noop".to_string()));
}

#[tokio::test]
async fn execute_records_attempts() {
    let gw = test_gateway();
    register_noop(&gw).await;

    let response = gw.execute(&chat_request()).await.unwrap();

    assert!(!response.attempts.is_empty());
    assert_eq!(response.attempts[0].adapter, "noop");
}

/// A `HealthRecorder` that just counts how many outcomes it observed. Wired
/// in via direct access to `Gateway::recorders` — this module is a
/// descendant of `engine`, so the private field is visible here without
/// adding any public injection API (that's plan (f)'s `with_recorder`).
pub(super) struct CountingRecorder(pub(super) Arc<std::sync::atomic::AtomicUsize>);

impl crate::gates::HealthRecorder for CountingRecorder {
    fn on_outcome(
        &self,
        _outcome: &crate::gates::AttemptOutcome<'_>,
    ) -> Option<std::time::Instant> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        None
    }
}

/// A `HealthRecorder` that records every `AttemptPhase` it observed, in
/// order. Wired in the same way as `CountingRecorder`. Exists because every
/// `performance.rs` test hand-constructs an `AttemptOutcome` and calls
/// `PerformanceRecorder` directly — nothing drove a REAL request or stream
/// through the engine and asserted which phase it actually dispatched, so a
/// call site tagging the wrong phase (e.g. `stream.rs`'s acquisition dispatch
/// reverted to `Complete`, reinstating the very bug the phase split fixes)
/// had nothing pinning it.
pub(super) struct PhaseRecorder(pub(super) Arc<std::sync::Mutex<Vec<crate::gates::AttemptPhase>>>);

impl crate::gates::HealthRecorder for PhaseRecorder {
    fn on_outcome(&self, outcome: &crate::gates::AttemptOutcome<'_>) -> Option<std::time::Instant> {
        self.0.lock().unwrap().push(outcome.phase);
        None
    }
}

/// A `HealthRecorder` that records `(phase, success, output_tokens,
/// duration_ms)` for every dispatch. SP-ROUTE-1 Task 5 review (Important 1):
/// the throughput test originally asserted `mean_tokens_per_sec > 0.0`, which
/// cannot fail — `throughput_samples == 1`, checked two lines earlier, already
/// forces `ms > 0 && t > 0` (see `PerformanceRecorder::on_outcome`), so ANY
/// positive token count derives a positive rate. Swapping
/// `output_tokens.output_tokens` for `.input_tokens` at the dispatch site
/// (500 → 1000) survived the whole suite. This recorder captures the dispatched
/// values directly, independent of the store's wall-clock arithmetic.
///
/// `duration_ms` is the fourth element for the same class of reason, found by
/// the whole-slice review (Important 1): the value that DEFINES
/// `mean_tokens_per_sec` was pinned nowhere, so swapping the completion
/// dispatch's `stream_start.elapsed()` for `attempt_start.elapsed()` — the
/// Critical 2 fix, and equally its reversal — left the entire suite green.
pub(super) type RecordedOutcomes =
    Arc<std::sync::Mutex<Vec<(crate::gates::AttemptPhase, bool, Option<u32>, u64)>>>;

pub(super) struct OutcomeRecorder(pub(super) RecordedOutcomes);

impl crate::gates::HealthRecorder for OutcomeRecorder {
    fn on_outcome(&self, outcome: &crate::gates::AttemptOutcome<'_>) -> Option<std::time::Instant> {
        self.0.lock().unwrap().push((
            outcome.phase,
            outcome.success,
            outcome.output_tokens,
            outcome.duration_ms,
        ));
        None
    }
}

#[tokio::test]
async fn execute_fans_outcome_out_to_registered_recorders() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut gw = test_gateway();
    register_noop(&gw).await;
    let count = Arc::new(AtomicUsize::new(0));
    gw.recorders.push(Arc::new(CountingRecorder(count.clone())));

    let response = gw.execute(&chat_request()).await.unwrap();

    assert_eq!(response.attempts.len(), 1);
    // One successful attempt ⇒ every registered recorder sees exactly one
    // outcome (the pre-existing breaker sink plus this counting recorder).
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

/// Kills the `execute.rs` success-branch phase flip: a successful
/// non-streaming attempt must dispatch exactly one `Complete` outcome.
#[tokio::test]
async fn execute_tags_its_outcome_complete() {
    let mut gw = test_gateway();
    register_noop(&gw).await;
    let phases = Arc::new(std::sync::Mutex::new(Vec::new()));
    gw.recorders.push(Arc::new(PhaseRecorder(phases.clone())));

    gw.execute(&chat_request()).await.unwrap();

    assert_eq!(
        *phases.lock().unwrap(),
        vec![crate::gates::AttemptPhase::Complete],
        "a successful non-streaming attempt must dispatch exactly one Complete outcome"
    );
}

/// Kills the `execute.rs` error-branch phase flip: a failed non-streaming
/// attempt must ALSO dispatch `Complete` — a setup/response failure is final,
/// not a mid-stream observation. "noop" has no adapter registered, so the
/// chain exhausts after this one real attempt; the overall `Err` is expected
/// and irrelevant here — the failed attempt's tag is what's pinned.
#[tokio::test]
async fn execute_tags_a_failed_attempt_complete() {
    let mut gw = test_gateway_with_chain();
    register_failing(
        &gw,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "boom".into(),
            status: Some(500),
        },
    )
    .await;
    let phases = Arc::new(std::sync::Mutex::new(Vec::new()));
    gw.recorders.push(Arc::new(PhaseRecorder(phases.clone())));

    let _ = gw.execute(&chat_request()).await;

    assert_eq!(
        *phases.lock().unwrap(),
        vec![crate::gates::AttemptPhase::Complete],
        "a failed non-streaming attempt must dispatch Complete, not some other phase"
    );
}

/// Kills the `stream.rs` acquisition-dispatch phase flip back to `Complete`
/// (literally reinstating the C2 bug this slice fixed). Must DRIVE the
/// stream with `collect_stream`, not merely await `execute_stream` — the
/// dispatch happens inside the `async_stream` generator body, which only runs
/// once the stream is polled; awaiting the setup alone records zero outcomes
/// and the test would pass vacuously.
///
/// SP-ROUTE-1 Task 5 review (Minor 1): this asserts ONLY `phases[0]` — the
/// acquisition tag — even though a full successful drive now also casts a
/// trailing `StreamCompleted` (see `completed_stream_is_tagged_stream_completed_not_complete`).
/// Splitting the two catchers matters: a single test asserting the whole
/// two-element vec invites a later "simplification" to `phases[0]` that
/// would silently delete the completion-tag guard along with it.
#[tokio::test]
async fn stream_acquisition_is_tagged_stream_acquired_not_complete() {
    let mut gw = test_gateway();
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "noop".to_string(),
        }))
        .await;
    let phases = Arc::new(std::sync::Mutex::new(Vec::new()));
    gw.recorders.push(Arc::new(PhaseRecorder(phases.clone())));

    let _ = collect_stream(&gw, &chat_request()).await;

    let recorded = phases.lock().unwrap();
    assert_eq!(
        recorded.first().copied(),
        Some(crate::gates::AttemptPhase::StreamAcquired),
        "a stream acquisition must be tagged StreamAcquired, not Complete: {recorded:?}"
    );
}

/// SP-ROUTE-1 Task 5 review (Minor 1) — the sibling catcher this split
/// preserves: a successfully-drained stream's completion outcome must be
/// tagged `StreamCompleted`, never `Complete` (which would inject generation
/// time into `mean_latency_ms` — exactly the span-pooling Task 4 fixed).
#[tokio::test]
async fn completed_stream_is_tagged_stream_completed_not_complete() {
    let mut gw = test_gateway();
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "noop".to_string(),
        }))
        .await;
    let phases = Arc::new(std::sync::Mutex::new(Vec::new()));
    gw.recorders.push(Arc::new(PhaseRecorder(phases.clone())));

    let _ = collect_stream(&gw, &chat_request()).await;

    assert_eq!(
        *phases.lock().unwrap(),
        vec![
            crate::gates::AttemptPhase::StreamAcquired,
            crate::gates::AttemptPhase::StreamCompleted
        ],
        "a successfully-drained stream must cast a trailing StreamCompleted outcome, not Complete"
    );
}

/// Kills the `stream.rs` setup-failure phase flip. Same driving requirement
/// as above: `collect_stream` actually polls the generator body where the
/// setup-failure dispatch lives. "B" has no adapter registered, so the walk
/// exhausts (a terminal Error event) after "A"'s one real setup failure.
#[tokio::test]
async fn stream_setup_failure_is_tagged_complete() {
    let mut gw = ab_gateway(ab_chain_config(vec![]));
    register_stream_err(&gw, "A", || GatewayError::ProviderError {
        adapter: "A".into(),
        message: "boom".into(),
        status: Some(500),
    })
    .await;
    let phases = Arc::new(std::sync::Mutex::new(Vec::new()));
    gw.recorders.push(Arc::new(PhaseRecorder(phases.clone())));

    let _ = collect_stream(&gw, &chat_request()).await;

    assert_eq!(
        *phases.lock().unwrap(),
        vec![crate::gates::AttemptPhase::Complete],
        "a stream setup failure is final and must be tagged Complete"
    );
}

/// SP-ROUTE-1 Task 5 review (Critical 1) — the mid-stream failure terminus
/// has no phase-tag test at all: `AttemptPhase::StreamCompleted` → `Complete`
/// on that dispatch survived the whole suite. `Complete` contributes a
/// LATENCY of generation time, so a stream dying after 9s would inject
/// 9000ms into `mean_latency_ms` — precisely the span-pooling Task 4 fixed,
/// and what Task 9 sorts on.
#[tokio::test]
async fn stream_mid_failure_is_tagged_stream_completed_not_complete() {
    let mut gw = test_gateway();
    gw.adapters
        .register_chat(Arc::new(FakeStreamMidFailer {
            id: "noop".to_string(),
        }))
        .await;
    let phases = Arc::new(std::sync::Mutex::new(Vec::new()));
    gw.recorders.push(Arc::new(PhaseRecorder(phases.clone())));

    let _ = collect_stream(&gw, &chat_request()).await;

    assert_eq!(
        *phases.lock().unwrap(),
        vec![
            crate::gates::AttemptPhase::StreamAcquired,
            crate::gates::AttemptPhase::StreamCompleted
        ],
        "a stream dying mid-way must tag its completion StreamCompleted, not Complete"
    );
}

/// Task 4 review (Important 2): deleting `PerformanceRecorder` from
/// `build_recorders` passed 342/342 — nothing exercised the wiring between
/// `Gateway::record_outcome` and `Gateway::performance_stats`. This proves the
/// whole path end-to-end on a real `Gateway`: a real outcome in, the exact
/// units out (50 tokens / 1000ms == 50 tok/s) at the boundary a caller sees.
#[test]
fn record_outcome_feeds_performance_stats_through_the_real_gateway() {
    let gw = test_gateway();

    // Asserted BEFORE any outcome is recorded, so the later `expect` cannot be
    // satisfied by some fallback/default — only a real write makes this `Some`.
    assert!(
        gw.performance_stats("r:m").is_none(),
        "no attempt has been recorded yet"
    );

    gw.record_outcome(&crate::gates::AttemptOutcome {
        endpoint: "r:m",
        router: "r",
        success: true,
        error: None,
        duration_ms: 1000,
        output_tokens: Some(50),
        phase: crate::gates::AttemptPhase::Complete,
    });

    let stats = gw
        .performance_stats("r:m")
        .expect("the recorder just wrote a live sample");
    assert_eq!(stats.samples, 1);
    assert!(
        (stats.mean_tokens_per_sec - 50.0).abs() < 1e-9,
        "50 tokens in 1000ms is 50 tok/s at the Gateway boundary, got {}",
        stats.mean_tokens_per_sec
    );
}

#[tokio::test]
async fn execute_update_config_takes_effect() {
    let gw = test_gateway();
    register_noop(&gw).await;

    // First: verify execute works
    let response = gw.execute(&chat_request()).await;
    assert!(response.is_ok());

    // Update config to empty — no routers, no models, no chains
    gw.update_config(GatewayConfig::default()).await;

    // Now execute should fail with NotConfigured (empty config)
    let result = gw.execute(&chat_request()).await;
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), GatewayError::NotConfigured));
}

// --- FailingAdapter for error/fallback path tests ---

pub(super) struct FailingAdapter {
    pub(super) error: GatewayError,
}

impl crate::adapters::capability::Model for FailingAdapter {
    fn id(&self) -> &str {
        "failing"
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for FailingAdapter {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        // Clone the configured error to return each time.
        match &self.error {
            GatewayError::ProviderError {
                adapter,
                message,
                status,
            } => Err(GatewayError::ProviderError {
                adapter: adapter.clone(),
                message: message.clone(),
                status: *status,
            }),
            GatewayError::Authentication { adapter, message } => {
                Err(GatewayError::Authentication {
                    adapter: adapter.clone(),
                    message: message.clone(),
                })
            }
            GatewayError::RateLimit {
                adapter,
                retry_after_ms,
            } => Err(GatewayError::RateLimit {
                adapter: adapter.clone(),
                retry_after_ms: *retry_after_ms,
            }),
            GatewayError::Timeout {
                adapter,
                model,
                duration_ms,
            } => Err(GatewayError::Timeout {
                adapter: adapter.clone(),
                model: model.clone(),
                duration_ms: *duration_ms,
            }),
            _ => Err(GatewayError::ProviderError {
                adapter: "failing".into(),
                message: "generic failure".into(),
                status: None,
            }),
        }
    }
}

/// An adapter that answers correctly but slowly (400ms) — the fixture for
/// the per-request timeout (gh#96): a 50ms deadline must cut it off, no
/// deadline lets it through.
pub(super) struct SlowAdapter;

impl crate::adapters::capability::Model for SlowAdapter {
    fn id(&self) -> &str {
        "failing"
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for SlowAdapter {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        Ok(crate::types::io::ChatResponse {
            content: Some("slow but answered".to_string()),
            tool_calls: Vec::new(),
            usage: None,
            model: None,
            finish_reason: None,
            degraded: false,
        })
    }
}

/// Config with a failing adapter as primary and noop as fallback.
pub(super) fn test_config_with_failing_and_noop() -> GatewayConfig {
    let mut routers = HashMap::new();
    routers.insert(
        "failing".to_string(),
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

    let mut models = HashMap::new();
    models.insert(
        "fail-model".to_string(),
        ModelConfig {
            id: "fail-model".to_string(),
            api_model_id: None,
            provider: "failing".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );
    models.insert(
        "noop".to_string(),
        ModelConfig {
            id: "noop".to_string(),
            api_model_id: None,
            provider: "noop".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );

    let mut chains = HashMap::new();
    chains.insert(
        "chat_chain".to_string(),
        FallbackChainConfig {
            id: "chat_chain".to_string(),
            capability: Capability::TextChat,
            models: vec![
                ChainEntry {
                    model: "fail-model".to_string(),
                    router: Some("failing".to_string()),
                    api_model_id: None,
                    priority: 1,
                    plane: Default::default(),
                },
                ChainEntry {
                    model: "noop".to_string(),
                    router: Some("noop".to_string()),
                    api_model_id: None,
                    priority: 2,
                    plane: Default::default(),
                },
            ],
            fallback_triggers: vec![
                FallbackTrigger::ProviderError,
                FallbackTrigger::Timeout,
                FallbackTrigger::RateLimit,
            ],
        },
    );

    GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    }
}

/// Helper: gateway with a failing adapter registered.
pub(super) fn test_gateway_with_chain() -> Gateway {
    let config = test_config_with_failing_and_noop();
    let adapters = AdapterRegistry::new();
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    Gateway::new(config, adapters, cb)
}

pub(super) async fn register_failing(gw: &Gateway, error: GatewayError) {
    gw.adapters
        .register_chat(Arc::new(FailingAdapter { error }))
        .await;
}

/// Like `test_gateway_with_chain` but with caller-chosen fallback triggers on
/// the `failing`→`noop` chain, so a test can prove the classify()-driven
/// in-flight fallover is independent of the configured trigger set (design
/// §3.1).
pub(super) fn gateway_with_triggers(triggers: Vec<FallbackTrigger>) -> Gateway {
    let mut config = test_config_with_failing_and_noop();
    config
        .chains
        .get_mut("chat_chain")
        .expect("chat_chain exists")
        .fallback_triggers = triggers;
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    Gateway::new(config, AdapterRegistry::new(), cb)
}

/// Readiness probe returning canned phases per model (Absent for unknown ids).
pub(super) struct FakeProbe {
    pub(super) phases: HashMap<String, kernel::ProvisionPhase>,
}

#[async_trait::async_trait]
impl kernel::ReadinessProbe for FakeProbe {
    async fn phase(&self, model: &str) -> kernel::ProvisionPhase {
        self.phases
            .get(model)
            .cloned()
            .unwrap_or(kernel::ProvisionPhase::Absent)
    }
    async fn status_all(&self) -> Vec<(String, kernel::ProvisionPhase)> {
        self.phases
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

#[tokio::test]
async fn exhaustion_with_in_flight_candidate_degrades_to_model_not_ready() {
    // Single-candidate chain, no adapter registered → the candidate fails
    // (no adapter) and the chain exhausts. With a probe reporting the model
    // still downloading, exhaustion degrades to a terminal ModelNotReady
    // rather than the generic AllAttemptsFailed.
    let mut phases = HashMap::new();
    phases.insert(
        "noop".to_string(),
        kernel::ProvisionPhase::Downloading {
            done: 3,
            total: Some(10),
        },
    );
    let gw = test_gateway().with_readiness(Arc::new(FakeProbe { phases }));

    match gw.execute(&chat_request()).await.unwrap_err() {
        GatewayError::ModelNotReady { model, phase } => {
            assert_eq!(model, "noop");
            assert_eq!(
                phase,
                kernel::ProvisionPhase::Downloading {
                    done: 3,
                    total: Some(10)
                }
            );
        }
        other => panic!("expected ModelNotReady, got: {other}"),
    }
}

#[tokio::test]
async fn ready_fallback_succeeds_even_with_probe_attached() {
    // Primary candidate ("failing" router) has no adapter registered — still
    // provisioning — so the walk falls through to the registered noop. The
    // request succeeds before exhaustion, so the probe is never consulted and
    // no ModelNotReady is produced.
    let gw = test_gateway_with_chain();
    register_noop(&gw).await; // registers "noop"; "failing" is left unregistered
    let mut phases = HashMap::new();
    phases.insert(
        "fail-model".to_string(),
        kernel::ProvisionPhase::Downloading {
            done: 1,
            total: Some(4),
        },
    );
    phases.insert("noop".to_string(), kernel::ProvisionPhase::Ready);
    let gw = gw.with_readiness(Arc::new(FakeProbe { phases }));

    let response = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(response.model, Some("noop".to_string()));
    assert!(
        response.attempts.len() >= 2,
        "primary was attempted, then fell back to the ready candidate"
    );
}

#[tokio::test]
async fn exhaustion_without_probe_still_returns_all_attempts_failed() {
    // No probe attached → byte-identical to before this seam: chain
    // exhaustion with no adapter yields AllAttemptsFailed, not ModelNotReady.
    let gw = test_gateway();
    match gw.execute(&chat_request()).await.unwrap_err() {
        GatewayError::AllAttemptsFailed { .. } => {}
        other => panic!("expected AllAttemptsFailed, got: {other}"),
    }
}

#[tokio::test]
async fn execute_fallback_on_provider_error() {
    let gw = test_gateway_with_chain();
    register_failing(
        &gw,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "server error".into(),
            status: Some(500),
        },
    )
    .await;
    register_noop(&gw).await;

    let response = gw.execute(&chat_request()).await.unwrap();
    // Should have fallen back to noop after failing adapter errors
    assert_eq!(response.model, Some("noop".to_string()));
    assert!(response.attempts.len() >= 2);
    // First attempt should be failed
    assert_eq!(
        response.attempts[0].status,
        crate::types::trace::AttemptStatus::Failed
    );
    assert!(response.attempts[0].fallback_triggered);
    // Second attempt should be the noop success
    assert_eq!(
        response.attempts[1].status,
        crate::types::trace::AttemptStatus::Success
    );
}

#[tokio::test]
async fn timeout_cools_router_and_next_selection_skips_it() {
    // A `Timeout` outcome on "failing" is a transport-level fault: the
    // write-side `ConnectionCooldownSink` (registered in `Gateway::new`)
    // should cool the whole router, so the read-side `ConnectionCooldownGate`
    // skips its candidate on the very next selection.
    let gw = test_gateway_with_chain();
    register_failing(
        &gw,
        GatewayError::Timeout {
            adapter: "failing".into(),
            model: "fail-model".into(),
            duration_ms: 1,
        },
    )
    .await;
    register_noop(&gw).await;

    // First execute: "failing" times out (a configured fallback trigger), the
    // chain falls over to noop, and the outcome cools router "failing".
    let response = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(response.model, Some("noop".to_string()));
    assert_eq!(response.attempts.len(), 2);
    assert_eq!(response.attempts[0].adapter, "failing");

    let until = gw.cooldown.cooling_until("failing");
    assert!(
        until.is_some_and(|u| u > Instant::now()),
        "a Timeout outcome should start an active cooldown for router 'failing'"
    );

    // Second execute: "failing" is now skipped at selection (Cooling), so
    // only noop is attempted — one successful attempt, no fallback needed.
    let response2 = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(response2.model, Some("noop".to_string()));
    assert_eq!(response2.attempts.len(), 1);
    assert_eq!(response2.attempts[0].adapter, "noop");
}

#[tokio::test]
async fn a_request_timeout_falls_back_to_the_next_candidate() {
    // A `timeout_ms` on the request bounds each attempt (gh#96): the 400ms
    // slow adapter overruns a 50ms deadline, ends as GatewayError::Timeout,
    // and the chain falls over to noop.
    let gw = test_gateway_with_chain();
    gw.adapters.register_chat(Arc::new(SlowAdapter)).await;
    register_noop(&gw).await;

    let mut req = chat_request();
    req.timeout_ms = Some(50);
    let response = gw.execute(&req).await.unwrap();
    assert_eq!(response.model, Some("noop".to_string()));
    assert_eq!(response.attempts.len(), 2);
    assert_eq!(response.attempts[0].adapter, "failing");
    assert!(
        response.attempts[0]
            .error
            .as_deref()
            .unwrap()
            .contains("timeout"),
        "{:?}",
        response.attempts[0].error
    );

    // Without the deadline, the same slow attempt answers — proving the
    // deadline, not the adapter, caused the fallback. Fresh gateway: the
    // timeout above cooled router "failing".
    let gw = test_gateway_with_chain();
    gw.adapters.register_chat(Arc::new(SlowAdapter)).await;
    register_noop(&gw).await;
    let response2 = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(response2.attempts.len(), 1);
    assert_eq!(response2.attempts[0].adapter, "failing");
}

#[tokio::test]
async fn a_split_plane_chain_records_per_step_location_in_one_trace() {
    use crate::types::config::Plane;
    use crate::types::trace::ExecutionLocation;

    // Chain: local step first (fails), cloud step second (serves). The
    // unified trace records where each step ran (gh#37).
    let mut config = test_config_with_failing_and_noop();
    config.chains.get_mut("chat_chain").unwrap().models[0].plane = Plane::Local;
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);
    register_failing(
        &gw,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "boom".into(),
            status: None,
        },
    )
    .await;
    register_noop(&gw).await;

    // One call, one response — but the attempts carry the per-step location:
    // the failed local step and the serving cloud step, in order. (The
    // persisted ExecutionTrace mirrors attempt[1]'s location into its own
    // top-level field via the serving-attempt lookup in build_trace.)
    let response = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(response.attempts.len(), 2);
    assert_eq!(
        response.attempts[0].location,
        Some(ExecutionLocation {
            plane: Plane::Local,
            region: None
        }),
        "first step ran locally"
    );
    assert_eq!(
        response.attempts[1].location,
        Some(ExecutionLocation {
            plane: Plane::Cloud,
            region: None
        }),
        "second step ran in the cloud"
    );
}

#[tokio::test]
async fn a_direct_dispatch_records_the_routers_plane() {
    use crate::types::config::Plane;
    use crate::types::trace::ExecutionLocation;

    // gh#237: no chain entry — the attempt location comes from the router's
    // declared plane, so a direct call to an on-device router is not
    // recorded as cloud.
    let mut config = test_config_with_failing_and_noop();
    config.routers.get_mut("noop").unwrap().plane = Plane::Local;
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);
    register_noop(&gw).await;

    let mut req = chat_request();
    req.model = Some("noop".to_string());
    req.router = Some("noop".to_string());
    let response = gw.execute(&req).await.unwrap();
    assert_eq!(response.attempts.len(), 1);
    assert_eq!(
        response.attempts[0].location,
        Some(ExecutionLocation {
            plane: Plane::Local,
            region: None
        }),
        "direct dispatch records the router's declared plane"
    );
}

#[tokio::test]
async fn a_401_on_a_bearer_router_is_a_refresh_signal_not_a_lockout() {
    // gh#36: a 401 on a bearer-marked router surfaces as TokenExpired and
    // does NOT lock the model out — the consumer refreshes its bearer and
    // calls again.
    let mut config = test_config_with_failing_and_noop();
    config.routers.get_mut("failing").unwrap().bearer_token =
        Some("oauth-access-token".to_string());
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);
    register_failing(
        &gw,
        GatewayError::Authentication {
            adapter: "failing".into(),
            message: "token expired".into(),
        },
    )
    .await;
    register_noop(&gw).await;

    let res = gw.execute(&chat_request()).await;
    assert!(
        res.is_err(),
        "no fallback: TokenExpired is a consumer signal"
    );
    let err = res.unwrap_err();
    assert!(
        matches!(err, GatewayError::AllAttemptsFailed { .. }),
        "single-candidate chain surfaces the failure, got {err:?}"
    );

    // The second call still attempts "failing" FIRST — no terminal lockout
    // (a locked-out model would be skipped and NOOP would serve instead).
    let err2 = gw.execute(&chat_request()).await.unwrap_err();
    let detail = format!("{err2:?}");
    assert!(
        detail.contains("failing") && detail.contains("token expired"),
        "the second call must still reach the bearer router first: {detail}"
    );
}

#[tokio::test]
async fn a_401_on_a_byok_router_still_locks_out() {
    // gh#36 the other way: BYOK semantics are unchanged — a 401 on a router
    // without a bearer credential locks the model out terminally.
    let gw = test_gateway_with_chain();
    register_failing(
        &gw,
        GatewayError::Authentication {
            adapter: "failing".into(),
            message: "bad key".into(),
        },
    )
    .await;
    register_noop(&gw).await;

    // gh#196: the failed attempt still locks its endpoint terminally, but the
    // walk is scoped to the failing router — the other-router noop serves the
    // same call rather than the 401 failing the whole chain.
    let response = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(response.model, Some("noop".to_string()));
    let entry = gw
        .model_lockout
        .get("failing:fail-model")
        .expect("the BYOK 401 still records its terminal lockout");
    assert_eq!(entry.reason, crate::gates::lockout::LockReason::Auth);
    assert!(entry.until.is_none());
    // The terminal lockout skips "failing" on the next call: noop serves with
    // a single attempt (the locked endpoint is never dispatched).
    let response2 = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(response2.model, Some("noop".to_string()));
    assert_eq!(response2.attempts.len(), 1);
    assert_eq!(response2.attempts[0].adapter, "noop");
}

#[tokio::test]
async fn with_resilience_overrides_cooldown_base() {
    // A gateway tuned with a very short `cooldown_base` (50ms) must cool the
    // router for ~50ms, NOT the 30s default: `with_resilience` rebuilds the
    // recorder pipeline from the config while preserving the SAME shared
    // `cooldown` store, so the gate reads what the (reconfigured) sink writes.
    let gw = test_gateway_with_chain().with_resilience(crate::resilience::ResilienceConfig {
        cooldown_base: std::time::Duration::from_millis(50),
        ..Default::default()
    });
    register_failing(
        &gw,
        GatewayError::Timeout {
            adapter: "failing".into(),
            model: "fail-model".into(),
            duration_ms: 1,
        },
    )
    .await;
    register_noop(&gw).await;

    // Execute so "failing" times out and gets cooled by the rebuilt sink.
    let response = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(response.model, Some("noop".to_string()));

    let until = gw.cooldown.cooling_until("failing").expect("cooled");
    let now = std::time::Instant::now();
    assert!(
        until <= now + std::time::Duration::from_millis(500),
        "custom 50ms base, not 30s"
    );
}

/// `with_resilience` rebuilds the `PerformanceStore` (M3), unlike
/// cooldown/lockout which it reuses in place — and nothing exercised that
/// rebuild path. Two mutations survive without this test: (a) swapping the
/// store-rebuild above `build_recorders` so the recorders write to an
/// ORPHANED store — `performance_stats` then returns `None` forever on any
/// `.with_resilience(...)` gateway; (b) using the `DEFAULT_PERF_*` constants
/// instead of the config's fields, silently ignoring operator tuning.
#[test]
fn with_resilience_rewires_and_applies_the_performance_store() {
    let gw = test_gateway_with_chain().with_resilience(crate::resilience::ResilienceConfig {
        perf_samples: 1,
        ..Default::default()
    });

    gw.record_outcome(&crate::gates::AttemptOutcome {
        endpoint: "r:m",
        router: "r",
        success: true,
        error: None,
        duration_ms: 100,
        output_tokens: None,
        phase: crate::gates::AttemptPhase::Complete,
    });
    let s = gw
        .performance_stats("r:m")
        .expect("the rebuilt recorder must write to the store the Gateway reads");
    assert_eq!(s.samples, 1);

    gw.record_outcome(&crate::gates::AttemptOutcome {
        endpoint: "r:m",
        router: "r",
        success: true,
        error: None,
        duration_ms: 900,
        output_tokens: None,
        phase: crate::gates::AttemptPhase::Complete,
    });
    let s = gw.performance_stats("r:m").expect("still live");
    assert_eq!(s.samples, 1, "the configured perf_samples=1 caps the ring");
    assert!(
        (s.mean_latency_ms - 900.0).abs() < 1e-9,
        "the ring kept only the newest sample, got {}",
        s.mean_latency_ms
    );
}

#[tokio::test]
async fn default_gateway_still_uses_30s_cooldown() {
    // The SAME setup WITHOUT `with_resilience` preserves today's behavior: the
    // default recorder pipeline cools the router for the 30s default.
    let gw = test_gateway_with_chain();
    register_failing(
        &gw,
        GatewayError::Timeout {
            adapter: "failing".into(),
            model: "fail-model".into(),
            duration_ms: 1,
        },
    )
    .await;
    register_noop(&gw).await;

    let response = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(response.model, Some("noop".to_string()));

    let until = gw.cooldown.cooling_until("failing").expect("cooled");
    let now = std::time::Instant::now();
    assert!(
        until > now + std::time::Duration::from_secs(25),
        "the 30s default cooldown is preserved"
    );
}

#[tokio::test]
async fn quota_403_locks_model_and_next_selection_skips_it() {
    // A 403-quota outcome on "failing" is a classified provider limit: the
    // write-side `ModelLockoutSink` (registered in `Gateway::new`) locks the
    // endpoint `failing:fail-model`, so the read-side `ModelLockoutGate` skips
    // that candidate on the very next selection and the chain never attempts it.
    let gw = test_gateway_with_chain();
    register_failing(
        &gw,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "quota exceeded".into(),
            status: Some(403),
        },
    )
    .await;
    register_noop(&gw).await;

    // First execute: "failing" returns the 403-quota (a configured ProviderError
    // fallback trigger), the chain falls over to noop, and the sink locks the
    // endpoint. Both candidates are attempted this time.
    let response = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(response.model, Some("noop".to_string()));
    assert_eq!(response.attempts.len(), 2);
    assert_eq!(response.attempts[0].adapter, "failing");

    // The sink classified the 403-quota body and wrote the SHARED lockout store:
    // a timed (recoverable) QuotaExhausted lock, active into the future.
    let entry = gw
        .model_lockout
        .get("failing:fail-model")
        .expect("sink should have locked failing:fail-model");
    assert_eq!(
        entry.reason,
        crate::gates::lockout::LockReason::QuotaExhausted
    );
    assert!(
        entry.until.is_some_and(|u| u > Instant::now()),
        "a quota lock is timed and currently active"
    );

    // Second execute: the endpoint is now skipped at selection (LockedOut), so
    // only noop is attempted — a single successful attempt, no fallback. This is
    // the non-vacuous proof: if the sink had not fired or the store were not
    // shared with the gate, "failing" would be attempted first (two attempts).
    let response2 = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(response2.model, Some("noop".to_string()));
    assert_eq!(response2.attempts.len(), 1);
    assert_eq!(response2.attempts[0].adapter, "noop");
}

#[tokio::test]
async fn provider_500_does_not_lock_model() {
    // A 500 `ProviderError` triggers fallback but is NOT a provider limit, so
    // `classify` returns `None` and the sink locks nothing — "failing" is still
    // attempted first on the next selection.
    let gw = test_gateway_with_chain();
    register_failing(
        &gw,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "server error".into(),
            status: Some(500),
        },
    )
    .await;
    register_noop(&gw).await;

    let response = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(response.model, Some("noop".to_string()));
    assert_eq!(response.attempts.len(), 2);
    assert!(
        gw.model_lockout.get("failing:fail-model").is_none(),
        "a 500 is not a provider limit → nothing locked"
    );

    // Second execute: with nothing locked, "failing" is still attempted first
    // and again falls over to noop (two attempts) — proving the absence of a
    // lock is behavioral, not just an empty store.
    let response2 = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(response2.model, Some("noop".to_string()));
    assert_eq!(response2.attempts.len(), 2);
    assert_eq!(response2.attempts[0].adapter, "failing");
}

#[tokio::test]
async fn no_fallback_when_disabled_stops_at_primary() {
    // `allow_fallback = false` (workspace "Automatic fallback" off): a
    // ProviderError on the primary is normally fallback-eligible, but with
    // fallback disabled the engine must NOT step down to the ready noop —
    // it returns the primary's failure with a single attempt. Guards the
    // admin toggle against becoming cosmetic.
    let gw = test_gateway_with_chain();
    register_failing(
        &gw,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "server error".into(),
            status: Some(500),
        },
    )
    .await;
    register_noop(&gw).await; // registered + ready, but must never be reached

    let req = InferenceRequest {
        allow_fallback: false,
        ..chat_request()
    };
    match gw.execute(&req).await.unwrap_err() {
        GatewayError::AllAttemptsFailed { attempts, .. } => {
            assert_eq!(
                attempts, 1,
                "only the primary candidate is attempted when fallback is disabled"
            );
        }
        other => panic!("expected AllAttemptsFailed (no fallback), got: {other}"),
    }
}

// --- Task 3: classify()-driven in-flight fallover (design §3.1) ---
//
// The candidate walk's fallover decision is driven by the SAME `classify()`
// used for next-request lockout: a RECOVERABLE provider limit (429 / 403-quota)
// demotes to the next candidate on THIS request even without a configured
// trigger; a TERMINAL one (401 / 403-credits) stops; a non-limit error keeps
// the configured `should_trigger_fallback` semantics. "Served by B" == the
// request completes on the second candidate (`response.model == "noop"`).

/// A 429 with NO `RateLimit` trigger configured now falls over to the next
/// candidate (recoverable). Pre-§3.1 this STOPPED at the primary.
#[tokio::test]
async fn recoverable_rate_limit_falls_over_without_trigger() {
    let gw = gateway_with_triggers(vec![]);
    register_failing(
        &gw,
        GatewayError::RateLimit {
            adapter: "failing".into(),
            retry_after_ms: None,
        },
    )
    .await;
    register_noop(&gw).await;

    let response = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(
        response.model,
        Some("noop".to_string()),
        "a recoverable 429 must demote to the next candidate (served by B)"
    );
    assert_eq!(response.attempts.len(), 2);
    assert_eq!(response.attempts[0].adapter, "failing");
    assert!(response.attempts[0].fallback_triggered);
}

/// A 403-quota body with NO `ProviderError` trigger configured now falls over
/// (recoverable). Pre-§3.1 this STOPPED at the primary.
#[tokio::test]
async fn recoverable_quota_403_falls_over_without_trigger() {
    let gw = gateway_with_triggers(vec![]);
    register_failing(
        &gw,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "quota exceeded".into(),
            status: Some(403),
        },
    )
    .await;
    register_noop(&gw).await;

    let response = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(
        response.model,
        Some("noop".to_string()),
        "a recoverable 403-quota must demote to the next candidate (served by B)"
    );
    assert_eq!(response.attempts.len(), 2);
    assert_eq!(response.attempts[0].adapter, "failing");
    assert!(response.attempts[0].fallback_triggered);
}

/// A terminal 403-credits body stops ITS ROUTER even WITH `ProviderError`
/// configured as a trigger: the same-router second candidate is skipped
/// un-attempted (its shared credential is dead), and every candidate being
/// gated, exhaustion is `AllGated` with the top-up remedy (gh#196).
#[tokio::test]
async fn terminal_credits_403_stops_even_with_trigger() {
    use crate::types::error::HumanAction;
    let gw = same_router_only_chain_gateway(vec![FallbackTrigger::ProviderError]);
    register_failing(
        &gw,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "insufficient credits".into(),
            status: Some(403),
        },
    )
    .await;

    match gw.execute(&chat_request()).await.unwrap_err() {
        GatewayError::AllGated {
            resume_after,
            human_action,
            ..
        } => {
            assert!(
                resume_after.is_none(),
                "a terminal credits gate has no wake-up deadline"
            );
            assert_eq!(
                human_action,
                Some(HumanAction::TopUpCredits),
                "a terminal credits limit stops its router; the remedy is top-up"
            );
        }
        other => panic!("expected AllGated, got: {other}"),
    }
}

/// A 3-candidate chain for gh#196's per-router scoping tests:
/// `[fail-model@failing, fail-model-2@failing, noop@noop]`. The first two
/// entries share one router (and therefore one credential — dispatch and the
/// per-request credential override are both keyed by router name); the third
/// entry runs on another router with its own credential.
pub(super) fn a_fail_a2_b_chain_gateway(triggers: Vec<FallbackTrigger>) -> Gateway {
    let mut routers = HashMap::new();
    for r in ["failing", "noop"] {
        routers.insert(
            r.to_string(),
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
    }
    let mut models = HashMap::new();
    for (id, provider) in [
        ("fail-model", "failing"),
        ("fail-model-2", "failing"),
        ("noop", "noop"),
    ] {
        models.insert(
            id.to_string(),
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
            },
        );
    }
    let mut chains = HashMap::new();
    chains.insert(
        "chat_chain".to_string(),
        FallbackChainConfig {
            id: "chat_chain".to_string(),
            capability: Capability::TextChat,
            models: vec![
                ChainEntry {
                    model: "fail-model".to_string(),
                    router: Some("failing".to_string()),
                    api_model_id: None,
                    priority: 1,
                    plane: Default::default(),
                },
                ChainEntry {
                    model: "fail-model-2".to_string(),
                    router: Some("failing".to_string()),
                    api_model_id: None,
                    priority: 2,
                    plane: Default::default(),
                },
                ChainEntry {
                    model: "noop".to_string(),
                    router: Some("noop".to_string()),
                    api_model_id: None,
                    priority: 3,
                    plane: Default::default(),
                },
            ],
            fallback_triggers: triggers,
        },
    );
    let config = GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    Gateway::new(config, AdapterRegistry::new(), cb)
}

/// A same-router-only chain for gh#196's exhaustion tests:
/// `[fail-model@failing, fail-model-2@failing]`. After a terminal failure on
/// `failing`, the second entry is dead-router-skipped, the walk exhausts, and
/// every candidate is gated — so exhaustion is `AllGated`, not
/// `AllAttemptsFailed`.
pub(super) fn same_router_only_chain_gateway(triggers: Vec<FallbackTrigger>) -> Gateway {
    let mut routers = HashMap::new();
    routers.insert(
        "failing".to_string(),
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
    let mut models = HashMap::new();
    for id in ["fail-model", "fail-model-2"] {
        models.insert(
            id.to_string(),
            ModelConfig {
                id: id.to_string(),
                api_model_id: None,
                provider: "failing".to_string(),
                family: None,
                capabilities: vec![Capability::TextChat],
                context_window: 4096,
                max_output_tokens: 1024,
                pricing: None,
                catalog: None,
                supports_structured_output: true,
                supports_tool_calling: true,
                supports_vision: true,
            },
        );
    }
    let mut chains = HashMap::new();
    chains.insert(
        "chat_chain".to_string(),
        FallbackChainConfig {
            id: "chat_chain".to_string(),
            capability: Capability::TextChat,
            models: vec![
                ChainEntry {
                    model: "fail-model".to_string(),
                    router: Some("failing".to_string()),
                    api_model_id: None,
                    priority: 1,
                    plane: Default::default(),
                },
                ChainEntry {
                    model: "fail-model-2".to_string(),
                    router: Some("failing".to_string()),
                    api_model_id: None,
                    priority: 2,
                    plane: Default::default(),
                },
            ],
            fallback_triggers: triggers,
        },
    );
    let config = GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    Gateway::new(config, AdapterRegistry::new(), cb)
}

/// gh#196: a terminal 401 on one router/credential falls over to a candidate
/// on ANOTHER router — it no longer stops the whole chain — and the failed
/// router's lockout is still recorded exactly as before.
#[tokio::test]
async fn terminal_401_falls_over_to_other_router_and_records_lockout() {
    let gw = gateway_with_triggers(vec![]);
    register_failing(
        &gw,
        GatewayError::Authentication {
            adapter: "failing".into(),
            message: "bad key".into(),
        },
    )
    .await;
    register_noop(&gw).await;

    let response = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(
        response.model,
        Some("noop".to_string()),
        "a terminal 401 on the failing router must fall over to the other router"
    );
    assert_eq!(response.attempts.len(), 2);
    assert_eq!(response.attempts[0].adapter, "failing");
    assert_eq!(response.attempts[1].adapter, "noop");
    let entry = gw
        .model_lockout
        .get("failing:fail-model")
        .expect("the terminal 401 still records its per-endpoint lockout");
    assert_eq!(entry.reason, crate::gates::lockout::LockReason::Auth);
    assert!(
        entry.until.is_none(),
        "an auth lockout is terminal (until = None)"
    );
}

/// gh#196 second half: a same-router candidate after a terminal failure is
/// skipped WITHOUT being attempted (the dead credential would fail it too),
/// while a later other-router candidate still serves. The `ProviderError`
/// trigger is configured to prove the skip is not merely "the trigger did
/// not match": a terminal classification keeps the same-router candidate
/// un-attempted even when fallback for errors is on.
#[tokio::test]
async fn terminal_401_skips_same_router_candidate_but_serves_other_router() {
    let gw = a_fail_a2_b_chain_gateway(vec![FallbackTrigger::ProviderError]);
    register_failing(
        &gw,
        GatewayError::Authentication {
            adapter: "failing".into(),
            message: "bad key".into(),
        },
    )
    .await;
    register_noop(&gw).await;

    let response = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(
        response.model,
        Some("noop".to_string()),
        "the other-router candidate must serve after the same-router skip"
    );
    assert_eq!(
        response.attempts.len(),
        2,
        "A2 on the dead router is skipped un-attempted, not retried"
    );
    assert_eq!(response.attempts[0].model, "fail-model");
    assert_eq!(response.attempts[1].model, "noop");
    assert!(
        response.attempts.iter().all(|a| a.model != "fail-model-2"),
        "no attempt row may name the skipped same-router candidate"
    );
}

/// **SP-OPS-1.3 — `AllAttemptsFailed.retryable` discriminates the two ways exhaustion
/// is reached.** The gateway already classifies every attempt
/// (`exhaustion::contribution_for` → `Timed` / `Terminal` / `HardFailure`) and used to
/// discard that, leaving a caller to string-match provider prose in `errors`. These pin
/// the typed answer instead.
///
/// The two cases raise different variants — `AllGated` when every candidate is
/// gated (`Timed`/`Terminal` only), `AllAttemptsFailed { retryable }` when a
/// hard fault vetoes — which is exactly why the typed answer is needed rather
/// than string-matching provider prose in `errors`.
///
/// Terminal credits: a same-router chain gated entirely by a 403-credits
/// failure exhausts into `AllGated` with a top-up remedy. Waiting cannot fix
/// it — the remedy is human action, never a wake-up deadline (gh#196: the
/// failure dead-routers its router instead of `Stop`ping, and the same-router
/// remainder is skipped, so every candidate is gated).
#[tokio::test]
async fn a_terminal_credits_exhaustion_is_not_retryable() {
    use crate::types::error::HumanAction;
    let gw = same_router_only_chain_gateway(vec![FallbackTrigger::ProviderError]);
    register_failing(
        &gw,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "insufficient credits".into(),
            status: Some(403),
        },
    )
    .await;

    match gw.execute(&chat_request()).await.unwrap_err() {
        GatewayError::AllGated {
            resume_after,
            human_action,
            ..
        } => {
            assert!(
                resume_after.is_none(),
                "a terminal credits limit never clears on its own — retrying only burns money"
            );
            assert_eq!(
                human_action,
                Some(HumanAction::TopUpCredits),
                "the typed answer is a human-action remedy, not a retry"
            );
        }
        other => panic!("expected AllGated, got: {other}"),
    }
}

/// The other half: a 500 is a `HardFailure`, which may clear on its own. With fallback
/// disabled the single candidate exhausts, so this reaches `AllAttemptsFailed` by the
/// hard-fault route rather than the early-`Stop` one.
#[tokio::test]
async fn a_hard_fault_exhaustion_is_retryable() {
    let gw = gateway_with_triggers(vec![FallbackTrigger::ProviderError]);
    register_failing(
        &gw,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "boom".into(),
            status: Some(500),
        },
    )
    .await;
    register_noop(&gw).await;

    let req = InferenceRequest {
        allow_fallback: false,
        ..chat_request()
    };
    match gw.execute(&req).await.unwrap_err() {
        GatewayError::AllAttemptsFailed { retryable, .. } => assert!(
            retryable,
            "a 5xx is a non-limit fault that may clear — the orchestrator must be able to retry it"
        ),
        other => panic!("expected AllAttemptsFailed, got: {other}"),
    }
}

/// An unclassified 500 keeps the configured trigger semantics: WITH a
/// `ProviderError` trigger it falls over (the `classify()==None` branch defers
/// to `should_trigger_fallback`).
#[tokio::test]
async fn unclassified_500_falls_over_with_trigger() {
    let gw = gateway_with_triggers(vec![FallbackTrigger::ProviderError]);
    register_failing(
        &gw,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "boom".into(),
            status: Some(500),
        },
    )
    .await;
    register_noop(&gw).await;

    let response = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(response.model, Some("noop".to_string()));
    assert_eq!(response.attempts.len(), 2);
    assert_eq!(response.attempts[0].adapter, "failing");
    assert!(response.attempts[0].fallback_triggered);
}

/// The other half of the pin: an unclassified 500 WITHOUT a `ProviderError`
/// trigger STOPS — proving the `classify()==None` branch still honors
/// `should_trigger_fallback` (not a blanket fallover).
#[tokio::test]
async fn unclassified_500_stops_without_trigger() {
    let gw = gateway_with_triggers(vec![]);
    register_failing(
        &gw,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "boom".into(),
            status: Some(500),
        },
    )
    .await;
    register_noop(&gw).await;

    match gw.execute(&chat_request()).await.unwrap_err() {
        GatewayError::AllAttemptsFailed { attempts, .. } => assert_eq!(
            attempts, 1,
            "an unclassified 500 with no matching trigger stops (classify()==None)"
        ),
        other => panic!("expected AllAttemptsFailed, got: {other}"),
    }
}

/// Minimal config: one keyless router "cap" with one TextChat model on it.
pub(super) fn cap_config() -> GatewayConfig {
    let mut routers = HashMap::new();
    routers.insert(
        "cap".to_string(),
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
    let mut models = HashMap::new();
    models.insert(
        "cap-model".to_string(),
        ModelConfig {
            id: "cap-model".to_string(),
            api_model_id: None,
            provider: "cap".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );
    let mut chains = HashMap::new();
    chains.insert(
        "cap_chain".to_string(),
        FallbackChainConfig {
            id: "cap_chain".to_string(),
            capability: Capability::TextChat,
            models: vec![ChainEntry {
                model: "cap-model".to_string(),
                router: Some("cap".to_string()),
                api_model_id: None,
                priority: 1,
                plane: Default::default(),
            }],
            fallback_triggers: vec![],
        },
    );
    GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    }
}

#[tokio::test]
async fn per_call_credential_reaches_the_adapter() {
    use std::sync::Mutex;
    // Adapter that records the api_key on the RouterConfig it was dispatched with.
    struct Capturing {
        seen: Arc<Mutex<Option<String>>>,
    }
    impl crate::adapters::capability::Model for Capturing {
        fn uses_router_credential(&self) -> bool {
            true
        }

        fn id(&self) -> &str {
            "cap"
        }
    }
    #[async_trait::async_trait]
    impl crate::adapters::capability::ChatModel for Capturing {
        async fn chat(
            &self,
            cfg: &RouterConfig,
            _req: &crate::types::io::ChatRequest,
        ) -> Result<crate::types::io::ChatResponse, GatewayError> {
            *self.seen.lock().unwrap() = cfg.api_key.clone();
            Ok(crate::types::io::ChatResponse {
                content: Some("ok".into()),
                model: Some("cap-model".into()),
                ..Default::default()
            })
        }
    }

    let seen = Arc::new(Mutex::new(None));
    let adapters = AdapterRegistry::new();
    adapters
        .register_chat(Arc::new(Capturing { seen: seen.clone() }))
        .await;
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(cap_config(), adapters, cb);

    // The wrapper resolves the tenant's key and hands it to the engine per call.
    let mut req = chat_request();
    req.credentials
        .insert("cap".to_string(), "sekret-per-call".to_string());

    let resp = gw.execute(&req).await.unwrap();
    assert!(resp.success);
    assert_eq!(
        *seen.lock().unwrap(),
        Some("sekret-per-call".to_string()),
        "the per-call credential must reach the adapter as RouterConfig.api_key"
    );
}

#[tokio::test]
async fn per_call_credential_reaches_the_stream_adapter() {
    use crate::types::request::StreamChunk;
    use std::sync::Mutex;
    // Streaming adapter that records the api_key on the config it streams with.
    struct CapturingStreamer {
        seen: Arc<Mutex<Option<String>>>,
    }
    impl crate::adapters::capability::Model for CapturingStreamer {
        fn uses_router_credential(&self) -> bool {
            true
        }

        fn id(&self) -> &str {
            "cap"
        }
    }
    #[async_trait::async_trait]
    impl crate::adapters::capability::ChatModel for CapturingStreamer {
        async fn chat(
            &self,
            _cfg: &RouterConfig,
            _req: &crate::types::io::ChatRequest,
        ) -> Result<crate::types::io::ChatResponse, GatewayError> {
            Ok(crate::types::io::ChatResponse::default())
        }
        async fn chat_stream(
            &self,
            cfg: &RouterConfig,
            _req: &crate::types::io::ChatRequest,
        ) -> Result<
            std::pin::Pin<
                Box<dyn futures::Stream<Item = Result<StreamChunk, GatewayError>> + Send>,
            >,
            GatewayError,
        > {
            *self.seen.lock().unwrap() = cfg.api_key.clone();
            let chunks: Vec<Result<StreamChunk, GatewayError>> = vec![Ok(StreamChunk {
                content: "ok".to_string(),
                finish_reason: Some("stop".to_string()),
                usage: None,
                tool_calls: Vec::new(),
            })];
            Ok(Box::pin(futures::stream::iter(chunks)))
        }
    }

    let seen = Arc::new(Mutex::new(None));
    let adapters = AdapterRegistry::new();
    adapters
        .register_chat(Arc::new(CapturingStreamer { seen: seen.clone() }))
        .await;
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(cap_config(), adapters, cb);

    let mut req = chat_request();
    req.credentials
        .insert("cap".to_string(), "stream-sekret".to_string());

    let events = collect_stream(&gw, &req).await;
    assert!(
        events.iter().any(|e| matches!(e, StreamEvent::Done { .. })),
        "stream should complete with Done: {events:?}"
    );
    assert_eq!(
        *seen.lock().unwrap(),
        Some("stream-sekret".to_string()),
        "the per-call credential must reach the stream adapter as RouterConfig.api_key"
    );
}

#[tokio::test]
async fn execute_stops_on_auth_error() {
    // Authentication is terminal for ITS ROUTER (gh#196): the same-router
    // second candidate is skipped un-attempted, so the whole chain exhausts
    // into `AllGated` with a rotate-the-credential remedy. (On another
    // router, the same 401 now falls over — see
    // `terminal_401_falls_over_to_other_router_and_records_lockout`.)
    use crate::types::error::HumanAction;
    let gw = same_router_only_chain_gateway(vec![]);
    register_failing(
        &gw,
        GatewayError::Authentication {
            adapter: "failing".into(),
            message: "bad key".into(),
        },
    )
    .await;

    match gw.execute(&chat_request()).await.unwrap_err() {
        GatewayError::AllGated {
            resume_after,
            human_action,
            ..
        } => {
            assert!(
                resume_after.is_none(),
                "an auth gate has no wake-up deadline"
            );
            assert_eq!(
                human_action,
                Some(HumanAction::RotateCredential),
                "the auth remedy is to rotate the credential"
            );
        }
        other => panic!("Expected AllGated, got: {other}"),
    }
}

#[tokio::test]
async fn execute_all_fail_returns_error() {
    // Both adapters are failing — all candidates fail
    let mut routers = HashMap::new();
    routers.insert(
        "failing".to_string(),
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

    let mut models = HashMap::new();
    models.insert(
        "fail-model".to_string(),
        ModelConfig {
            id: "fail-model".to_string(),
            api_model_id: None,
            provider: "failing".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );

    let mut chains = HashMap::new();
    chains.insert(
        "chat_chain".to_string(),
        FallbackChainConfig {
            id: "chat_chain".to_string(),
            capability: Capability::TextChat,
            models: vec![ChainEntry {
                model: "fail-model".to_string(),
                router: Some("failing".to_string()),
                api_model_id: None,
                priority: 1,
                plane: Default::default(),
            }],
            fallback_triggers: vec![FallbackTrigger::ProviderError],
        },
    );

    let config = GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let adapters = AdapterRegistry::new();
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, adapters, cb);
    register_failing(
        &gw,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "error".into(),
            status: Some(500),
        },
    )
    .await;

    let result = gw.execute(&chat_request()).await;
    assert!(result.is_err());
    match result.unwrap_err() {
        GatewayError::AllAttemptsFailed { attempts, .. } => {
            assert_eq!(attempts, 1);
        }
        other => panic!("Expected AllAttemptsFailed, got: {other}"),
    }
}

#[tokio::test]
async fn execute_adapter_not_found() {
    // Config references a router "ghost" but no adapter is registered for it
    let mut routers = HashMap::new();
    routers.insert(
        "ghost".to_string(),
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

    let mut models = HashMap::new();
    models.insert(
        "ghost-model".to_string(),
        ModelConfig {
            id: "ghost-model".to_string(),
            api_model_id: None,
            provider: "ghost".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );
    models.insert(
        "noop".to_string(),
        ModelConfig {
            id: "noop".to_string(),
            api_model_id: None,
            provider: "noop".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );

    let mut chains = HashMap::new();
    chains.insert(
        "chat_chain".to_string(),
        FallbackChainConfig {
            id: "chat_chain".to_string(),
            capability: Capability::TextChat,
            models: vec![
                ChainEntry {
                    model: "ghost-model".to_string(),
                    router: Some("ghost".to_string()),
                    api_model_id: None,
                    priority: 1,
                    plane: Default::default(),
                },
                ChainEntry {
                    model: "noop".to_string(),
                    router: Some("noop".to_string()),
                    api_model_id: None,
                    priority: 2,
                    plane: Default::default(),
                },
            ],
            fallback_triggers: vec![FallbackTrigger::ProviderError],
        },
    );

    let config = GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let adapters = AdapterRegistry::new();
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, adapters, cb);
    // Only register noop — "ghost" has no adapter
    register_noop(&gw).await;

    let response = gw.execute(&chat_request()).await.unwrap();
    // Ghost adapter was skipped, noop should have handled it
    assert_eq!(response.model, Some("noop".to_string()));
    assert!(response.attempts.len() >= 2);
    assert!(
        response.attempts[0]
            .error
            .as_ref()
            .unwrap()
            .contains("no adapter registered")
    );
}

#[tokio::test]
async fn execute_all_fail_populates_attempts_detail() {
    // Chain: a failing provider (ProviderError, a fallback trigger) followed
    // by a router with no registered adapter. Both fail, so the terminal
    // AllAttemptsFailed must carry the full structured Attempt records.
    let mut routers = HashMap::new();
    for id in ["failing", "ghost"] {
        routers.insert(
            id.to_string(),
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
    }

    let mut models = HashMap::new();
    models.insert(
        "fail-model".to_string(),
        ModelConfig {
            id: "fail-model".to_string(),
            api_model_id: None,
            provider: "failing".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );
    models.insert(
        "ghost-model".to_string(),
        ModelConfig {
            id: "ghost-model".to_string(),
            api_model_id: None,
            provider: "ghost".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );

    let mut chains = HashMap::new();
    chains.insert(
        "chat_chain".to_string(),
        FallbackChainConfig {
            id: "chat_chain".to_string(),
            capability: Capability::TextChat,
            models: vec![
                ChainEntry {
                    model: "fail-model".to_string(),
                    router: Some("failing".to_string()),
                    api_model_id: None,
                    priority: 1,
                    plane: Default::default(),
                },
                ChainEntry {
                    model: "ghost-model".to_string(),
                    router: Some("ghost".to_string()),
                    api_model_id: None,
                    priority: 2,
                    plane: Default::default(),
                },
            ],
            fallback_triggers: vec![FallbackTrigger::ProviderError],
        },
    );

    let config = GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);
    register_failing(
        &gw,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "server error".into(),
            status: Some(500),
        },
    )
    .await;

    match gw.execute(&chat_request()).await.unwrap_err() {
        GatewayError::AllAttemptsFailed {
            attempts,
            attempts_detail,
            ..
        } => {
            // Both the count and the structured detail agree.
            assert_eq!(attempts, attempts_detail.len());
            assert_eq!(attempts_detail.len(), 2);

            // First attempt: the provider error, which triggered fallback.
            let first = &attempts_detail[0];
            assert_eq!(first.status, crate::types::trace::AttemptStatus::Failed);
            assert_eq!(first.adapter, "failing");
            assert!(first.fallback_triggered);
            assert!(first.error.as_ref().unwrap().contains("server error"));

            // Second attempt: no adapter registered for "ghost".
            let second = &attempts_detail[1];
            assert_eq!(second.status, crate::types::trace::AttemptStatus::Failed);
            assert_eq!(second.adapter, "ghost");
            assert!(
                second
                    .error
                    .as_ref()
                    .unwrap()
                    .contains("no adapter registered")
            );
        }
        other => panic!("Expected AllAttemptsFailed, got: {other}"),
    }
}

#[test]
fn try_new_accepts_valid_config() {
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    // test_config_with_noop() is internally consistent (router/model/chain).
    let result = Gateway::try_new(test_config_with_noop(), AdapterRegistry::new(), cb);
    assert!(result.is_ok(), "valid config should pass validation");
}

#[test]
fn try_new_rejects_config_with_dangling_chain_model() {
    // Chain references a model that isn't configured — obviously invalid.
    let mut config = test_config_with_noop();
    config.chains.get_mut("chat_chain").unwrap().models[0].model = "does-not-exist".to_string();

    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    match Gateway::try_new(config, AdapterRegistry::new(), cb) {
        Err(GatewayError::InvalidConfig(msg)) => {
            assert!(
                msg.contains("unknown model") && msg.contains("does-not-exist"),
                "unexpected message: {msg}"
            );
        }
        Err(other) => panic!("Expected InvalidConfig, got: {other:?}"),
        Ok(_) => panic!("Expected InvalidConfig, got Ok(Gateway)"),
    }
}

#[test]
fn try_new_rejects_empty_config() {
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    match Gateway::try_new(GatewayConfig::default(), AdapterRegistry::new(), cb) {
        Err(GatewayError::InvalidConfig(msg)) => {
            assert!(msg.contains("no routers"), "unexpected message: {msg}");
        }
        Err(other) => panic!("Expected InvalidConfig, got: {other:?}"),
        Ok(_) => panic!("Expected InvalidConfig, got Ok(Gateway)"),
    }
}

#[tokio::test]
async fn try_update_config_rejects_invalid_and_preserves_current() {
    let gw = test_gateway();
    register_noop(&gw).await;

    // Invalid swap is rejected...
    let err = gw
        .try_update_config(GatewayConfig::default())
        .await
        .unwrap_err();
    assert!(matches!(err, GatewayError::InvalidConfig(_)));

    // ...and the original (valid) config is still in place.
    assert!(gw.is_configured().await);
    assert!(gw.execute(&chat_request()).await.is_ok());

    // A valid swap succeeds.
    gw.try_update_config(test_config_with_noop())
        .await
        .expect("valid config should be accepted");
    assert!(gw.is_configured().await);
}

// --- Streaming (execute_stream) fakes + tests ---

/// Chat adapter whose `chat_stream` yields two content chunks then a
/// terminal (empty-content) chunk carrying `TokenUsage`.
pub(super) struct FakeStreamer {
    pub(super) id: String,
}

impl crate::adapters::capability::Model for FakeStreamer {
    fn uses_router_credential(&self) -> bool {
        true
    }

    fn id(&self) -> &str {
        &self.id
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for FakeStreamer {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        Ok(crate::types::io::ChatResponse::default())
    }

    async fn chat_stream(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<Item = Result<crate::types::request::StreamChunk, GatewayError>>
                    + Send,
            >,
        >,
        GatewayError,
    > {
        use crate::types::cost::TokenUsage;
        use crate::types::request::StreamChunk;
        let chunks: Vec<Result<StreamChunk, GatewayError>> = vec![
            Ok(StreamChunk {
                content: "Hello, ".to_string(),
                finish_reason: None,
                usage: None,
                tool_calls: Vec::new(),
            }),
            Ok(StreamChunk {
                content: "world!".to_string(),
                finish_reason: None,
                usage: None,
                tool_calls: Vec::new(),
            }),
            Ok(StreamChunk {
                content: String::new(),
                finish_reason: Some("stop".to_string()),
                usage: Some(TokenUsage {
                    input_tokens: 1000,
                    output_tokens: 500,
                    total_tokens: 1500,
                    cached_read_tokens: 0,
                    cache_write_tokens: 0,
                    reasoning_tokens: 0,
                }),
                tool_calls: Vec::new(),
            }),
        ];
        Ok(Box::pin(futures::stream::iter(chunks)))
    }
}

/// Chat adapter whose `chat_stream` fails at setup (before any chunk)
/// with a `ProviderError` carrying the given HTTP status.
pub(super) struct FakeStreamFailer {
    pub(super) id: String,
    pub(super) status: u16,
}

impl crate::adapters::capability::Model for FakeStreamFailer {
    fn uses_router_credential(&self) -> bool {
        true
    }

    fn id(&self) -> &str {
        &self.id
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for FakeStreamFailer {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        Ok(crate::types::io::ChatResponse::default())
    }

    async fn chat_stream(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<Item = Result<crate::types::request::StreamChunk, GatewayError>>
                    + Send,
            >,
        >,
        GatewayError,
    > {
        Err(GatewayError::ProviderError {
            adapter: self.id.clone(),
            message: "stream setup failed".to_string(),
            status: Some(self.status),
        })
    }
}

/// Chat adapter whose `chat_stream` yields one good chunk then an error — a
/// stream that dies AFTER the caller has committed to it. Distinct from
/// `FakeStreamFailer`, which fails at setup and is already covered.
pub(super) struct FakeStreamMidFailer {
    pub(super) id: String,
}

impl crate::adapters::capability::Model for FakeStreamMidFailer {
    fn uses_router_credential(&self) -> bool {
        true
    }

    fn id(&self) -> &str {
        &self.id
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for FakeStreamMidFailer {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        Ok(crate::types::io::ChatResponse::default())
    }

    async fn chat_stream(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<Item = Result<crate::types::request::StreamChunk, GatewayError>>
                    + Send,
            >,
        >,
        GatewayError,
    > {
        use crate::types::request::StreamChunk;
        let chunks: Vec<Result<StreamChunk, GatewayError>> = vec![
            Ok(StreamChunk {
                content: "partial".to_string(),
                finish_reason: None,
                usage: None,
                tool_calls: Vec::new(),
            }),
            Err(GatewayError::ProviderError {
                adapter: self.id.clone(),
                message: "connection reset mid-stream".to_string(),
                status: Some(500),
            }),
        ];
        Ok(Box::pin(futures::stream::iter(chunks)))
    }
}

/// The two halves of a streaming attempt's wall time, used by the fixtures
/// below. `SETUP_DELAY` elapses inside `chat_stream` (pre-first-byte: connect,
/// queue, prompt processing), `GENERATION_DELAY` inside the stream before the
/// terminal usage chunk. They are equal and each large enough that a dispatch
/// measuring only ONE of them reports a doubled throughput — a 2x separation
/// that no scheduler jitter closes.
///
/// Both are REAL `tokio::time::sleep`s, not mock time. The recorder dispatches
/// time their spans with `std::time::Instant`, a real wall clock that tokio's
/// `test-util` mock time cannot advance. A fixture whose chunks come from a
/// synchronous `futures::stream::iter` completes in low-microseconds, so
/// `duration_ms` truncates to 0 and `PerformanceRecorder::on_outcome`'s
/// `ms > 0` guard (correctly) declines to invent a throughput sample at all —
/// which is right in production and useless for an assertion about the rate.
pub(super) const SETUP_DELAY: std::time::Duration = std::time::Duration::from_millis(60);
pub(super) const GENERATION_DELAY: std::time::Duration = std::time::Duration::from_millis(60);
/// What both paths' fixtures report as output tokens, so the only thing that
/// can differ between them is the DURATION the rate is divided by.
pub(super) const SPLIT_DELAY_OUTPUT_TOKENS: u32 = 500;

/// Non-streaming counterpart of `SplitDelayStreamer`: one `chat` call whose
/// total wall time is `SETUP_DELAY + GENERATION_DELAY` and which returns the
/// same `SPLIT_DELAY_OUTPUT_TOKENS`. Serving the identical work
/// non-streaming must report the identical throughput.
pub(super) struct WholeCallDelayAdapter {
    pub(super) id: String,
}

impl crate::adapters::capability::Model for WholeCallDelayAdapter {
    fn id(&self) -> &str {
        &self.id
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for WholeCallDelayAdapter {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        tokio::time::sleep(SETUP_DELAY + GENERATION_DELAY).await;
        Ok(crate::types::io::ChatResponse {
            content: Some("ok".to_string()),
            tool_calls: Vec::new(),
            usage: Some(TokenUsage {
                input_tokens: 1000,
                output_tokens: SPLIT_DELAY_OUTPUT_TOKENS,
                total_tokens: 1500,
                cached_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            }),
            model: Some(self.id.clone()),
            finish_reason: None,
            degraded: false,
        })
    }

    async fn chat_stream(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<Item = Result<crate::types::request::StreamChunk, GatewayError>>
                    + Send,
            >,
        >,
        GatewayError,
    > {
        Err(GatewayError::Unsupported {
            adapter: self.id.clone(),
            what: "streaming".to_string(),
        })
    }
}

/// A streaming adapter that splits its wall time either side of the first
/// byte: `SETUP_DELAY` inside `chat_stream` (so it lands in the acquisition
/// span, BEFORE `stream_start`), then `GENERATION_DELAY` inside the stream
/// before the terminal usage chunk.
///
/// The split is the whole point. A fixture that sleeps only AFTER the stream
/// exists makes `stream_start.elapsed()` and `attempt_start.elapsed()`
/// indistinguishable, which is why the completion dispatch's span went
/// unpinned through an entire slice: swapping the two left the suite green.
pub(super) struct SplitDelayStreamer {
    pub(super) id: String,
}

impl crate::adapters::capability::Model for SplitDelayStreamer {
    fn id(&self) -> &str {
        &self.id
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for SplitDelayStreamer {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        Ok(crate::types::io::ChatResponse::default())
    }

    async fn chat_stream(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<Item = Result<crate::types::request::StreamChunk, GatewayError>>
                    + Send,
            >,
        >,
        GatewayError,
    > {
        use crate::types::request::StreamChunk;
        // Pre-first-byte: this elapses before the engine takes `stream_start`.
        tokio::time::sleep(SETUP_DELAY).await;
        let stream = async_stream::stream! {
            yield Ok(StreamChunk {
                content: "Hello, ".to_string(),
                finish_reason: None,
                usage: None,
                tool_calls: Vec::new(),
            });
            // Post-first-byte: the generation span.
            tokio::time::sleep(GENERATION_DELAY).await;
            yield Ok(StreamChunk {
                content: String::new(),
                finish_reason: Some("stop".to_string()),
                usage: Some(TokenUsage {
                    input_tokens: 1000,
                    output_tokens: SPLIT_DELAY_OUTPUT_TOKENS,
                    total_tokens: 1500,
                    cached_read_tokens: 0,
                    cache_write_tokens: 0,
                    reasoning_tokens: 0,
                }),
                tool_calls: Vec::new(),
            });
        };
        Ok(Box::pin(stream))
    }
}

/// Like `FakeStreamMidFailer`, but the mid-stream error is caller-supplied.
/// `FakeStreamMidFailer` hardcodes a `ProviderError`; the SP-ROUTE-1 Task 5
/// review's cooldown/lockout/escalation tests need OTHER error kinds
/// (`Timeout` to cool the router, `RateLimit` to lock the endpoint) — the
/// same closure convention `FakeStreamErrAdapter` already uses for setup
/// failures, applied to the mid-stream terminus instead.
pub(super) struct FakeStreamMidFailerWith {
    pub(super) id: String,
    pub(super) err: Arc<dyn Fn() -> GatewayError + Send + Sync>,
}

impl crate::adapters::capability::Model for FakeStreamMidFailerWith {
    fn uses_router_credential(&self) -> bool {
        true
    }

    fn id(&self) -> &str {
        &self.id
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for FakeStreamMidFailerWith {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        Ok(crate::types::io::ChatResponse::default())
    }

    async fn chat_stream(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<Item = Result<crate::types::request::StreamChunk, GatewayError>>
                    + Send,
            >,
        >,
        GatewayError,
    > {
        use crate::types::request::StreamChunk;
        let chunks: Vec<Result<StreamChunk, GatewayError>> = vec![
            Ok(StreamChunk {
                content: "partial".to_string(),
                finish_reason: None,
                usage: None,
                tool_calls: Vec::new(),
            }),
            Err((self.err)()),
        ];
        Ok(Box::pin(futures::stream::iter(chunks)))
    }
}

pub(super) async fn register_stream_mid_err(
    gw: &Gateway,
    id: &str,
    err: impl Fn() -> GatewayError + Send + Sync + 'static,
) {
    gw.adapters
        .register_chat(Arc::new(FakeStreamMidFailerWith {
            id: id.to_string(),
            err: Arc::new(err),
        }))
        .await;
}

/// A mid-stream failer whose one good chunk carries `usage` — a provider that
/// reports token counts and then dies. Real (tiny) delay before the error, for
/// the same reason `SETUP_DELAY`/`GENERATION_DELAY` are real: without it,
/// `duration_ms` truncates to 0 and the M3 mutation (restoring a throughput
/// sample to the failure dispatch) would be masked by the `ms > 0` guard
/// rather than caught by the assertion.
pub(super) struct FakeStreamMidFailerWithUsage {
    pub(super) id: String,
}

impl crate::adapters::capability::Model for FakeStreamMidFailerWithUsage {
    fn uses_router_credential(&self) -> bool {
        true
    }

    fn id(&self) -> &str {
        &self.id
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for FakeStreamMidFailerWithUsage {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        Ok(crate::types::io::ChatResponse::default())
    }

    async fn chat_stream(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<Item = Result<crate::types::request::StreamChunk, GatewayError>>
                    + Send,
            >,
        >,
        GatewayError,
    > {
        use crate::types::cost::TokenUsage;
        use crate::types::request::StreamChunk;
        let id = self.id.clone();
        let stream = async_stream::stream! {
            yield Ok(StreamChunk {
                content: "partial".to_string(),
                finish_reason: None,
                usage: Some(TokenUsage {
                    input_tokens: 100,
                    output_tokens: 50,
                    total_tokens: 150,
                    cached_read_tokens: 0,
                    cache_write_tokens: 0,
                    reasoning_tokens: 0,
                }),
                tool_calls: Vec::new(),
            });
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            yield Err(GatewayError::ProviderError {
                adapter: id.clone(),
                message: "connection reset mid-stream".to_string(),
                status: Some(500),
            });
        };
        Ok(Box::pin(stream))
    }
}

/// gh#208 — a chunk-level scrubber replacing one marker with the fixed
/// placeholder, in the shape the orchestrator executor applies at its own
/// dispatch (`redact_text` over the whole chunk string).
pub(super) struct MarkerRedactor;

impl crate::engine::redact::StreamRedactor for MarkerRedactor {
    fn redact_chunk(&self, content: &str) -> String {
        content.replace("world", "[REDACTED]")
    }
}

/// gh#208 — with a [`crate::engine::redact::StreamRedactor`] wired, each
/// yielded chunk's content passes through it at dispatch, so a consumer
/// never sees the marker.
#[tokio::test]
async fn stream_chunks_are_redacted_at_dispatch_when_a_redactor_is_wired() {
    let gw = Gateway::new(
        mid_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_stream_redactor(Arc::new(MarkerRedactor));
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "mid".to_string(),
        }))
        .await;

    let events = collect_stream(&gw, &mid_chat_request()).await;
    let contents: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::Chunk { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        contents,
        vec!["Hello, ", "[REDACTED]!"],
        "the second chunk's marker is scrubbed before it reaches the consumer"
    );
}

pub(super) async fn collect_stream(gw: &Gateway, request: &InferenceRequest) -> Vec<StreamEvent> {
    use futures::StreamExt;
    let mut stream = gw
        .execute_stream(request)
        .await
        .expect("stream should start");
    let mut events = Vec::new();
    while let Some(ev) = stream.next().await {
        events.push(ev);
    }
    events
}

/// Drive one streaming attempt if the endpoint currently admits one, silently
/// doing nothing if selection is gated (e.g. the breaker is already Open) —
/// unlike `collect_stream`, which `.expect()`s a stream and panics on `Err`.
/// Needed to drive an endpoint PAST the point its breaker opens without the
/// test panicking on the very call that (correctly) starts failing selection.
pub(super) async fn try_drain_stream(gw: &Gateway, request: &InferenceRequest) {
    use futures::StreamExt;
    if let Ok(mut stream) = gw.execute_stream(request).await {
        while stream.next().await.is_some() {}
    }
}

#[tokio::test]
async fn execute_stream_yields_chunks_then_done_with_cost() {
    use crate::types::config::ModelPricing;

    let mut routers = HashMap::new();
    routers.insert(
        "priced".to_string(),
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
    let mut models = HashMap::new();
    models.insert(
        "priced".to_string(),
        ModelConfig {
            id: "priced".to_string(),
            api_model_id: None,
            provider: "priced".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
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
        },
    );
    let config = GatewayConfig {
        routers,
        models,
        chains: HashMap::new(),
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "priced".to_string(),
        }))
        .await;

    let request = InferenceRequest {
        capability: Capability::TextChat,
        model: Some("priced".to_string()),
        router: Some("priced".to_string()),
        chain: None,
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
    };

    let events = collect_stream(&gw, &request).await;

    assert_eq!(events.len(), 3, "two chunks + one done, got {events:?}");
    match &events[0] {
        StreamEvent::Chunk { content, .. } => assert_eq!(content, "Hello, "),
        other => panic!("expected first Chunk, got {other:?}"),
    }
    match &events[1] {
        StreamEvent::Chunk { content, .. } => assert_eq!(content, "world!"),
        other => panic!("expected second Chunk, got {other:?}"),
    }
    match &events[2] {
        StreamEvent::Done {
            model, attribution, ..
        } => {
            assert_eq!(model, "priced");
            let tokens = attribution.usage.as_ref().expect("reported usage");
            assert_eq!(tokens.input_tokens, 1000);
            assert_eq!(tokens.output_tokens, 500);
            // input 1000/1000*0.0008 = 0.0008; output 500/1000*0.004 = 0.002; total 0.0028
            let cost = attribution.cost.as_ref().expect("priced cost").total_cost;
            assert!((cost - 0.0028).abs() < 1e-9, "got {cost}");
        }
        other => panic!("expected Done, got {other:?}"),
    }
}

#[tokio::test]
async fn execute_stream_falls_back_before_first_byte() {
    // Chain: a failing streamer (ProviderError 500 at setup) then a
    // healthy streamer. ProviderError is in the fallback triggers, so the
    // stream must switch providers before the first byte.
    let mut routers = HashMap::new();
    for id in ["failing", "good"] {
        routers.insert(
            id.to_string(),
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
    }
    let mut models = HashMap::new();
    models.insert(
        "fail-model".to_string(),
        ModelConfig {
            id: "fail-model".to_string(),
            api_model_id: None,
            provider: "failing".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );
    models.insert(
        "good".to_string(),
        ModelConfig {
            id: "good".to_string(),
            api_model_id: None,
            provider: "good".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );
    let mut chains = HashMap::new();
    chains.insert(
        "chat_chain".to_string(),
        FallbackChainConfig {
            id: "chat_chain".to_string(),
            capability: Capability::TextChat,
            models: vec![
                ChainEntry {
                    model: "fail-model".to_string(),
                    router: Some("failing".to_string()),
                    api_model_id: None,
                    priority: 1,
                    plane: Default::default(),
                },
                ChainEntry {
                    model: "good".to_string(),
                    router: Some("good".to_string()),
                    api_model_id: None,
                    priority: 2,
                    plane: Default::default(),
                },
            ],
            fallback_triggers: vec![FallbackTrigger::ProviderError],
        },
    );
    let config = GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);
    gw.adapters
        .register_chat(Arc::new(FakeStreamFailer {
            id: "failing".to_string(),
            status: 500,
        }))
        .await;
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "good".to_string(),
        }))
        .await;

    let events = collect_stream(&gw, &chat_request()).await;

    // Sequence: ProviderSwitch (failing -> good), then good's two chunks,
    // then Done. No Error, since fallback succeeded before any byte.
    match &events[0] {
        StreamEvent::ProviderSwitch {
            from_adapter,
            from_model,
            to_adapter,
            to_model,
            ..
        } => {
            assert_eq!(from_adapter, "failing");
            assert_eq!(from_model, "fail-model");
            assert_eq!(to_adapter, "good");
            assert_eq!(to_model, "good");
        }
        other => panic!("expected leading ProviderSwitch, got {other:?}"),
    }
    let chunks = events
        .iter()
        .filter(|e| matches!(e, StreamEvent::Chunk { .. }))
        .count();
    assert_eq!(chunks, 2, "expected the second adapter's two chunks");
    assert!(
        matches!(events.last().unwrap(), StreamEvent::Done { model, .. } if model == "good"),
        "expected a terminal Done for the good model, got {:?}",
        events.last()
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, StreamEvent::Error { .. })),
        "successful fallback must not emit an Error event"
    );
}

#[tokio::test]
async fn execute_stream_non_chat_capability_errors_up_front() {
    // Embedding is not a chat capability, so streaming is rejected before
    // any stream is produced.
    let gw = test_gateway();
    register_noop(&gw).await;

    let request = InferenceRequest {
        capability: Capability::TextEmbed,
        model: None,
        router: None,
        chain: None,
        payload: Payload::Embed {
            texts: vec!["hello".to_string()],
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
    };

    match gw.execute_stream(&request).await {
        Err(GatewayError::Unsupported { adapter, what }) => {
            assert_eq!(adapter, "gateway");
            assert!(what.contains("streaming"), "unexpected `what`: {what}");
        }
        Err(other) => panic!("expected Unsupported, got: {other}"),
        Ok(_) => panic!("expected Err(Unsupported), got a stream"),
    }
}

// --- Task 5: execute_stream AllGated + §3.1 fallover + retained-error gap ---
//
// `execute_stream` reaches parity with `execute`: selection-empty where every
// candidate is gated returns `Err(AllGated)`; a recoverable provider limit at
// stream setup falls over on THIS request (§3.1, independent of the configured
// triggers); stream-setup exhaustion where every attempt was gated yields a
// terminal `StreamEvent::Error { code: "all_gated", resume_after: Some(_) }`;
// and — the gap this closes — the REAL `GatewayError` now reaches the recorder
// sinks at setup, so a setup failure cools/locks its router/endpoint.

/// A chat adapter whose `chat_stream` fails at setup with a freshly-built
/// error (the streaming analogue of `ChatErrAdapter`), so distinct routers can
/// return distinct setup failures in one gateway.
pub(super) struct FakeStreamErrAdapter {
    pub(super) id: String,
    pub(super) err: Arc<dyn Fn() -> GatewayError + Send + Sync>,
}

impl crate::adapters::capability::Model for FakeStreamErrAdapter {
    fn uses_router_credential(&self) -> bool {
        true
    }

    fn id(&self) -> &str {
        &self.id
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for FakeStreamErrAdapter {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        Ok(crate::types::io::ChatResponse::default())
    }

    async fn chat_stream(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<Item = Result<crate::types::request::StreamChunk, GatewayError>>
                    + Send,
            >,
        >,
        GatewayError,
    > {
        Err((self.err)())
    }
}

pub(super) async fn register_stream_err(
    gw: &Gateway,
    id: &str,
    err: impl Fn() -> GatewayError + Send + Sync + 'static,
) {
    gw.adapters
        .register_chat(Arc::new(FakeStreamErrAdapter {
            id: id.to_string(),
            err: Arc::new(err),
        }))
        .await;
}

/// (1) Every candidate pre-locked (timed quota) at selection → `execute_stream`
/// returns `Err(AllGated)` BEFORE the stream, `resume_after` = min over the two
/// expiries (B at ~1800s). The streaming analogue of the `execute` selection
/// case.
#[tokio::test]
async fn execute_stream_all_gated_at_selection_returns_allgated() {
    use crate::gates::lockout::LockReason;

    let gw = ab_gateway(ab_chain_config(vec![]));
    gw.apply_lockout(
        "A:a-model",
        LockReason::QuotaExhausted,
        Some(Instant::now() + std::time::Duration::from_secs(3600)),
    );
    gw.apply_lockout(
        "B:b-model",
        LockReason::QuotaExhausted,
        Some(Instant::now() + std::time::Duration::from_secs(1800)),
    );

    match gw.execute_stream(&chat_request()).await {
        Err(GatewayError::AllGated {
            resume_after,
            human_action,
            ..
        }) => {
            assert_resume_near(resume_after, 1800, 150); // the nearer of 3600 / 1800
            assert!(
                human_action.is_none(),
                "a timed retry means no human action is surfaced"
            );
        }
        Err(other) => panic!("expected Err(AllGated), got: {other}"),
        Ok(_) => panic!("expected Err(AllGated) before any stream, got a stream"),
    }
}

/// (2) §3.1 in the stream: `[A (429 at setup), B (ok)]` with NO configured
/// triggers → A's recoverable rate-limit demotes to B on THIS request (a
/// `ProviderSwitch` then B's chunks then `Done { model: "b-model" }`), where
/// pre-§3.1 a 429 without a `RateLimit` trigger terminated the stream.
#[tokio::test]
async fn execute_stream_recoverable_limit_falls_over_without_trigger() {
    let gw = ab_gateway(ab_chain_config(vec![]));
    register_stream_err(&gw, "A", || GatewayError::RateLimit {
        adapter: "A".into(),
        retry_after_ms: None,
    })
    .await;
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "B".to_string(),
        }))
        .await;

    let events = collect_stream(&gw, &chat_request()).await;

    assert!(
        matches!(events.first(), Some(StreamEvent::ProviderSwitch { from_adapter, to_adapter, .. }) if from_adapter == "A" && to_adapter == "B"),
        "a recoverable 429 at setup must demote to B (leading ProviderSwitch), got {events:?}"
    );
    assert!(
        matches!(events.last(), Some(StreamEvent::Done { model, .. }) if model == "b-model"),
        "the request must complete on B (Done for b-model), got {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, StreamEvent::Error { .. })),
        "a successful §3.1 fallover must not emit an Error event, got {events:?}"
    );
}

/// (3) Stream-setup exhaustion where every attempt was gated: `[A (429), B
/// (429)]` with NO configured triggers → both fall over at setup and each is
/// locked in-flight, so the LAST event is a terminal
/// `StreamEvent::Error { code: "all_gated", resume_after: Some(_) }` (~60s
/// rate-limit base, the min over the just-written timed locks).
#[tokio::test]
async fn execute_stream_setup_exhaustion_all_recoverable_is_all_gated() {
    let gw = ab_gateway(ab_chain_config(vec![]));
    register_stream_err(&gw, "A", || GatewayError::RateLimit {
        adapter: "A".into(),
        retry_after_ms: None,
    })
    .await;
    register_stream_err(&gw, "B", || GatewayError::RateLimit {
        adapter: "B".into(),
        retry_after_ms: None,
    })
    .await;

    let events = collect_stream(&gw, &chat_request()).await;

    match events.last() {
        Some(StreamEvent::Error {
            code, resume_after, ..
        }) => {
            assert_eq!(code, "all_gated", "every attempt gated ⇒ all_gated code");
            assert_resume_near(*resume_after, 60, 40); // rate-limit base ~60s
        }
        other => panic!("expected a terminal all_gated Error, got {other:?}"),
    }
}

/// (4) Gap-closer: a stream-setup `Timeout` on A now reaches the recorder
/// sinks, so router "A" is cooled (previously the setup error was dropped and
/// `dispatch_outcome` was passed `None`, so nothing cooled). `[A (Timeout), B
/// (ok)]` with a `Timeout` trigger falls over to B; the cooldown on "A" proves
/// the real error was dispatched.
#[tokio::test]
async fn execute_stream_setup_failure_cools_router_closing_the_gap() {
    let gw = ab_gateway(ab_chain_config(vec![FallbackTrigger::Timeout]));
    register_stream_err(&gw, "A", || GatewayError::Timeout {
        adapter: "A".into(),
        model: "a-model".into(),
        duration_ms: 1,
    })
    .await;
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "B".to_string(),
        }))
        .await;

    let events = collect_stream(&gw, &chat_request()).await;
    // Sanity: A's Timeout fell over to B and the stream completed on B.
    assert!(
        matches!(events.last(), Some(StreamEvent::Done { model, .. }) if model == "b-model"),
        "expected the stream to complete on B, got {events:?}"
    );

    // The gap: the real Timeout reached the ConnectionCooldownSink, cooling "A".
    let until = gw.cooldown.cooling_until("A");
    assert!(
        until.is_some_and(|u| u > Instant::now()),
        "a stream-setup Timeout must cool router 'A' (the real error now reaches the sinks)"
    );
}

/// SP-DEC-3 D5 on the STREAM path: an `InputRejected` from `chat_stream` setup falls
/// back under an EMPTY trigger set (the stream-local `should_trigger_fallback` use),
/// and leaves the rejecting endpoint breaker-`Closed` (threshold 1, so one recorded
/// failure would open it) with no performance sample — no recorder heard it.
#[tokio::test]
async fn execute_stream_input_rejected_at_setup_falls_back_and_stays_health_neutral() {
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig {
        threshold: 1,
        ..Default::default()
    });
    let gw = Gateway::new(ab_chain_config(vec![]), AdapterRegistry::new(), cb.clone());
    register_stream_err(&gw, "A", || GatewayError::InputRejected {
        usage: None,
        adapter: "A".into(),
        message: "this host ignores images".into(),
    })
    .await;
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "B".to_string(),
        }))
        .await;

    let events = collect_stream(&gw, &chat_request()).await;

    assert!(
        matches!(events.last(), Some(StreamEvent::Done { model, .. }) if model == "b-model"),
        "an input rejection must fall back to B even with no triggers, got {events:?}"
    );
    assert_eq!(cb.get_state("A:a-model").name(), "closed");
    assert!(
        gw.performance_stats("A:a-model").is_none(),
        "an input rejection must record no performance sample: {:?}",
        gw.performance_stats("A:a-model")
    );
}

/// SP-DEC-3 D5 on the STREAM path: a chain exhausted only by setup input rejections
/// ends in a terminal `input_rejected` error with no `resume_after` — not
/// `all_gated`. (The stream terminal event carries no `retryable` flag; "no deadline,
/// not gated" is its form of `AllAttemptsFailed { retryable: false }`.)
#[tokio::test]
async fn execute_stream_exhaustion_of_input_rejections_is_terminal_not_gated() {
    let gw = ab_gateway(ab_chain_config(vec![]));
    for id in ["A", "B"] {
        let adapter = id.to_string();
        register_stream_err(&gw, id, move || GatewayError::InputRejected {
            usage: None,
            adapter: adapter.clone(),
            message: "this host ignores images".into(),
        })
        .await;
    }

    let events = collect_stream(&gw, &chat_request()).await;

    match events.last() {
        Some(StreamEvent::Error {
            code, resume_after, ..
        }) => {
            assert_eq!(code, "input_rejected");
            assert!(resume_after.is_none(), "waiting cannot fix the input");
        }
        other => panic!("expected a terminal input_rejected Error, got {other:?}"),
    }
}

/// SP-DEC-3 D5 on the STREAM path: the setup contribution for an input rejection is
/// NEUTRAL, exactly as in `execute`. Beside a setup rate limit (a timed gate) the
/// stream ends `all_gated` with a deadline — waiting clears B, and the walk then
/// passes A's cheap rejection. A rejection mis-counted as a hard failure would veto
/// that and end on B's plain error instead.
#[tokio::test]
async fn execute_stream_input_rejection_beside_a_setup_rate_limit_is_all_gated() {
    let gw = ab_gateway(ab_chain_config(vec![]));
    register_stream_err(&gw, "A", || GatewayError::InputRejected {
        usage: None,
        adapter: "A".into(),
        message: "this host ignores images".into(),
    })
    .await;
    register_stream_err(&gw, "B", || GatewayError::RateLimit {
        adapter: "B".into(),
        retry_after_ms: None,
    })
    .await;

    let events = collect_stream(&gw, &chat_request()).await;

    match events.last() {
        Some(StreamEvent::Error {
            code, resume_after, ..
        }) => {
            assert_eq!(code, "all_gated", "the rejection must not veto B's gate");
            assert_resume_near(*resume_after, 60, 40); // rate-limit base ~60s
        }
        other => panic!("expected a terminal all_gated Error, got {other:?}"),
    }
}

/// (5) Guard: an early non-fallback stop leaves a PLAIN error, not all_gated.
/// `[A (500, no trigger), B (ok)]` → A's unclassified hard failure stops the
/// walk with B still untried and still eligible, so the terminal
/// `StreamEvent::Error` carries `resume_after: None` and is NOT coded
/// `all_gated`. (A terminal 401/credits failure is NOT an early stop any
/// more — see the gh#196 tests below: it dead-routers its own router and
/// walks on to the other router.)
#[tokio::test]
async fn execute_stream_early_stop_is_not_all_gated() {
    let gw = ab_gateway(ab_chain_config(vec![]));
    register_stream_err(&gw, "A", || GatewayError::ProviderError {
        adapter: "A".into(),
        message: "boom".into(),
        status: Some(500),
    })
    .await;
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "B".to_string(),
        }))
        .await;

    let events = collect_stream(&gw, &chat_request()).await;

    assert!(
        !events.iter().any(|e| matches!(e, StreamEvent::Done { .. })),
        "the untried B must never stream (a 500 with no trigger stops the walk), got {events:?}"
    );
    match events.last() {
        Some(StreamEvent::Error {
            code, resume_after, ..
        }) => {
            assert_ne!(code, "all_gated", "an early stop is NOT all_gated");
            assert_eq!(code, "500");
            assert!(
                resume_after.is_none(),
                "a non-fallback stop with an untried candidate carries no resume_after"
            );
        }
        other => panic!("expected a terminal plain Error, got {other:?}"),
    }
}

/// gh#196 streaming parity: a terminal 401 at stream setup on one
/// router falls over to a candidate on ANOTHER router — it no longer
/// stops the whole stream walk — and the failed router's lockout is
/// still recorded exactly as in `execute`.
#[tokio::test]
async fn execute_stream_terminal_401_falls_over_to_other_router_and_records_lockout() {
    use crate::gates::lockout::LockReason;
    let gw = ab_gateway(ab_chain_config(vec![]));
    register_stream_err(&gw, "A", || GatewayError::Authentication {
        adapter: "A".into(),
        message: "bad key".into(),
    })
    .await;
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "B".to_string(),
        }))
        .await;

    let events = collect_stream(&gw, &chat_request()).await;

    assert!(
        matches!(events.first(), Some(StreamEvent::ProviderSwitch { from_adapter, to_adapter, .. }) if from_adapter == "A" && to_adapter == "B"),
        "a terminal 401 must fall over to the other router (leading ProviderSwitch), got {events:?}"
    );
    assert!(
        matches!(events.last(), Some(StreamEvent::Done { model, .. }) if model == "b-model"),
        "the request must complete on the other router (Done for b-model), got {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, StreamEvent::Error { .. })),
        "a per-router terminal fallover must not emit an Error event, got {events:?}"
    );
    let entry = gw
        .model_lockout
        .get("A:a-model")
        .expect("the terminal 401 still records its per-endpoint lockout");
    assert_eq!(entry.reason, LockReason::Auth);
    assert!(
        entry.until.is_none(),
        "an auth lockout is terminal (until = None)"
    );
}

/// gh#196 streaming parity, second half: a same-router candidate after a
/// terminal failure is skipped WITHOUT being attempted, while a later
/// other-router candidate still serves — exactly one `ProviderSwitch`
/// (the skipped candidate never streams, so it never earns a switch).
#[tokio::test]
async fn execute_stream_terminal_401_skips_same_router_candidate_but_serves_other_router() {
    let gw = a_fail_a2_b_chain_gateway(vec![FallbackTrigger::ProviderError]);
    register_stream_err(&gw, "failing", || GatewayError::Authentication {
        adapter: "failing".into(),
        message: "bad key".into(),
    })
    .await;
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "noop".to_string(),
        }))
        .await;

    let events = collect_stream(&gw, &chat_request()).await;

    assert!(
        matches!(events.last(), Some(StreamEvent::Done { model, .. }) if model == "noop"),
        "the other-router candidate must serve after the same-router skip, got {events:?}"
    );
    let switches: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::ProviderSwitch {
                from_adapter,
                from_model,
                to_adapter,
                to_model,
                ..
            } => Some((
                from_model.clone(),
                to_model.clone(),
                from_adapter.clone(),
                to_adapter.clone(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        switches,
        vec![(
            "fail-model".to_string(),
            "noop".to_string(),
            "failing".to_string(),
            "noop".to_string(),
        )],
        "exactly one switch, straight from fail-model to noop: fail-model-2 on the dead router is skipped un-attempted, got {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, StreamEvent::Error { .. })),
        "a per-router terminal fallover must not emit an Error event, got {events:?}"
    );
}

/// gh#196 streaming parity, exhaustion half: a chain entirely on the
/// dead router ends in a terminal `all_gated` error with NO deadline
/// (the remedy is a human, not a wake-up), not a plain chain-wide stop.
#[tokio::test]
async fn execute_stream_terminal_credits_on_one_router_exhausts_all_gated() {
    let gw = same_router_only_chain_gateway(vec![FallbackTrigger::ProviderError]);
    register_stream_err(&gw, "failing", || GatewayError::ProviderError {
        adapter: "failing".into(),
        message: "insufficient credits".into(),
        status: Some(403),
    })
    .await;

    let events = collect_stream(&gw, &chat_request()).await;

    assert!(
        !events.iter().any(|e| matches!(e, StreamEvent::Done { .. })),
        "nothing on the dead router may stream, got {events:?}"
    );
    match events.last() {
        Some(StreamEvent::Error {
            code, resume_after, ..
        }) => {
            assert_eq!(code, "all_gated", "every attempt gated ⇒ all_gated code");
            assert!(
                resume_after.is_none(),
                "a terminal credits gate has no wake-up deadline"
            );
        }
        other => panic!("expected a terminal all_gated Error, got {other:?}"),
    }
}

// --- Panel fan-out (execute_panel) ---

pub(super) fn router(enabled: bool) -> RouterConfig {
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

pub(super) fn chat_model(id: &str, provider: &str, family: &str) -> ModelConfig {
    ModelConfig {
        id: id.to_string(),
        api_model_id: None,
        provider: provider.to_string(),
        family: Some(family.to_string()),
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

pub(super) fn one_model_chain(id: &str, model: &str, router: &str) -> FallbackChainConfig {
    FallbackChainConfig {
        id: id.to_string(),
        capability: Capability::TextChat,
        models: vec![ChainEntry {
            model: model.to_string(),
            router: Some(router.to_string()),
            api_model_id: None,
            priority: 1,
            plane: Default::default(),
        }],
        fallback_triggers: vec![],
    }
}

#[tokio::test]
async fn execute_panel_fans_out_and_isolates_slot_failures() {
    use crate::types::config::{DistinctBy, PanelConfig, PanelSlot};

    // gemma + qwen are served by the registered noop adapter; the "wildcard"
    // slot routes to "ghost" (no adapter) so it fails alone.
    let routers = HashMap::from([
        ("noop".to_string(), router(true)),
        ("ghost".to_string(), router(true)),
    ]);
    let models = HashMap::from([
        (
            "m-gemma".to_string(),
            chat_model("m-gemma", "noop", "gemma"),
        ),
        ("m-qwen".to_string(), chat_model("m-qwen", "noop", "qwen")),
        ("m-ghost".to_string(), chat_model("m-ghost", "ghost", "phi")),
    ]);
    let chains = HashMap::from([
        (
            "c-gemma".to_string(),
            one_model_chain("c-gemma", "m-gemma", "noop"),
        ),
        (
            "c-qwen".to_string(),
            one_model_chain("c-qwen", "m-qwen", "noop"),
        ),
        (
            "c-ghost".to_string(),
            one_model_chain("c-ghost", "m-ghost", "ghost"),
        ),
    ]);
    let config = GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);
    register_noop(&gw).await; // "noop" only; "ghost" has no adapter

    let panel = PanelConfig {
        id: "consensus".to_string(),
        capability: Capability::TextChat,
        distinct_by: DistinctBy::Family,
        strict: false,
        slots: vec![
            PanelSlot {
                chain: "c-gemma".to_string(),
                label: Some("proposer".to_string()),
                system_prompt: None,
            },
            PanelSlot {
                chain: "c-qwen".to_string(),
                label: Some("challenger".to_string()),
                system_prompt: None,
            },
            PanelSlot {
                chain: "c-ghost".to_string(),
                label: Some("wildcard".to_string()),
                system_prompt: None,
            },
        ],
    };

    let resp = gw.execute_panel(&chat_request(), &panel).await.unwrap();
    assert_eq!(resp.slots.len(), 3);

    let slot = |label: &str| {
        resp.slots
            .iter()
            .find(|s| s.label.as_deref() == Some(label))
            .unwrap_or_else(|| panic!("missing slot {label}"))
    };
    assert!(slot("proposer").result.is_ok());
    assert!(slot("challenger").result.is_ok());
    // The ghost slot has no adapter → its execute() fails, but in isolation.
    assert!(slot("wildcard").result.is_err());
    assert_eq!(slot("proposer").family.as_deref(), Some("gemma"));
    assert_eq!(slot("challenger").family.as_deref(), Some("qwen"));
    assert!(
        resp.collisions.is_empty(),
        "distinct families should not collide, got {:?}",
        resp.collisions
    );
}

#[tokio::test]
async fn execute_panel_rejects_same_family_at_formation() {
    use crate::types::config::{DistinctBy, PanelConfig, PanelSlot};

    // Both slots resolve to a gemma-family primary → formation must reject
    // before any inference under distinct_by = family.
    let routers = HashMap::from([("noop".to_string(), router(true))]);
    let models = HashMap::from([
        ("m1".to_string(), chat_model("m1", "noop", "gemma")),
        ("m2".to_string(), chat_model("m2", "noop", "gemma")),
    ]);
    let chains = HashMap::from([
        ("c1".to_string(), one_model_chain("c1", "m1", "noop")),
        ("c2".to_string(), one_model_chain("c2", "m2", "noop")),
    ]);
    let config = GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);
    register_noop(&gw).await;

    let panel = PanelConfig {
        id: "bad".to_string(),
        capability: Capability::TextChat,
        distinct_by: DistinctBy::Family,
        strict: false,
        slots: vec![
            PanelSlot {
                chain: "c1".to_string(),
                label: None,
                system_prompt: None,
            },
            PanelSlot {
                chain: "c2".to_string(),
                label: None,
                system_prompt: None,
            },
        ],
    };

    let err = gw.execute_panel(&chat_request(), &panel).await.unwrap_err();
    assert!(
        matches!(err, GatewayError::InvalidConfig(_)),
        "same-family panel must fail formation, got {err:?}"
    );
}

#[tokio::test]
async fn execute_panel_applies_per_slot_system_prompt() {
    use crate::types::config::{DistinctBy, PanelConfig, PanelSlot};

    // A chat adapter that records the system prompt of every request it
    // serves, so we can prove each slot's persona reached *its own* outgoing
    // request (gh#18) rather than every slot getting the identical request.
    struct SystemRecorder {
        seen: Arc<std::sync::Mutex<Vec<Option<String>>>>,
    }
    impl crate::adapters::capability::Model for SystemRecorder {
        fn id(&self) -> &str {
            "noop"
        }
    }
    #[async_trait::async_trait]
    impl crate::adapters::capability::ChatModel for SystemRecorder {
        async fn chat(
            &self,
            _cfg: &RouterConfig,
            req: &crate::types::io::ChatRequest,
        ) -> Result<crate::types::io::ChatResponse, GatewayError> {
            self.seen.lock().unwrap().push(req.system.clone());
            Ok(crate::types::io::ChatResponse {
                content: Some("ok".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                model: req.model.clone(),
                finish_reason: None,
                degraded: false,
            })
        }
    }

    let routers = HashMap::from([("noop".to_string(), router(true))]);
    let models = HashMap::from([
        (
            "m-gemma".to_string(),
            chat_model("m-gemma", "noop", "gemma"),
        ),
        ("m-qwen".to_string(), chat_model("m-qwen", "noop", "qwen")),
    ]);
    let chains = HashMap::from([
        (
            "c-gemma".to_string(),
            one_model_chain("c-gemma", "m-gemma", "noop"),
        ),
        (
            "c-qwen".to_string(),
            one_model_chain("c-qwen", "m-qwen", "noop"),
        ),
    ]);
    let config = GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    gw.adapters
        .register_chat(Arc::new(SystemRecorder { seen: seen.clone() }))
        .await;

    let panel = PanelConfig {
        id: "p".to_string(),
        capability: Capability::TextChat,
        distinct_by: DistinctBy::Family,
        strict: false,
        slots: vec![
            PanelSlot {
                chain: "c-gemma".to_string(),
                label: Some("proposer".to_string()),
                system_prompt: Some("You are the proposer.".to_string()),
            },
            PanelSlot {
                chain: "c-qwen".to_string(),
                label: Some("challenger".to_string()),
                system_prompt: Some("You are the challenger.".to_string()),
            },
        ],
    };

    // Base request carries no system prompt, so each slot's outgoing system
    // is exactly that slot's persona.
    let resp = gw.execute_panel(&chat_request(), &panel).await.unwrap();
    assert!(resp.slots.iter().all(|s| s.result.is_ok()));

    let mut got = seen.lock().unwrap().clone();
    got.sort();
    assert_eq!(
        got,
        vec![
            Some("You are the challenger.".to_string()),
            Some("You are the proposer.".to_string()),
        ],
        "each slot's system prompt must reach its own outgoing request",
    );
}

// --- Consensus workflow (execute_consensus) ---

#[tokio::test]
async fn execute_consensus_debate_synthesize_judge() {
    use crate::types::config::{ConsensusConfig, DistinctBy, PanelConfig, PanelSlot, RoleSpec};

    let routers = HashMap::from([("noop".to_string(), router(true))]);
    let models = HashMap::from([
        (
            "m-gemma".to_string(),
            chat_model("m-gemma", "noop", "gemma"),
        ),
        ("m-qwen".to_string(), chat_model("m-qwen", "noop", "qwen")),
        (
            "m-synth".to_string(),
            chat_model("m-synth", "noop", "mixtral"),
        ),
        ("m-judge".to_string(), chat_model("m-judge", "noop", "phi")),
    ]);
    let chains = HashMap::from([
        (
            "c-gemma".to_string(),
            one_model_chain("c-gemma", "m-gemma", "noop"),
        ),
        (
            "c-qwen".to_string(),
            one_model_chain("c-qwen", "m-qwen", "noop"),
        ),
        (
            "c-synth".to_string(),
            one_model_chain("c-synth", "m-synth", "noop"),
        ),
        (
            "c-judge".to_string(),
            one_model_chain("c-judge", "m-judge", "noop"),
        ),
    ]);
    let config = GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);
    register_noop(&gw).await;

    let spec = ConsensusConfig {
        id: "consensus".to_string(),
        capability: Capability::TextChat,
        panel: PanelConfig {
            id: "debate".to_string(),
            capability: Capability::TextChat,
            distinct_by: DistinctBy::Family,
            strict: false,
            slots: vec![
                PanelSlot {
                    chain: "c-gemma".to_string(),
                    label: Some("proposer".to_string()),
                    system_prompt: None,
                },
                PanelSlot {
                    chain: "c-qwen".to_string(),
                    label: Some("challenger".to_string()),
                    system_prompt: None,
                },
            ],
        },
        synthesizer: RoleSpec {
            chain: "c-synth".to_string(),
            system_prompt: Some("Merge the proposals.".to_string()),
        },
        judge: Some(RoleSpec {
            chain: "c-judge".to_string(),
            system_prompt: Some("Score the synthesis.".to_string()),
        }),
        judge_quorum: None,
    };

    let result = gw.execute_consensus(&spec, "What is 2 + 2?").await.unwrap();

    assert_eq!(result.debate.len(), 2);
    assert!(result.debate.iter().all(|s| s.result.is_ok()));
    // noop returns canned content, but every phase produced output.
    assert!(!result.synthesis_output.is_empty());
    assert!(result.judgment.is_some());
    assert!(!result.judgment_output.unwrap().is_empty());
}

#[tokio::test]
async fn execute_consensus_rejects_non_independent_judge() {
    use crate::types::config::{ConsensusConfig, DistinctBy, PanelConfig, PanelSlot, RoleSpec};

    // The judge chain's primary is gemma-family — the same as the proposer —
    // so it must be rejected before any inference.
    let routers = HashMap::from([("noop".to_string(), router(true))]);
    let models = HashMap::from([
        (
            "m-gemma".to_string(),
            chat_model("m-gemma", "noop", "gemma"),
        ),
        ("m-qwen".to_string(), chat_model("m-qwen", "noop", "qwen")),
        (
            "m-synth".to_string(),
            chat_model("m-synth", "noop", "mixtral"),
        ),
        (
            "m-gemma2".to_string(),
            chat_model("m-gemma2", "noop", "gemma"),
        ),
    ]);
    let chains = HashMap::from([
        (
            "c-gemma".to_string(),
            one_model_chain("c-gemma", "m-gemma", "noop"),
        ),
        (
            "c-qwen".to_string(),
            one_model_chain("c-qwen", "m-qwen", "noop"),
        ),
        (
            "c-synth".to_string(),
            one_model_chain("c-synth", "m-synth", "noop"),
        ),
        (
            "c-gemma2".to_string(),
            one_model_chain("c-gemma2", "m-gemma2", "noop"),
        ),
    ]);
    let config = GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);
    register_noop(&gw).await;

    let spec = ConsensusConfig {
        id: "bad".to_string(),
        capability: Capability::TextChat,
        panel: PanelConfig {
            id: "debate".to_string(),
            capability: Capability::TextChat,
            distinct_by: DistinctBy::Family,
            strict: false,
            slots: vec![
                PanelSlot {
                    chain: "c-gemma".to_string(),
                    label: None,
                    system_prompt: None,
                },
                PanelSlot {
                    chain: "c-qwen".to_string(),
                    label: None,
                    system_prompt: None,
                },
            ],
        },
        synthesizer: RoleSpec {
            chain: "c-synth".to_string(),
            system_prompt: None,
        },
        judge: Some(RoleSpec {
            chain: "c-gemma2".to_string(),
            system_prompt: None,
        }),
        judge_quorum: None,
    };

    let err = gw.execute_consensus(&spec, "q").await.unwrap_err();
    assert!(
        matches!(err, GatewayError::InvalidConfig(ref m) if m.contains("independent")),
        "non-independent judge must be rejected, got {err:?}"
    );
}

// --- Config-addressed panels / consensus (gh#19) ---

#[tokio::test]
async fn execute_panel_addressed_resolves_from_config() {
    use crate::types::config::{DistinctBy, PanelConfig, PanelSlot};

    let routers = HashMap::from([("noop".to_string(), router(true))]);
    let models = HashMap::from([
        (
            "m-gemma".to_string(),
            chat_model("m-gemma", "noop", "gemma"),
        ),
        ("m-qwen".to_string(), chat_model("m-qwen", "noop", "qwen")),
    ]);
    let chains = HashMap::from([
        (
            "c-gemma".to_string(),
            one_model_chain("c-gemma", "m-gemma", "noop"),
        ),
        (
            "c-qwen".to_string(),
            one_model_chain("c-qwen", "m-qwen", "noop"),
        ),
    ]);
    let panels = HashMap::from([(
        "board".to_string(),
        PanelConfig {
            id: "board".to_string(),
            capability: Capability::TextChat,
            distinct_by: DistinctBy::Family,
            strict: false,
            slots: vec![
                PanelSlot {
                    chain: "c-gemma".to_string(),
                    label: Some("proposer".to_string()),
                    system_prompt: None,
                },
                PanelSlot {
                    chain: "c-qwen".to_string(),
                    label: Some("challenger".to_string()),
                    system_prompt: None,
                },
            ],
        },
    )]);
    let config = GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels,
        consensus: Default::default(),
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);
    register_noop(&gw).await;

    // Address the panel by id from the request; no explicit PanelConfig.
    let mut req = chat_request();
    req.panel = Some("board".to_string());
    let resp = gw.execute_panel_addressed(&req).await.unwrap();
    assert_eq!(resp.slots.len(), 2);
    assert!(resp.slots.iter().all(|s| s.result.is_ok()));
}

#[tokio::test]
async fn execute_panel_addressed_unknown_id_errors() {
    let gw = test_gateway();
    register_noop(&gw).await;
    let mut req = chat_request();
    req.panel = Some("nope".to_string());
    let err = gw.execute_panel_addressed(&req).await.unwrap_err();
    assert!(
        matches!(err, GatewayError::InvalidConfig(ref m) if m.contains("unknown panel")),
        "unknown panel id must fail fast, got {err:?}"
    );
}

#[tokio::test]
async fn execute_consensus_addressed_resolves_from_config() {
    use crate::types::config::{ConsensusConfig, DistinctBy, PanelConfig, PanelSlot, RoleSpec};

    let routers = HashMap::from([("noop".to_string(), router(true))]);
    let models = HashMap::from([
        (
            "m-gemma".to_string(),
            chat_model("m-gemma", "noop", "gemma"),
        ),
        ("m-qwen".to_string(), chat_model("m-qwen", "noop", "qwen")),
        (
            "m-synth".to_string(),
            chat_model("m-synth", "noop", "mixtral"),
        ),
    ]);
    let chains = HashMap::from([
        (
            "c-gemma".to_string(),
            one_model_chain("c-gemma", "m-gemma", "noop"),
        ),
        (
            "c-qwen".to_string(),
            one_model_chain("c-qwen", "m-qwen", "noop"),
        ),
        (
            "c-synth".to_string(),
            one_model_chain("c-synth", "m-synth", "noop"),
        ),
    ]);
    let consensus = HashMap::from([(
        "debate".to_string(),
        ConsensusConfig {
            id: "debate".to_string(),
            capability: Capability::TextChat,
            panel: PanelConfig {
                id: "debate-panel".to_string(),
                capability: Capability::TextChat,
                distinct_by: DistinctBy::Family,
                strict: false,
                slots: vec![
                    PanelSlot {
                        chain: "c-gemma".to_string(),
                        label: Some("proposer".to_string()),
                        system_prompt: None,
                    },
                    PanelSlot {
                        chain: "c-qwen".to_string(),
                        label: Some("challenger".to_string()),
                        system_prompt: None,
                    },
                ],
            },
            synthesizer: RoleSpec {
                chain: "c-synth".to_string(),
                system_prompt: Some("Merge.".to_string()),
            },
            judge: None,
            judge_quorum: None,
        },
    )]);
    let config = GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus,
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);
    register_noop(&gw).await;

    // The prompt comes from the request payload; the workflow from its id.
    let mut req = chat_request();
    req.consensus = Some("debate".to_string());
    let result = gw.execute_consensus_addressed(&req).await.unwrap();
    assert_eq!(result.debate.len(), 2);
    assert!(!result.synthesis_output.is_empty());
}

#[tokio::test]
async fn execute_consensus_addressed_unknown_id_errors() {
    let gw = test_gateway();
    register_noop(&gw).await;
    let mut req = chat_request();
    req.consensus = Some("nope".to_string());
    let err = gw.execute_consensus_addressed(&req).await.unwrap_err();
    assert!(
        matches!(err, GatewayError::InvalidConfig(ref m) if m.contains("unknown consensus")),
        "unknown consensus id must fail fast, got {err:?}"
    );
}

// --- Judge quorum (gh#20) ---

/// Config for the quorum tests: gemma/qwen debaters, a mixtral synthesizer,
/// and judge chains whose families are given by `judges` (id, family).
pub(super) fn quorum_config(judges: &[(&str, &str)]) -> GatewayConfig {
    let mut models = HashMap::from([
        (
            "m-gemma".to_string(),
            chat_model("m-gemma", "noop", "gemma"),
        ),
        ("m-qwen".to_string(), chat_model("m-qwen", "noop", "qwen")),
        (
            "m-synth".to_string(),
            chat_model("m-synth", "noop", "mixtral"),
        ),
    ]);
    let mut chains = HashMap::from([
        (
            "c-gemma".to_string(),
            one_model_chain("c-gemma", "m-gemma", "noop"),
        ),
        (
            "c-qwen".to_string(),
            one_model_chain("c-qwen", "m-qwen", "noop"),
        ),
        (
            "c-synth".to_string(),
            one_model_chain("c-synth", "m-synth", "noop"),
        ),
    ]);
    for (chain, family) in judges {
        let model = format!("m-{chain}");
        models.insert(model.clone(), chat_model(&model, "noop", family));
        chains.insert((*chain).to_string(), one_model_chain(chain, &model, "noop"));
    }
    GatewayConfig {
        routers: HashMap::from([("noop".to_string(), router(true))]),
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    }
}

pub(super) fn quorum_panel(slots: &[&str]) -> crate::types::config::PanelConfig {
    use crate::types::config::{DistinctBy, PanelConfig, PanelSlot};
    PanelConfig {
        id: "jury".to_string(),
        capability: Capability::TextChat,
        distinct_by: DistinctBy::Family,
        strict: false,
        slots: slots
            .iter()
            .map(|c| PanelSlot {
                chain: (*c).to_string(),
                label: Some((*c).to_string()),
                system_prompt: Some("Score 1-10.".to_string()),
            })
            .collect(),
    }
}

pub(super) fn debate_panel() -> crate::types::config::PanelConfig {
    use crate::types::config::{DistinctBy, PanelConfig, PanelSlot};
    PanelConfig {
        id: "debate".to_string(),
        capability: Capability::TextChat,
        distinct_by: DistinctBy::Family,
        strict: false,
        slots: vec![
            PanelSlot {
                chain: "c-gemma".to_string(),
                label: Some("proposer".to_string()),
                system_prompt: None,
            },
            PanelSlot {
                chain: "c-qwen".to_string(),
                label: Some("challenger".to_string()),
                system_prompt: None,
            },
        ],
    }
}

pub(super) fn gw_from(config: GatewayConfig) -> Gateway {
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    Gateway::new(config, AdapterRegistry::new(), cb)
}

#[tokio::test]
async fn execute_consensus_judge_quorum_fans_out() {
    use crate::types::config::{ConsensusConfig, RoleSpec};

    // Two family-distinct judges (phi, llama), both independent of the
    // gemma/qwen debaters and the mixtral synthesizer.
    let gw = gw_from(quorum_config(&[("c-phi", "phi"), ("c-llama", "llama")]));
    register_noop(&gw).await;

    let spec = ConsensusConfig {
        id: "consensus".to_string(),
        capability: Capability::TextChat,
        panel: debate_panel(),
        synthesizer: RoleSpec {
            chain: "c-synth".to_string(),
            system_prompt: Some("Merge.".to_string()),
        },
        judge: None,
        judge_quorum: Some(quorum_panel(&["c-phi", "c-llama"])),
    };

    let result = gw.execute_consensus(&spec, "What is 2 + 2?").await.unwrap();
    assert_eq!(result.debate.len(), 2);
    assert!(!result.synthesis_output.is_empty());
    // The single-judge fields stay empty; the quorum panel carries the votes.
    assert!(result.judgment.is_none());
    let jury = result.judge_quorum.expect("quorum results present");
    assert_eq!(jury.slots.len(), 2);
    assert!(jury.slots.iter().all(|s| s.result.is_ok()));
}

#[tokio::test]
async fn execute_consensus_rejects_non_independent_quorum_member() {
    use crate::types::config::{ConsensusConfig, RoleSpec};

    // One quorum judge (c-gemma2) shares the proposer's gemma family →
    // rejected before any inference.
    let gw = gw_from(quorum_config(&[("c-phi", "phi"), ("c-gemma2", "gemma")]));
    register_noop(&gw).await;

    let spec = ConsensusConfig {
        id: "bad".to_string(),
        capability: Capability::TextChat,
        panel: debate_panel(),
        synthesizer: RoleSpec {
            chain: "c-synth".to_string(),
            system_prompt: None,
        },
        judge: None,
        judge_quorum: Some(quorum_panel(&["c-phi", "c-gemma2"])),
    };

    let err = gw.execute_consensus(&spec, "q").await.unwrap_err();
    assert!(
        matches!(err, GatewayError::InvalidConfig(ref m) if m.contains("quorum") && m.contains("independent")),
        "non-independent quorum member must be rejected, got {err:?}"
    );
}

#[tokio::test]
async fn execute_consensus_rejects_both_judge_and_quorum() {
    use crate::types::config::{ConsensusConfig, RoleSpec};

    // Setting both a single judge and a quorum is a config error.
    let gw = gw_from(quorum_config(&[("c-phi", "phi")]));
    register_noop(&gw).await;

    let spec = ConsensusConfig {
        id: "bad".to_string(),
        capability: Capability::TextChat,
        panel: debate_panel(),
        synthesizer: RoleSpec {
            chain: "c-synth".to_string(),
            system_prompt: None,
        },
        judge: Some(RoleSpec {
            chain: "c-phi".to_string(),
            system_prompt: None,
        }),
        judge_quorum: Some(quorum_panel(&["c-phi"])),
    };

    let err = gw.execute_consensus(&spec, "q").await.unwrap_err();
    assert!(
        matches!(err, GatewayError::InvalidConfig(ref m) if m.contains("not both")),
        "both judge and quorum must be rejected, got {err:?}"
    );
}

// --- Strict runtime distinctness (gh#21) ---

#[tokio::test]
async fn execute_panel_strict_drops_runtime_family_convergence() {
    use crate::types::config::{
        ChainEntry, DistinctBy, FallbackChainConfig, PanelConfig, PanelSlot,
    };

    // Slot A's primary is phi on router "ghost" (no adapter → skipped), so it
    // falls back to a gemma model; slot B is gemma. Formation passes (phi vs
    // gemma *primaries*), but at runtime both answer with gemma — the
    // convergence strict mode must prevent.
    let routers = HashMap::from([
        ("noop".to_string(), router(true)),
        ("ghost".to_string(), router(true)),
    ]);
    let models = HashMap::from([
        ("m-a1".to_string(), chat_model("m-a1", "ghost", "phi")),
        ("m-a2".to_string(), chat_model("m-a2", "noop", "gemma")),
        ("m-b1".to_string(), chat_model("m-b1", "noop", "gemma")),
    ]);
    let c_a = FallbackChainConfig {
        id: "c-a".to_string(),
        capability: Capability::TextChat,
        models: vec![
            ChainEntry {
                model: "m-a1".to_string(),
                router: Some("ghost".to_string()),
                api_model_id: None,
                priority: 1,
                plane: Default::default(),
            },
            ChainEntry {
                model: "m-a2".to_string(),
                router: Some("noop".to_string()),
                api_model_id: None,
                priority: 2,
                plane: Default::default(),
            },
        ],
        fallback_triggers: vec![],
    };
    let chains = HashMap::from([
        ("c-a".to_string(), c_a),
        ("c-b".to_string(), one_model_chain("c-b", "m-b1", "noop")),
    ]);
    let config = GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);
    register_noop(&gw).await;

    let make_panel = |strict: bool| PanelConfig {
        id: "p".to_string(),
        capability: Capability::TextChat,
        distinct_by: DistinctBy::Family,
        strict,
        slots: vec![
            PanelSlot {
                chain: "c-a".to_string(),
                label: Some("A".to_string()),
                system_prompt: None,
            },
            PanelSlot {
                chain: "c-b".to_string(),
                label: Some("B".to_string()),
                system_prompt: None,
            },
        ],
    };

    // Non-strict: both slots succeed on gemma; the convergence is only flagged.
    let lax = gw
        .execute_panel(&chat_request(), &make_panel(false))
        .await
        .unwrap();
    assert!(lax.slots.iter().all(|s| s.result.is_ok()));
    assert!(
        !lax.collisions.is_empty(),
        "non-strict must flag the runtime collision"
    );

    // Strict: slot A (first) keeps gemma; slot B is dropped to an error, so no
    // two *returned* slots share a family.
    let strict = gw
        .execute_panel(&chat_request(), &make_panel(true))
        .await
        .unwrap();
    let a = strict
        .slots
        .iter()
        .find(|s| s.label.as_deref() == Some("A"))
        .unwrap();
    let b = strict
        .slots
        .iter()
        .find(|s| s.label.as_deref() == Some("B"))
        .unwrap();
    assert!(a.result.is_ok(), "the first slot keeps its family");
    assert!(
        b.result.is_err(),
        "the converging slot must be dropped under strict"
    );
    assert_eq!(
        strict.slots.iter().filter(|s| s.result.is_ok()).count(),
        1,
        "strict leaves exactly one successful slot per family"
    );
    assert!(
        strict.collisions.iter().any(|c| c.contains("dropped")),
        "strict records the drop, got {:?}",
        strict.collisions
    );
}

// --- Task 6: on_lockout callback + apply/clear + terminal-lock lifecycle ---

/// A best-effort `SelectionObserver` that records every announced lockout as
/// `(endpoint, reason, until.is_some())`. Playing the *caller*, it is what
/// "persists" — the gateway only announces (design §5c).
pub(super) struct RecordingObserver(
    pub(super) Arc<std::sync::Mutex<Vec<(String, crate::gates::lockout::LockReason, bool)>>>,
);

impl crate::gates::lockout::SelectionObserver for RecordingObserver {
    fn on_lockout(
        &self,
        endpoint: &str,
        reason: crate::gates::lockout::LockReason,
        until: Option<Instant>,
    ) {
        self.0
            .lock()
            .unwrap()
            .push((endpoint.to_string(), reason, until.is_some()));
    }
}

/// (a) The gateway FIRES `on_lockout` when the sink locks an endpoint; the
/// observer (the caller) is what records it. A 403-quota failover locks
/// `failing:fail-model` (timed → `until.is_some()`), and the observer sees it.
#[tokio::test]
async fn on_lockout_callback_fires_caller_persists() {
    use crate::gates::lockout::LockReason;

    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observer = Arc::new(RecordingObserver(recorded.clone()));
    let gw = test_gateway_with_chain().with_observer(observer.clone());
    register_failing(
        &gw,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "quota exceeded".into(),
            status: Some(403),
        },
    )
    .await;
    register_noop(&gw).await;

    gw.execute(&chat_request()).await.unwrap();

    let recorded = recorded.lock().unwrap();
    assert!(
        recorded.contains(&(
            "failing:fail-model".to_string(),
            LockReason::QuotaExhausted,
            true
        )),
        "the gateway must announce the timed quota lock to the observer, got {recorded:?}"
    );
}

/// (b) `apply_lockout` re-seeds a persisted lock on a fresh instance (no prior
/// failure): the gate then skips `failing:fail-model`, so only noop is
/// attempted. `clear_lockout` restores it — the endpoint is tried first again.
#[tokio::test]
async fn apply_and_clear_lockout_reseed_and_restore() {
    use crate::gates::lockout::LockReason;

    let gw = test_gateway_with_chain();
    register_failing(
        &gw,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "quota exceeded".into(),
            status: Some(403),
        },
    )
    .await;
    register_noop(&gw).await;

    // Re-seed a timed quota lock without ever failing: the caller persisted it
    // and hands it back on this fresh instance.
    gw.apply_lockout(
        "failing:fail-model",
        LockReason::QuotaExhausted,
        Some(Instant::now() + std::time::Duration::from_secs(3600)),
    );

    // The locked endpoint is skipped at selection → only noop is attempted.
    let response = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(response.model, Some("noop".to_string()));
    assert_eq!(
        response.attempts.len(),
        1,
        "the re-seeded lock must skip failing:fail-model (noop only)"
    );
    assert_eq!(response.attempts[0].adapter, "noop");

    // Clearing the lock makes the endpoint eligible again: it is attempted
    // first (403-quota), then falls over to noop — two attempts.
    gw.clear_lockout("failing:fail-model");
    let response2 = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(response2.model, Some("noop".to_string()));
    assert_eq!(
        response2.attempts.len(),
        2,
        "after clear, failing:fail-model is tried first again"
    );
    assert_eq!(response2.attempts[0].adapter, "failing");
}

/// (c) `refresh_router_keys` clears TERMINAL (`Auth`/`Credits`) locks on every
/// configured router's endpoints — a fresh credential may fix them — but leaves
/// TIMED locks intact (a rate/quota reset is unrelated to the key). Selectivity
/// is proven by a timed lock on a *different*, unconfigured endpoint surviving.
#[tokio::test]
async fn refresh_router_keys_clears_terminal_lock_but_keeps_timed() {
    use crate::gates::lockout::LockReason;

    let gw = test_gateway_with_chain();

    // Terminal Auth lock on a configured router's endpoint...
    gw.apply_lockout("failing:fail-model", LockReason::Auth, None);
    // ...and a timed quota lock on a different (unconfigured) endpoint, which
    // must survive — proving the clear is both terminal-only and router-scoped.
    gw.apply_lockout(
        "other:other-model",
        LockReason::QuotaExhausted,
        Some(Instant::now() + std::time::Duration::from_secs(3600)),
    );

    gw.refresh_router_keys(|_| Some("new-key".to_string()))
        .await;

    assert!(
        gw.model_lockout.get("failing:fail-model").is_none(),
        "a fresh credential must clear the terminal Auth lock"
    );
    assert!(
        gw.model_lockout.get("other:other-model").is_some(),
        "a timed (rate/quota) lock is unrelated to the key and must survive"
    );
}

// --- gh#197: breaker / cooldown / lockout state shared across instances ---
//
// The three health stores used to be per-process only: a donor `Gateway`'s
// tripped breaker, cooling router, or locked model was invisible to a fresh
// `Gateway`. The export/apply pairs (snapshot-out per store, apply-in on
// `Gateway`) mirror the existing lockout announce/observer shape, so a
// snapshot exported from one instance gates candidates on another.

/// A tripped breaker exported from a donor gates the candidate on a fresh
/// recipient: the recipient never attempts `failing:fail-model`.
#[tokio::test]
async fn exported_breaker_snapshot_blocks_candidate_on_fresh_gateway() {
    use crate::circuit_breaker::BreakerState;

    let donor = test_gateway_with_chain();
    // Trip the donor's breaker for the primary endpoint (threshold 5 with the
    // default config, so record 5 consecutive failures).
    donor.circuit_breaker.can_execute("failing:fail-model");
    for _ in 0..5 {
        donor.circuit_breaker.record_failure("failing:fail-model");
    }
    assert_eq!(
        donor.circuit_breaker.get_state("failing:fail-model").name(),
        "open",
        "donor breaker must be open before export"
    );

    let snapshot = donor.export_breaker_snapshot();

    let recipient = test_gateway_with_chain();
    register_failing(
        &recipient,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "boom".into(),
            status: Some(500),
        },
    )
    .await;
    register_noop(&recipient).await;

    // Sanity: without the snapshot the fresh gateway would try failing first.
    let baseline = test_gateway_with_chain();
    register_failing(
        &baseline,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "boom".into(),
            status: Some(500),
        },
    )
    .await;
    register_noop(&baseline).await;
    let baseline_response = baseline.execute(&chat_request()).await.unwrap();
    assert_eq!(
        baseline_response.attempts.len(),
        2,
        "baseline must attempt failing first, then fall back to noop"
    );

    recipient.apply_breaker_snapshot(snapshot);
    let response = recipient.execute(&chat_request()).await.unwrap();
    assert_eq!(
        response.model,
        Some("noop".to_string()),
        "donor's open breaker must skip failing on the recipient"
    );
    assert_eq!(
        response.attempts.len(),
        1,
        "exported breaker state must skip failing:fail-model without an attempt"
    );
    assert_eq!(response.attempts[0].adapter, "noop");
    // The snapshot's Open state is exactly what gates (not a same-process
    // coincidence): the recipient's breaker now reports open for that endpoint.
    assert_eq!(
        recipient
            .circuit_breaker
            .get_state("failing:fail-model")
            .name(),
        "open"
    );
    // BreakerState import used only for type visibility in this test scope.
    let _ = BreakerState::Closed { failure_count: 0 };
}

/// An active cooldown exported from a donor blocks the whole router on a fresh
/// recipient: `failing` is skipped without an attempt, `noop` serves.
#[tokio::test]
async fn exported_cooldown_snapshot_blocks_router_on_fresh_gateway() {
    let donor = test_gateway_with_chain();
    donor.cooldown.start(
        "failing",
        Instant::now() + std::time::Duration::from_secs(3600),
    );
    assert!(
        donor.cooldown.cooling_until("failing").is_some(),
        "donor router must be cooling before export"
    );

    let snapshot = donor.export_cooldown_snapshot();

    let recipient = test_gateway_with_chain();
    register_failing(
        &recipient,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "boom".into(),
            status: Some(500),
        },
    )
    .await;
    register_noop(&recipient).await;
    recipient.apply_cooldown_snapshot(snapshot);

    let response = recipient.execute(&chat_request()).await.unwrap();
    assert_eq!(
        response.model,
        Some("noop".to_string()),
        "donor's cooldown must skip the failing router on the recipient"
    );
    assert_eq!(
        response.attempts.len(),
        1,
        "exported cooldown state must skip failing without an attempt"
    );
    assert_eq!(response.attempts[0].adapter, "noop");
    assert!(
        recipient.cooldown.cooling_until("failing").is_some(),
        "recipient must now report the cooling router"
    );
}

/// An active lockout exported from a donor gates its endpoint on a fresh
/// recipient (export/apply for lockout, alongside its per-event observer).
#[tokio::test]
async fn exported_lockout_snapshot_blocks_endpoint_on_fresh_gateway() {
    use crate::gates::lockout::LockReason;

    let donor = test_gateway_with_chain();
    donor.apply_lockout(
        "failing:fail-model",
        LockReason::QuotaExhausted,
        Some(Instant::now() + std::time::Duration::from_secs(3600)),
    );
    assert!(
        donor.model_lockout.get("failing:fail-model").is_some(),
        "donor endpoint must be locked before export"
    );

    let snapshot = donor.export_lockout_snapshot();

    let recipient = test_gateway_with_chain();
    register_failing(
        &recipient,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "quota exceeded".into(),
            status: Some(403),
        },
    )
    .await;
    register_noop(&recipient).await;
    recipient.apply_lockout_snapshot(snapshot);

    let response = recipient.execute(&chat_request()).await.unwrap();
    assert_eq!(
        response.model,
        Some("noop".to_string()),
        "donor's lockout must skip failing on the recipient"
    );
    assert_eq!(
        response.attempts.len(),
        1,
        "exported lockout state must skip failing without an attempt"
    );
    assert_eq!(response.attempts[0].adapter, "noop");
}

/// The combined health snapshot shares all three stores in one round trip.
#[tokio::test]
async fn exported_health_snapshot_gates_all_three_on_fresh_gateway() {
    use crate::gates::lockout::LockReason;

    let donor = test_gateway_with_chain();
    donor.circuit_breaker.can_execute("failing:fail-model");
    for _ in 0..5 {
        donor.circuit_breaker.record_failure("failing:fail-model");
    }
    donor.cooldown.start(
        "failing",
        Instant::now() + std::time::Duration::from_secs(3600),
    );
    donor.apply_lockout(
        "failing:fail-model",
        LockReason::QuotaExhausted,
        Some(Instant::now() + std::time::Duration::from_secs(3600)),
    );
    let snapshot = donor.export_health_snapshot();

    let recipient = test_gateway_with_chain();
    register_failing(
        &recipient,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "boom".into(),
            status: Some(500),
        },
    )
    .await;
    register_noop(&recipient).await;
    recipient.apply_health_snapshot(snapshot);

    let response = recipient.execute(&chat_request()).await.unwrap();
    assert_eq!(response.model, Some("noop".to_string()));
    assert_eq!(response.attempts.len(), 1);
    assert_eq!(response.attempts[0].adapter, "noop");
    assert_eq!(
        recipient
            .circuit_breaker
            .get_state("failing:fail-model")
            .name(),
        "open"
    );
    assert!(
        recipient.cooldown.cooling_until("failing").is_some(),
        "combined snapshot must carry the cooldown"
    );
    assert!(
        recipient.model_lockout.get("failing:fail-model").is_some(),
        "combined snapshot must carry the lockout"
    );
}

/// Single-entry apply (the breaker/cooldown analogue of `apply_lockout`)
/// re-seeds a fresh instance without a prior failure.
#[tokio::test]
async fn single_apply_breaker_and_cooldown_reseed_fresh_gateway() {
    use crate::circuit_breaker::BreakerState;

    let gw = test_gateway_with_chain();
    register_failing(
        &gw,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "boom".into(),
            status: Some(500),
        },
    )
    .await;
    register_noop(&gw).await;

    gw.apply_breaker_state(
        "failing:fail-model",
        BreakerState::Open {
            next_retry: Instant::now() + std::time::Duration::from_secs(3600),
        },
    );
    let response = gw.execute(&chat_request()).await.unwrap();
    assert_eq!(response.model, Some("noop".to_string()));
    assert_eq!(
        response.attempts.len(),
        1,
        "apply_breaker_state must skip failing without an attempt"
    );

    let gw2 = test_gateway_with_chain();
    register_failing(
        &gw2,
        GatewayError::ProviderError {
            adapter: "failing".into(),
            message: "boom".into(),
            status: Some(500),
        },
    )
    .await;
    register_noop(&gw2).await;
    gw2.apply_cooldown(
        "failing",
        Instant::now() + std::time::Duration::from_secs(3600),
    );
    let response2 = gw2.execute(&chat_request()).await.unwrap();
    assert_eq!(response2.model, Some("noop".to_string()));
    assert_eq!(
        response2.attempts.len(),
        1,
        "apply_cooldown must skip the failing router without an attempt"
    );
}

/// The breaker and cooldown announce state best-effort (mirroring
/// `SelectionObserver`), so a caller can persist what the gateway announces
/// and re-seed another instance via the apply-in methods.
#[tokio::test]
async fn breaker_and_cooldown_observers_fire_mirroring_lockout() {
    use crate::circuit_breaker::BreakerState;

    struct RecordingBreakerObserver(Arc<std::sync::Mutex<Vec<(String, String)>>>);
    impl crate::circuit_breaker::BreakerObserver for RecordingBreakerObserver {
        fn on_breaker_change(&self, endpoint: &str, state: BreakerState) {
            self.0
                .lock()
                .unwrap()
                .push((endpoint.to_string(), state.name().to_string()));
        }
    }

    struct RecordingCooldownObserver(Arc<std::sync::Mutex<Vec<String>>>);
    impl crate::gates::cooldown::CooldownObserver for RecordingCooldownObserver {
        fn on_cooldown(&self, router: &str, _until: Instant) {
            self.0.lock().unwrap().push(router.to_string());
        }
    }

    let breaker_seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let cooldown_seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let gw = test_gateway_with_chain()
        .with_breaker_observer(Arc::new(RecordingBreakerObserver(breaker_seen.clone())))
        .with_cooldown_observer(Arc::new(RecordingCooldownObserver(cooldown_seen.clone())));
    register_failing(
        &gw,
        GatewayError::Timeout {
            adapter: "failing".into(),
            model: "fail-model".into(),
            duration_ms: 1,
        },
    )
    .await;
    register_noop(&gw).await;

    // One attempt: transport fault cools the router AND votes the breaker
    // (one failure toward its threshold, not yet open).
    gw.execute(&chat_request()).await.unwrap();

    assert!(
        cooldown_seen.lock().unwrap().iter().any(|r| r == "failing"),
        "cooldown observer must announce the cooling router, got {:?}",
        cooldown_seen.lock().unwrap()
    );
    assert!(
        breaker_seen
            .lock()
            .unwrap()
            .iter()
            .any(|(ep, _)| ep == "failing:fail-model"),
        "breaker observer must announce the endpoint, got {:?}",
        breaker_seen.lock().unwrap()
    );

    // An observer-less gateway behaves exactly as before (no panic, same
    // routing): the announce is best-effort and empty by default.
    let plain = test_gateway_with_chain();
    register_noop(&plain).await;
    assert!(plain.execute(&chat_request()).await.is_ok());
}

// --- Task 4: AllGated{resume_after} at execute exhaustion (design §3.3) ---
//
// AllGated fires iff EVERY candidate was gated (skipped by a health gate at
// selection, or attempted-and-classified as a recoverable/terminal provider
// limit) and NONE hard-failed. `resume_after` is the wall-clock min over the
// TIMED gates only; all-terminal ⇒ `None` + a `human_action` remedy.

/// Two-candidate TextChat chain `[a-model@A, b-model@B]` with the given
/// fallback triggers. Endpoints resolve to `"A:a-model"` and `"B:b-model"`.
pub(super) fn ab_chain_config(triggers: Vec<FallbackTrigger>) -> GatewayConfig {
    ab_chain_config_priced(triggers, None)
}

/// Like [`ab_chain_config`], but both models carry the given optional pricing
/// (used by the all-over-budget case).
pub(super) fn ab_chain_config_priced(
    triggers: Vec<FallbackTrigger>,
    pricing: Option<ModelPricing>,
) -> GatewayConfig {
    let mut routers = HashMap::new();
    for id in ["A", "B"] {
        routers.insert(
            id.to_string(),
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
    }
    let mut models = HashMap::new();
    for (model, provider) in [("a-model", "A"), ("b-model", "B")] {
        models.insert(
            model.to_string(),
            ModelConfig {
                id: model.to_string(),
                api_model_id: None,
                provider: provider.to_string(),
                family: None,
                capabilities: vec![Capability::TextChat],
                context_window: 4096,
                max_output_tokens: 1024,
                pricing: pricing.clone(),
                catalog: None,
                supports_structured_output: true,
                supports_tool_calling: true,
                supports_vision: true,
            },
        );
    }
    let mut chains = HashMap::new();
    chains.insert(
        "chat_chain".to_string(),
        FallbackChainConfig {
            id: "chat_chain".to_string(),
            capability: Capability::TextChat,
            models: vec![
                ChainEntry {
                    model: "a-model".to_string(),
                    router: Some("A".to_string()),
                    api_model_id: None,
                    priority: 1,
                    plane: Default::default(),
                },
                ChainEntry {
                    model: "b-model".to_string(),
                    router: Some("B".to_string()),
                    api_model_id: None,
                    priority: 2,
                    plane: Default::default(),
                },
            ],
            fallback_triggers: triggers,
        },
    );
    GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    }
}

pub(super) fn ab_gateway(config: GatewayConfig) -> Gateway {
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    Gateway::new(config, AdapterRegistry::new(), cb)
}

/// A chat adapter with a caller-chosen `id` that always fails with a
/// freshly-built error, so distinct routers can return distinct provider
/// failures in one gateway.
pub(super) struct ChatErrAdapter {
    pub(super) id: String,
    pub(super) err: Arc<dyn Fn() -> GatewayError + Send + Sync>,
}

impl crate::adapters::capability::Model for ChatErrAdapter {
    fn id(&self) -> &str {
        &self.id
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for ChatErrAdapter {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        Err((self.err)())
    }
}

pub(super) async fn register_chat_err(
    gw: &Gateway,
    id: &str,
    err: impl Fn() -> GatewayError + Send + Sync + 'static,
) {
    gw.adapters
        .register_chat(Arc::new(ChatErrAdapter {
            id: id.to_string(),
            err: Arc::new(err),
        }))
        .await;
}

/// Assert a wall-clock `resume_after` is `Some` and within `±tol_secs` of
/// `now + expected_secs`. A tolerance window (not an exact instant) keeps the
/// assertion robust against wall-clock drift, yet tight enough to reject `None`
/// and the wrong endpoint's expiry.
pub(super) fn assert_resume_near(
    resume_after: Option<chrono::DateTime<chrono::Utc>>,
    expected_secs: i64,
    tol_secs: i64,
) {
    let now = chrono::Utc::now();
    let t = resume_after.expect("resume_after should be Some");
    let lo = now + chrono::Duration::seconds(expected_secs - tol_secs);
    let hi = now + chrono::Duration::seconds(expected_secs + tol_secs);
    assert!(
        t > lo && t < hi,
        "resume_after {t} not within ±{tol_secs}s of now+{expected_secs}s (lo={lo}, hi={hi})"
    );
}

/// (1) Every candidate pre-locked (timed quota) at selection → `AllGated` whose
/// `resume_after` is the MIN over the two expiries (the nearer, B at ~1800s),
/// and no `human_action` (a timed retry exists).
#[tokio::test]
async fn all_gated_at_selection_returns_allgated_with_min_resume() {
    use crate::gates::lockout::LockReason;

    let gw = ab_gateway(ab_chain_config(vec![]));
    gw.apply_lockout(
        "A:a-model",
        LockReason::QuotaExhausted,
        Some(Instant::now() + std::time::Duration::from_secs(3600)),
    );
    gw.apply_lockout(
        "B:b-model",
        LockReason::QuotaExhausted,
        Some(Instant::now() + std::time::Duration::from_secs(1800)),
    );

    match gw.execute(&chat_request()).await.unwrap_err() {
        GatewayError::AllGated {
            resume_after,
            human_action,
            ..
        } => {
            assert_resume_near(resume_after, 1800, 150); // the nearer of 3600 / 1800
            assert!(
                human_action.is_none(),
                "a timed retry means no human action is surfaced"
            );
        }
        other => panic!("expected AllGated, got: {other}"),
    }
}

/// (2) Every candidate terminally locked (auth + credits) → `resume_after: None`
/// and a `human_action` remedy (never pause forever).
#[tokio::test]
async fn all_gated_all_terminal_returns_none_resume_with_human_action() {
    use crate::gates::lockout::LockReason;

    let gw = ab_gateway(ab_chain_config(vec![]));
    gw.apply_lockout("A:a-model", LockReason::Auth, None);
    gw.apply_lockout("B:b-model", LockReason::CreditsExhausted, None);

    match gw.execute(&chat_request()).await.unwrap_err() {
        GatewayError::AllGated {
            resume_after,
            human_action,
            ..
        } => {
            assert!(resume_after.is_none(), "all-terminal ⇒ no resume time");
            assert!(
                human_action.is_some(),
                "a terminal remedy (top-up / rotate) must be surfaced"
            );
        }
        other => panic!("expected AllGated, got: {other}"),
    }
}

/// (3) Mixed terminal (A, credits) + timed (B, quota) → `resume_after` is the
/// min over the TIMED gates only (B ~1800s), so the terminal A is excluded from the
/// wake; A's remedy is still REPORTED beside it.
///
/// This test asserted `human_action.is_none()` here — "a timed retry wins over the
/// terminal remedy" — until SP-7a's review. The two fields answer different questions:
/// `resume_after` decides whether the caller pauses (and only the timed gates can
/// contribute to it, which is the half this test has always been about), while
/// `human_action` is the diagnosis of what will STILL be wrong after the wake. Nulling
/// the second because the first exists loses information no caller can recover, and it
/// bites hardest on the reason SP-7a introduced: no deadline makes a context window
/// bigger, so an over-window candidate beside a timed one produced a wake, a retry, and
/// only then the truth.
#[tokio::test]
async fn all_gated_mixed_terminal_and_timed_uses_min_over_timed_only() {
    use crate::gates::lockout::LockReason;
    use crate::types::error::HumanAction;

    let gw = ab_gateway(ab_chain_config(vec![]));
    gw.apply_lockout("A:a-model", LockReason::CreditsExhausted, None); // terminal
    gw.apply_lockout(
        "B:b-model",
        LockReason::QuotaExhausted,
        Some(Instant::now() + std::time::Duration::from_secs(1800)),
    ); // timed

    match gw.execute(&chat_request()).await.unwrap_err() {
        GatewayError::AllGated {
            resume_after,
            human_action,
            ..
        } => {
            assert_resume_near(resume_after, 1800, 150); // terminal A excluded from the min
            assert_eq!(
                human_action,
                Some(HumanAction::TopUpCredits),
                "and A's remedy travels with the wake rather than being discarded by \
                 it — B's quota clears in 30 minutes, A's credits never do"
            );
        }
        other => panic!("expected AllGated, got: {other}"),
    }
}

/// (4) Every candidate's breaker tripped Open at selection → `AllGated` whose
/// `resume_after` comes from the breaker `next_retry` (~300s default timeout).
#[tokio::test]
async fn all_gated_all_breaker_open_resume_from_next_retry() {
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default()); // threshold 5, timeout 300s
    for ep in ["A:a-model", "B:b-model"] {
        cb.can_execute(ep); // initialize
        for _ in 0..5 {
            cb.record_failure(ep);
        }
        assert!(!cb.can_execute(ep), "breaker for {ep} should be open");
    }
    let gw = Gateway::new(ab_chain_config(vec![]), AdapterRegistry::new(), cb);

    match gw.execute(&chat_request()).await.unwrap_err() {
        GatewayError::AllGated { resume_after, .. } => {
            assert_resume_near(resume_after, 300, 120); // breaker default timeout
        }
        other => panic!("expected AllGated, got: {other}"),
    }
}

/// (5) Both candidates attempted and each fails with a recoverable 429 (no
/// configured trigger; §3.1 fallover) → each is locked in-flight, so the walk
/// exhausts to `AllGated` on THIS request, `resume_after` ~ the 60s rate-limit
/// base (the min over the just-written timed locks).
#[tokio::test]
async fn attempted_exhaustion_all_recoverable_returns_allgated() {
    let gw = ab_gateway(ab_chain_config(vec![]));
    register_chat_err(&gw, "A", || GatewayError::RateLimit {
        adapter: "A".into(),
        retry_after_ms: None,
    })
    .await;
    register_chat_err(&gw, "B", || GatewayError::RateLimit {
        adapter: "B".into(),
        retry_after_ms: None,
    })
    .await;

    match gw.execute(&chat_request()).await.unwrap_err() {
        GatewayError::AllGated { resume_after, .. } => {
            assert_resume_near(resume_after, 60, 40); // rate-limit base ~60s
        }
        other => panic!("expected AllGated, got: {other}"),
    }
}

/// (6) A hard failure among the attempts keeps `AllAttemptsFailed`: A (429,
/// recoverable → locked) falls over to B (500, unclassified → hard failure), so
/// NOT every candidate was gated. Pins that AllGated does not over-fire.
#[tokio::test]
async fn attempted_exhaustion_with_hard_failure_keeps_all_attempts_failed() {
    let gw = ab_gateway(ab_chain_config(vec![]));
    register_chat_err(&gw, "A", || GatewayError::RateLimit {
        adapter: "A".into(),
        retry_after_ms: None,
    })
    .await;
    register_chat_err(&gw, "B", || GatewayError::ProviderError {
        adapter: "B".into(),
        message: "boom".into(),
        status: Some(500),
    })
    .await;

    match gw.execute(&chat_request()).await.unwrap_err() {
        GatewayError::AllAttemptsFailed { attempts, .. } => {
            assert_eq!(
                attempts, 2,
                "both candidates were attempted; B hard-failed ⇒ not all-gated"
            );
        }
        other => panic!("expected AllAttemptsFailed, got: {other}"),
    }
}

/// (7) A chain whose entries all reference missing models → every skip is
/// Structural, so `AllGated` never fires and `NoCandidates` is preserved.
#[tokio::test]
async fn all_structural_selection_stays_no_candidates() {
    let mut routers = HashMap::new();
    routers.insert(
        "A".to_string(),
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
    let models = HashMap::new(); // no models — every chain entry is ModelNotFound
    let mut chains = HashMap::new();
    chains.insert(
        "chat_chain".to_string(),
        FallbackChainConfig {
            id: "chat_chain".to_string(),
            capability: Capability::TextChat,
            models: vec![
                ChainEntry {
                    model: "ghost-a".to_string(),
                    router: Some("A".to_string()),
                    api_model_id: None,
                    priority: 1,
                    plane: Default::default(),
                },
                ChainEntry {
                    model: "ghost-b".to_string(),
                    router: Some("A".to_string()),
                    api_model_id: None,
                    priority: 2,
                    plane: Default::default(),
                },
            ],
            fallback_triggers: vec![],
        },
    );
    let config = GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let gw = ab_gateway(config);

    match gw.execute(&chat_request()).await.unwrap_err() {
        GatewayError::NoCandidates { capability, .. } => {
            assert_eq!(capability, Capability::TextChat);
        }
        other => panic!("expected NoCandidates (all-structural), got: {other}"),
    }
}

/// (8) Every candidate priced over a tiny budget → `AllGated` with
/// `resume_after: None` + `human_action: RaiseBudget`. A DELIBERATE change from
/// the pre-(e) `NoCandidates` for an all-over-budget selection (OverBudget is a
/// `Terminal(RaiseBudget)` gate, per design §3.3).
#[tokio::test]
async fn all_over_budget_returns_allgated_raise_budget() {
    use crate::types::error::HumanAction;

    let config = ab_chain_config_priced(
        vec![],
        Some(ModelPricing {
            input_per_1k: 0.0008,
            output_per_1k: 0.004,
            per_request: None,
            cached_input_per_1k: None,
            cache_write_per_1k: None,
        }),
    );
    let gw = ab_gateway(config);

    // Every candidate's estimate (output term ~0.004 alone) exceeds this budget.
    let req = InferenceRequest {
        budget: Some(0.0001),
        ..chat_request()
    };

    match gw.execute(&req).await.unwrap_err() {
        GatewayError::AllGated {
            resume_after,
            human_action,
            ..
        } => {
            assert!(
                resume_after.is_none(),
                "over-budget is terminal ⇒ no resume"
            );
            assert_eq!(human_action, Some(HumanAction::RaiseBudget));
        }
        other => panic!("expected AllGated (raise budget), got: {other}"),
    }
}

// --- Task 6: acceptance scenarios (quota-demote-to-tier.md) ---
//
// Named end-to-end tests for the `quota-demote-to-tier.md` Gherkins whose
// observable behavior is not already pinned by Tasks 3–5. The rest of that
// feature doc's scenarios are covered by existing named tests (see the mapping
// in this crate's Task-6 report): "provider 403 quota falls over on the SAME
// request" = `recoverable_quota_403_falls_over_without_trigger`; "all tiers
// gated returns resume_after" = `all_gated_at_selection_returns_allgated_with_min_resume`;
// "mixed terminal + timed" = `all_gated_mixed_terminal_and_timed_uses_min_over_timed_only`;
// "all candidates terminal → None + human action" = `all_gated_all_terminal_returns_none_resume_with_human_action`;
// "all candidates circuit-open" = `all_gated_all_breaker_open_resume_from_next_retry`.

/// A minimal recorded `InferenceCall` attributed to `subject` (one Success
/// request on tier "free", now), used to pre-seed a store so `get_usage_since`
/// already reports usage at a tier cap — without routing a live call through
/// the engine (which would itself attempt a model).
pub(super) fn seed_request_call(subject: Uuid) -> crate::store::InferenceCall {
    crate::store::InferenceCall {
        cost_basis: None,
        charged_usd_micros: None,
        id: Uuid::new_v4(),
        session_id: None,
        project_id: None,
        capability: Capability::TextChat,
        chain_id: None,
        adapter: "seed".to_string(),
        model: "seed".to_string(),
        api_model_id: None,
        input_tokens: Some(0),
        output_tokens: Some(0),
        cost_usd: 0.0,
        cost_estimated: None,
        duration_ms: 0,
        status: crate::store::CallStatus::Success,
        error_type: None,
        fallback_sequence: 0,
        recorded_at: Utc::now(),
        subject_id: Some(subject),
        tier: Some("free".to_string()),
        run_id: None,
        credential_source: None,
        reservations: Vec::new(),
        caller_id: None,
    }
}

/// A chat adapter with a caller-chosen `id` that succeeds and bumps a shared
/// counter, so a test can prove whether the engine ever attempted it. Both A
/// and B are "healthy/ready" (a live provider would serve the request), which
/// is what makes the subscription-quota guard non-vacuous: if the hard stop
/// did NOT short-circuit, one of these WOULD be attempted.
pub(super) struct CountingOkAdapter {
    pub(super) id: String,
    pub(super) hits: Arc<std::sync::atomic::AtomicUsize>,
}

impl crate::adapters::capability::Model for CountingOkAdapter {
    fn id(&self) -> &str {
        &self.id
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for CountingOkAdapter {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        self.hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(crate::types::io::ChatResponse {
            content: Some("ok".to_string()),
            model: Some(self.id.clone()),
            ..Default::default()
        })
    }
}

/// Scenario: "Subscription quota exhaustion does NOT demote" (the demote-vs-
/// hard-stop guard). The caller's per-subject/tier `QuotaExceeded` — a hard
/// stop raised by `check_quota` BEFORE selection — must NOT fall over to the
/// next tier and must NOT become `AllGated`: no model is attempted and nothing
/// is locked out. This is the end-to-end distinction between the subscription
/// hard stop and a provider-side limit (which DOES demote via §3.1 / lockout).
#[tokio::test]
async fn subscription_quota_exhaustion_does_not_demote_or_lock() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Chain [A, B]; a store pre-seeded with one request for `subject` so a
    // 1/day tier cap is already exhausted for the very next authed call.
    let store = Arc::new(InMemoryStore::default());
    let subject = Uuid::new_v4();
    store
        .insert_inference_call(&seed_request_call(subject))
        .await
        .unwrap();

    let mut config = ab_chain_config(vec![]);
    config.constraints = ConstraintsConfig {
        tiers: HashMap::from([(
            "free".to_string(),
            TierConstraints {
                quota: requests_per_day(1),
                per_capability: HashMap::new(),
            },
        )]),
        default: None,
        require_auth: false,
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb).with_store(store);

    // Both candidates are healthy + ready: a shared counter proves neither
    // `chat` is reached once the subscription quota short-circuits selection.
    let hits = Arc::new(AtomicUsize::new(0));
    for id in ["A", "B"] {
        gw.adapters
            .register_chat(Arc::new(CountingOkAdapter {
                id: id.to_string(),
                hits: hits.clone(),
            }))
            .await;
    }

    let mut req = chat_request();
    req.auth = Some(AuthContext {
        subject_id: subject,
        tier: Some("free".to_string()),
        caller: None,
    });

    // (a) The subscription hard stop surfaces as QuotaExceeded, NOT AllGated.
    match gw.execute(&req).await.unwrap_err() {
        GatewayError::QuotaExceeded {
            unit,
            window,
            limit,
            used,
            subject: refused_subject,
            requested,
            ..
        } => {
            assert_eq!(unit, MeterUnit::Requests);
            assert_eq!(window, Window::Day);
            assert_eq!(limit, 1);
            assert_eq!(used, 1);
            assert_eq!(refused_subject, subject);
            assert_eq!(requested, 1);
        }
        other => panic!(
            "a subscription quota must hard-stop as QuotaExceeded, never demote/AllGated, got: {other}"
        ),
    }

    // (b) It fires BEFORE selection: no provider was contacted...
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "no model may be attempted on a subscription hard stop"
    );
    // (c) ...and NOTHING was locked out — a subject hard stop is not a
    // provider-side limit, so it must not demote-by-lockout either.
    assert!(
        gw.model_lockout.get("A:a-model").is_none(),
        "the subscription hard stop must not lock model A"
    );
    assert!(
        gw.model_lockout.get("B:b-model").is_none(),
        "the subscription hard stop must not lock model B"
    );
}

/// Scenario: "A durable consumer pauses and resumes at resume_after". An
/// all-gated selection surfaces `AllGated { resume_after: Some(t), .. }` whose
/// `t` is a USABLE FUTURE wall-clock instant (`t > Utc::now()`) — the concrete
/// wake-up time the orchestrator records as a durable pause. There is no
/// orchestrator here, so this asserts the pause INPUT's shape/value (a future
/// `DateTime<Utc>`), which is the contract a durable consumer depends on.
#[tokio::test]
async fn all_gated_resume_after_is_a_future_pause_instant() {
    use crate::gates::lockout::LockReason;

    let gw = ab_gateway(ab_chain_config(vec![]));
    gw.apply_lockout(
        "A:a-model",
        LockReason::QuotaExhausted,
        Some(Instant::now() + std::time::Duration::from_secs(3600)),
    );
    gw.apply_lockout(
        "B:b-model",
        LockReason::QuotaExhausted,
        Some(Instant::now() + std::time::Duration::from_secs(1800)),
    );

    match gw.execute(&chat_request()).await.unwrap_err() {
        GatewayError::AllGated { resume_after, .. } => {
            let t = resume_after.expect("a timed all-gated exposes a wake-up instant");
            assert!(
                t > chrono::Utc::now(),
                "resume_after {t} must be a FUTURE instant a durable consumer can pause until"
            );
        }
        other => panic!("expected AllGated, got: {other}"),
    }
}

// -----------------------------------------------------------------------------
// SP-7a — the engine boundary: `engine::execute` computing the pessimistic
// estimate and putting it on `SelectionCriteria`.
//
// This is the one link neither `gates/context_window.rs` (which hand-sets the
// number) nor `engine/util.rs` (which builds a `SelectionCtx` by hand) can see.
// Both of those pass unchanged if `execute` never computes the figure at all, or
// computes it and assigns the COST one instead — which compiles, because the two
// fields have the same type.
// -----------------------------------------------------------------------------

/// A `TextChat` chain of two `noop`-served models differing only in context window,
/// with the SMALL one at priority 1.
///
/// The priority order is the point: with the window gate absent or misfed, selection
/// returns `small` and the assertions below fail on the model name rather than on some
/// derived property.
pub(super) fn window_chain_config(big: u32, small: u32) -> GatewayConfig {
    let mut routers = HashMap::new();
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
    let mut models = HashMap::new();
    for (id, context_window) in [("big", big), ("small", small)] {
        models.insert(
            id.to_string(),
            ModelConfig {
                id: id.to_string(),
                api_model_id: None,
                provider: "noop".to_string(),
                family: None,
                capabilities: vec![Capability::TextChat],
                context_window,
                max_output_tokens: 1024,
                pricing: None,
                catalog: None,
                supports_structured_output: true,
                supports_tool_calling: true,
                supports_vision: true,
            },
        );
    }
    let mut chains = HashMap::new();
    chains.insert(
        "win_chain".to_string(),
        FallbackChainConfig {
            id: "win_chain".to_string(),
            capability: Capability::TextChat,
            models: vec![
                ChainEntry {
                    model: "small".to_string(),
                    router: Some("noop".to_string()),
                    api_model_id: None,
                    priority: 1,
                    plane: Default::default(),
                },
                ChainEntry {
                    model: "big".to_string(),
                    router: Some("noop".to_string()),
                    api_model_id: None,
                    priority: 2,
                    plane: Default::default(),
                },
            ],
            fallback_triggers: vec![],
        },
    );
    GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    }
}

/// A chat payload whose bulk is entirely TOOL CALLS: 40 assistant turns each
/// carrying a `fs_write` call with ~2000 bytes of arguments, against 14 bytes
/// of prose. The shape the ReAct loop produces (`executor/agent.rs`).
///
/// This is the payload that separates the two estimates, and the assertions here are
/// the fixture's own contract: the COST figure fits an 8192-token window and the
/// PESSIMISTIC one does not. Every test below that claims to tell the two apart depends
/// on both halves holding, so they are asserted once, here, rather than assumed at three
/// call sites. If a future change to either estimator collapses the gap, these fire and
/// name the reason instead of the callers silently losing their discriminating power.
pub(super) fn schema_heavy_chat_payload() -> Payload {
    // 40 calls at ~250 argument tokens each: ~10k pessimistic tokens. The cost
    // estimate counts only the prose (~3 tokens) — an assistant turn's
    // `as_text()` is empty, so its tool calls are invisible to it. With the
    // real tokenizer (AG-8 #153) the old /4-vs-/3 schema gap is gone, and
    // tool-call coverage is what separates the two figures now.
    let mut messages = vec![Message::text(MessageRole::User, "write the file")];
    let arguments = format!(
        "{{\"path\":\"src/main.rs\",\"contents\":\"{}\"}}",
        "x".repeat(2_000)
    );
    for i in 0..40 {
        messages.push(Message {
            role: MessageRole::Assistant,
            content: MessageContent::Text {
                text: String::new(),
            },
            tool_calls: vec![crate::types::request::ToolCall {
                id: format!("call_{i}"),
                name: "fs_write".into(),
                arguments: arguments.clone(),
            }],
            attachments: Vec::new(),
        });
    }
    let payload = Payload::Chat {
        messages,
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
    };
    assert!(
        estimate_input_tokens(&payload) < 8_192,
        "the COST estimate must FIT the small model, or no test built on this fixture \
         can tell the two estimates apart: {}",
        estimate_input_tokens(&payload)
    );
    assert!(
        super::util::estimate_input_tokens_pessimistic(&payload) > 8_192,
        "and the PESSIMISTIC one must not: {}",
        super::util::estimate_input_tokens_pessimistic(&payload)
    );
    payload
}

/// A `TextChat` request over `win_chain` whose sole user message is `bytes` long.
///
/// Bytes rather than tokens because bytes are what the estimator divides; the tests
/// that care about the token figure assert it explicitly rather than trusting the name.
pub(super) fn chat_request_of_length(bytes: usize) -> InferenceRequest {
    InferenceRequest {
        chain: Some("win_chain".to_string()),
        payload: Payload::Chat {
            messages: vec![Message::text(MessageRole::User, "x".repeat(bytes))],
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
        ..chat_request()
    }
}

/// The engine passes the PESSIMISTIC estimate to selection, not the cost one.
///
/// The mutation this exists to catch is one character wide: `input_tokens_pessimistic:
/// Some(input_tokens)` in `engine/execute.rs` compiles, keeps every other test in the
/// workspace green, and silently admits exactly the over-window requests the slice was
/// written to catch — because the cost estimate omits tool schemas and divides by 4.
///
/// So the fixture is a payload whose TOOL SCHEMAS are all of its bulk and whose prose is
/// negligible. The two `assert!`s below the payload state the trap as arithmetic: the
/// cost figure fits the small model, the pessimistic one does not. Whichever the engine
/// forwards decides which model answers, and the model that answers is what is asserted.
#[tokio::test]
async fn the_engine_selects_on_the_pessimistic_estimate_not_the_cost_one() {
    let payload = schema_heavy_chat_payload();
    let gw = ab_gateway(window_chain_config(128_000, 8_192));
    register_noop(&gw).await;
    let response = gw
        .execute(&InferenceRequest {
            payload,
            ..chat_request_of_length(0)
        })
        .await
        .expect("the 128k candidate can serve this request");
    assert_eq!(
        response.model,
        Some("big".to_string()),
        "`small` is the priority-1 entry and the cost estimate fits it, so it is \
         selected unless the engine forwarded the PESSIMISTIC figure"
    );
}

/// A candidate that is BOTH over-window and circuit-open still lets the run PAUSE — and
/// the terminal remedy travels with the pause instead of being discarded.
///
/// Two properties, in the one place their consequence is visible.
///
/// **(a) The gate's registration position.** `ContextWindowGate` is registered after the
/// health gates, so `small` — over-window AND breaker-open — reports `CircuitOpen`, which
/// is `Timed`, which is what puts a `resume_after` on the `AllGated`. That `Some(t)` is
/// the SELF-HEALING pause: the orchestrator's `classify_gateway_error` schedules a wake
/// at `t` and the scheduler returns the run unaided. Reporting the window instead yields
/// `resume_after: None`, which since the M1 reversal is the indefinite HOTL pause — so a
/// transient provider outage would leave the run waiting on a human with nothing to fix
/// (and, before that reversal, would have killed it outright). Moving the gate to the
/// front of `ModelSelectionService::new`'s vector left the whole workspace green before
/// this test existed.
///
/// **(b) `human_action` survives a `resume_after`.** `all_gated_error` used to null the
/// remedy whenever any timed gate set a wake, on the reasoning that "a timed retry wins
/// over the terminal remedy". SP-7a is what makes that lossy: the window is the first
/// terminal reason no elapsed time can EVER clear, so this run wakes in five minutes,
/// finds `big` still too small, and only then fails — having never told the operator the
/// one thing that was true from the start. The wake is still scheduled (waking can help;
/// `small`'s breaker may close onto a request that fits), but the message now carries
/// both halves.
#[tokio::test]
async fn an_over_window_candidate_whose_breaker_is_open_still_lets_the_run_pause() {
    use crate::types::error::HumanAction;

    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default()); // threshold 5, timeout 300s
    cb.can_execute("noop:small");
    for _ in 0..5 {
        cb.record_failure("noop:small");
    }
    assert!(
        !cb.can_execute("noop:small"),
        "the fixture needs `small`'s breaker genuinely open"
    );
    let gw = Gateway::new(
        window_chain_config(128_000, 8_192),
        AdapterRegistry::new(),
        cb,
    );

    // 1.5 MB of repeated x's ⇒ ~187k cl100k tokens (~8 per token): over BOTH windows, so `big` is terminal-gated and
    // `small` is gated twice over.
    let err = gw
        .execute(&chat_request_of_length(1_500_000))
        .await
        .expect_err("nothing in the chain can hold 200k tokens");
    let GatewayError::AllGated {
        skipped,
        human_action,
        resume_after,
        ..
    } = &err
    else {
        panic!("expected AllGated, got: {err:?}");
    };

    assert!(
        skipped
            .iter()
            .any(|s| s.contains("small") && s.contains("circuit breaker open")),
        "`small` must report the BREAKER, not the window — the breaker clears by \
         itself and the window never does: {skipped:?}"
    );
    assert_resume_near(*resume_after, 300, 120);
    assert_eq!(
        *human_action,
        Some(HumanAction::UseLargerContextWindow),
        "and the unclearable half must not be thrown away just because a wake was \
         scheduled: waking cannot make `big` bigger, and the operator needs to know \
         that now rather than in five minutes"
    );
    let rendered = format!("{err}");
    assert!(
        rendered.contains("resume after") && rendered.contains("larger context window"),
        "both must survive Display, which is the only channel that reaches a \
         NodeFailed: {rendered}"
    );
}

/// AC3, the half the selection-level test cannot see: an all-gated selection must reach
/// the caller as an `AllGated` naming the cause and the remedy, not as a bare
/// `NoCandidates`. Asserted at the engine boundary, because `all_gated_error` is what
/// makes the distinction and it lives here.
///
/// Both the typed variant AND the rendered string, deliberately. The typed check is the
/// contract; the rendered one is what an operator actually gets, because the
/// orchestrator's `classify_gateway_error` builds its journaled reason from
/// `err.to_string()` and nothing downstream destructures the error. Since the M1 reversal
/// that reason lands in a `RunPaused` rather than a `NodeFailed`, which makes it the text
/// `list_paused` shows the person who has to act before `force_wake` will help — so the
/// `human_action` assertion below is guarding recoverability, not just wording.
///
/// This is the improvement over the deleted `OrchestratorError::PromptOverBudget`, and
/// the only place it is visible: that halt named ONE number, the chain minimum, which
/// may belong to a model the request never wanted. This names each candidate's own.
#[tokio::test]
async fn a_request_over_every_window_is_all_gated_with_the_numbers() {
    use crate::types::error::HumanAction;

    let gw = ab_gateway(window_chain_config(128_000, 8_192));
    register_noop(&gw).await;
    // 1.5 MB of repeated x's ⇒ ~187k cl100k tokens (~8 per token), over both windows.
    let req = chat_request_of_length(1_500_000);
    let err = gw
        .execute(&req)
        .await
        .expect_err("nothing in the chain can hold 200k tokens");

    let GatewayError::AllGated {
        skipped,
        human_action,
        resume_after,
        ..
    } = &err
    else {
        panic!(
            "an all-gated selection must not degrade to another error — NoCandidates is \
             the structural 'nothing is configured' case and tells an operator nothing \
             about what to do: {err:?}"
        );
    };
    assert_eq!(
        *human_action,
        Some(HumanAction::UseLargerContextWindow),
        "the remedy is the window, not money and not a credential"
    );
    assert!(
        resume_after.is_none(),
        "no deadline makes a window bigger, so there is nothing to pause until: \
         {resume_after:?}"
    );
    assert!(
        skipped
            .iter()
            .any(|s| s.contains("8192-token context window")),
        "the diagnostics must name a candidate's OWN window: {skipped:?}"
    );
    assert!(
        skipped
            .iter()
            .any(|s| s.contains("128000-token context window")),
        "including the large one — an operator widening the chain needs to know 128k \
         was tried too: {skipped:?}"
    );
    let rendered = format!("{err}");
    assert!(
        rendered.contains("8192-token context window"),
        "and it must survive Display, which is the only channel that reaches a \
         NodeFailed: {rendered}"
    );
    assert!(
        rendered.contains("route to a model with a larger context window"),
        "as must the remedy: {rendered}"
    );
}

/// The STREAMING path gates on the window too, on the same estimate.
///
/// `execute_stream` builds its own `SelectionCriteria` from the same payload, in its own
/// copy of the block `execute` uses. Nothing makes the two agree — a slice that wires
/// only `execute` leaves streaming callers exactly as unprotected as before, and the
/// duplicated prose in `stream.rs`'s selection-empty comment (which names the gates that
/// can cause an `AllGated`) becomes false. So parity is asserted rather than assumed,
/// mirroring `execute_stream_all_gated_at_selection_returns_allgated`.
///
/// Streaming is where an unfit candidate costs most: `execute` can still return an error,
/// but a stream that has begun has already committed the caller, and the provider's 400
/// arrives mid-flight.
///
/// Two claims, because one of them is weak alone. The `Done` model is the discriminating
/// half — the schema-heavy payload FITS the small model on the cost estimate, so
/// forwarding the wrong figure streams from `small` — while the over-everything half
/// pins the terminal shape a caller receives, which a `Done` assertion cannot show.
#[tokio::test]
async fn execute_stream_gates_on_the_context_window_like_execute() {
    use crate::types::error::HumanAction;

    let gw = ab_gateway(window_chain_config(128_000, 8_192));
    register_noop(&gw).await;

    // (a) A request the LARGE model can hold streams from the large model, though
    // `small` is the priority-1 entry and the cost estimate fits it.
    let events = collect_stream(
        &gw,
        &InferenceRequest {
            payload: schema_heavy_chat_payload(),
            ..chat_request_of_length(0)
        },
    )
    .await;
    let done_model = events.iter().find_map(|e| match e {
        StreamEvent::Done { model, .. } => Some(model.clone()),
        _ => None,
    });
    assert_eq!(
        done_model,
        Some("big".to_string()),
        "the stream must come from the 128k candidate — streaming from `small` means \
         `execute_stream` forwarded the COST estimate: {events:?}"
    );

    // (b) A request NO candidate can hold never starts a stream at all.
    match gw.execute_stream(&chat_request_of_length(1_500_000)).await {
        Err(GatewayError::AllGated {
            human_action,
            skipped,
            ..
        }) => {
            assert_eq!(human_action, Some(HumanAction::UseLargerContextWindow));
            assert!(
                skipped
                    .iter()
                    .any(|s| s.contains("8192-token context window")),
                "with the same per-candidate diagnostics `execute` gets: {skipped:?}"
            );
        }
        Err(other) => panic!("expected Err(AllGated) before any stream, got: {other}"),
        Ok(_) => panic!(
            "a request no candidate's window can hold must not start streaming — the \
             provider would answer 400 mid-stream, after the caller has committed"
        ),
    }
}

/// SP-ROUTE-1 Task 10 — the STREAMING half of the routing-preferences wiring,
/// which nothing else covered.
///
/// `execute_stream` builds its OWN `SelectionCriteria`, so
/// `a_requests_routing_preferences_reach_selection` — which drives `execute` —
/// says nothing about it. Verified rather than assumed: reverting `stream.rs`
/// alone to `preferences: None` left the entire 416-test gateway suite green, so
/// half of SP-ROUTE-1 could have gone inert unnoticed. Filed beside
/// `execute_stream_gates_on_the_context_window_like_execute`, which exists for
/// exactly this reason on exactly this seam and shares its fixture.
///
/// BOTH halves are asserted, and the first is what makes the second mean
/// something: unfiltered, this request streams from `small`, so a test asserting
/// only "it streamed from `big`" could not tell a working `ignore` from a
/// fixture that never had a choice.
#[tokio::test]
async fn execute_stream_honours_routing_preferences_like_execute() {
    let gw = ab_gateway(window_chain_config(128_000, 8_192));
    register_noop(&gw).await;

    fn done_model(events: &[StreamEvent]) -> Option<String> {
        events.iter().find_map(|e| match e {
            StreamEvent::Done { model, .. } => Some(model.clone()),
            _ => None,
        })
    }

    // `small` is the priority-1 entry and holds an empty request comfortably, so
    // it is what an unpreferenced stream comes from.
    let plain = collect_stream(&gw, &chat_request_of_length(0)).await;
    assert_eq!(
        done_model(&plain),
        Some("small".to_string()),
        "the BEFORE state: with no preferences the priority-1 candidate serves: \
         {plain:?}"
    );

    // `ignore` naming that candidate must demote the stream to `big`.
    let mut request = chat_request_of_length(0);
    request.routing = Some(crate::types::request::RoutingPreferences {
        ignore: Some(crate::types::request::CandidateSet {
            routers: vec![],
            models: vec!["small".to_string()],
        }),
        ..Default::default()
    });
    let filtered = collect_stream(&gw, &request).await;
    assert_eq!(
        done_model(&filtered),
        Some("big".to_string()),
        "`ignore` must reach selection through `execute_stream` too — streaming \
         from `small` means the caller's preferences were dropped on this path: \
         {filtered:?}"
    );
}

/// AC9 — a stream that fails after its first chunk must reach the health
/// recorders as a FAILURE.
///
/// Before this fix the mid-stream error path returned without dispatching at
/// all, while the acquisition dispatch had already fired — so an endpoint
/// failing every stream halfway looked perfectly healthy.
///
/// `success_rate` must be 0.0, NOT 0.5. Task 4's `StreamAcquired` phase casts
/// no verdict precisely so that one attempt yields one vote; 0.5 was the floor
/// that made it impossible for Task 7's reliability multiplier to de-weight a
/// totally broken endpoint.
#[tokio::test]
async fn a_mid_stream_failure_is_recorded_as_a_failure() {
    let mut routers = HashMap::new();
    routers.insert(
        "mid".to_string(),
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
    let mut models = HashMap::new();
    models.insert(
        "mid".to_string(),
        ModelConfig {
            id: "mid".to_string(),
            api_model_id: None,
            provider: "mid".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );
    let config = GatewayConfig {
        routers,
        models,
        chains: HashMap::new(),
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(config, AdapterRegistry::new(), cb);
    gw.adapters
        .register_chat(Arc::new(FakeStreamMidFailer {
            id: "mid".to_string(),
        }))
        .await;

    let request = InferenceRequest {
        capability: Capability::TextChat,
        model: Some("mid".to_string()),
        router: Some("mid".to_string()),
        chain: None,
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
    };

    let events = collect_stream(&gw, &request).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Error { .. })),
        "the fixture must actually fail mid-stream: {events:?}"
    );

    let stats = gw
        .performance_stats("mid:mid")
        .expect("the attempt must be recorded");
    assert_eq!(
        stats.verdict_samples, 1,
        "one attempt casts exactly one verdict"
    );
    assert!(
        (stats.success_rate - 0.0).abs() < 1e-9,
        "the single verdict is a failure: {stats:?}"
    );
}

/// The positive mirror, and the reason it exists: a test that only checks a
/// failed stream records a failure also passes against an implementation that
/// records EVERY stream as a failure.
#[tokio::test]
async fn a_completed_stream_is_recorded_as_a_success_with_its_throughput() {
    use crate::types::config::ModelPricing;

    let mut routers = HashMap::new();
    routers.insert(
        "priced".to_string(),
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
    let mut models = HashMap::new();
    models.insert(
        "priced".to_string(),
        ModelConfig {
            id: "priced".to_string(),
            api_model_id: None,
            provider: "priced".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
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
        },
    );
    let config = GatewayConfig {
        routers,
        models,
        chains: HashMap::new(),
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let mut gw = Gateway::new(config, AdapterRegistry::new(), cb);
    gw.adapters
        .register_chat(Arc::new(SplitDelayStreamer {
            id: "priced".to_string(),
        }))
        .await;
    let outcomes = Arc::new(std::sync::Mutex::new(Vec::new()));
    gw.recorders
        .push(Arc::new(OutcomeRecorder(outcomes.clone())));

    let request = InferenceRequest {
        capability: Capability::TextChat,
        model: Some("priced".to_string()),
        router: Some("priced".to_string()),
        chain: None,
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
    };

    let events = collect_stream(&gw, &request).await;
    assert!(matches!(events.last(), Some(StreamEvent::Done { .. })));

    let stats = gw.performance_stats("priced:priced").expect("recorded");
    assert_eq!(stats.verdict_samples, 1, "one attempt, one verdict");
    assert!(
        (stats.success_rate - 1.0).abs() < 1e-9,
        "and it succeeded: {stats:?}"
    );
    assert_eq!(
        stats.throughput_samples, 1,
        "completion carries the token count — proves the wiring"
    );

    // Deterministic, wall-clock-independent pin on the exact count dispatched
    // (Task 5 review, Important 1): `mean_tokens_per_sec > 0.0` cannot fail once
    // `throughput_samples == 1` already forces a positive rate, so a scrambled
    // (but still positive) token count would ship silently. 500 is the fixture's
    // `output_tokens`; 1000 is its `input_tokens` — a wrong-field swap at the
    // dispatch site must be visible here.
    let recorded = outcomes.lock().unwrap();
    let completion = recorded
        .iter()
        .find(|(phase, ..)| *phase == crate::gates::AttemptPhase::StreamCompleted)
        .expect("a StreamCompleted outcome must have been dispatched");
    assert_eq!(
        completion.2,
        Some(500),
        "the completion dispatch must carry OUTPUT tokens (500), not input tokens (1000): {recorded:?}"
    );

    // ...and the same treatment for the OTHER half of the rate (whole-slice
    // review, Important 1). `throughput_samples` and `output_tokens` pin the
    // numerator; nothing pinned the DENOMINATOR, so swapping the span this
    // dispatch measures — the Critical 2 fix, and equally its reversal — left
    // the whole suite green.
    //
    // `SplitDelayStreamer` puts `SETUP_DELAY` BEFORE the first byte, so the two
    // candidate spans are distinguishable: measuring from `stream_start` sees
    // only `GENERATION_DELAY`. The completion dispatch must report TOTAL attempt
    // wall time, which is the only quantity comparable with the `Complete`
    // dispatch that writes the same endpoint key from `execute`.
    let total = (SETUP_DELAY + GENERATION_DELAY).as_millis() as u64;
    assert!(
        completion.3 >= total,
        "the completion dispatch must measure the TOTAL attempt span \
         (>= {total}ms = {SETUP_DELAY:?} pre-first-byte + {GENERATION_DELAY:?} \
         generation), not generation alone; got {}ms: {recorded:?}",
        completion.3
    );

    // The acquisition dispatch is the control: it measures the pre-first-byte
    // span only, and must NOT have grown to the total. Without this, a dispatch
    // site that reported the total EVERYWHERE would satisfy the assertion above
    // while destroying the latency signal.
    //
    // Compared RELATIONALLY rather than against an absolute upper bound. Both
    // spans start at the same `attempt_start`, so `completion > acquisition`
    // holds by construction under any scheduling delay, and fails only if the
    // two dispatches measure the same moment — which is exactly the collapse
    // being guarded against. An absolute `acquisition < total` would instead
    // flake on a loaded CI runner that stretched the 60ms setup sleep past
    // 120ms, testing the machine rather than the code.
    let acquisition = recorded
        .iter()
        .find(|(phase, ..)| *phase == crate::gates::AttemptPhase::StreamAcquired)
        .expect("a StreamAcquired outcome must have been dispatched");
    assert!(
        acquisition.3 >= SETUP_DELAY.as_millis() as u64,
        "acquisition must cover the pre-first-byte span (>= {SETUP_DELAY:?}); \
         got {}ms: {recorded:?}",
        acquisition.3
    );
    assert!(
        completion.3 > acquisition.3,
        "acquisition must still measure time-to-first-response ALONE — if it \
         also grew to the total span the latency signal is gone; got \
         acquisition {}ms vs completion {}ms: {recorded:?}",
        acquisition.3,
        completion.3
    );
}

// --- SP-ROUTE-1 whole-slice review, Critical 2 + Important 1: the two
// throughput spans must be the SAME quantity ---

/// Build a one-router/one-model chat config keyed on `id`, so each half of the
/// comparison below gets its own `"{id}:{id}"` endpoint.
pub(super) fn single_endpoint_config(id: &str) -> GatewayConfig {
    let mut routers = HashMap::new();
    routers.insert(
        id.to_string(),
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
    let mut models = HashMap::new();
    models.insert(
        id.to_string(),
        ModelConfig {
            id: id.to_string(),
            api_model_id: None,
            provider: id.to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );
    GatewayConfig {
        routers,
        models,
        chains: HashMap::new(),
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    }
}

/// Pin a request to `id`'s router+model.
pub(super) fn pinned_chat_request(id: &str) -> InferenceRequest {
    let mut r = chat_request();
    r.model = Some(id.to_string());
    r.router = Some(id.to_string());
    r
}

/// **`sort: throughput` must not pool two unlike spans.** `tokens_per_sec` is
/// derived in `PerformanceRecorder::on_outcome` from `duration_ms` BEFORE and
/// independently of the `phase` match, and the same `"{router}:{model}"` key is
/// written from both entry points — so whatever span each dispatch chose to
/// report lands in one mean. `execute` reports the WHOLE call; the end-of-stream
/// dispatch used to report generation time alone, measured from `stream_start`.
///
/// Identical real work therefore reported two different rates purely because
/// one was served streaming, and an endpoint that was faster end-to-end could
/// lose to a slower one. This is the same defect spec §6.3 forbids for latency,
/// never applied to throughput.
///
/// The fixtures do the IDENTICAL work — `SETUP_DELAY + GENERATION_DELAY` of
/// wall time and `SPLIT_DELAY_OUTPUT_TOKENS` output tokens — differing only in
/// which entry point serves them. The chosen fix is "both report output tokens
/// ÷ TOTAL attempt wall time" (rather than making `Complete` contribute no
/// throughput, which would leave `sort: throughput` measuring nothing at all
/// for a non-streaming fleet), so the two rates must agree.
///
/// The tolerance is deliberately loose relative to the defect: the bug halves
/// the streaming path's divisor, a 2x error, while the delays are large enough
/// that scheduler jitter moves each rate by a few percent.
#[tokio::test]
async fn the_same_generation_rate_reports_the_same_throughput_streaming_or_not() {
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let whole = Gateway::new(single_endpoint_config("whole"), AdapterRegistry::new(), cb);
    whole
        .adapters
        .register_chat(Arc::new(WholeCallDelayAdapter {
            id: "whole".to_string(),
        }))
        .await;

    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let split = Gateway::new(single_endpoint_config("split"), AdapterRegistry::new(), cb);
    split
        .adapters
        .register_chat(Arc::new(SplitDelayStreamer {
            id: "split".to_string(),
        }))
        .await;

    whole
        .execute(&pinned_chat_request("whole"))
        .await
        .expect("the non-streaming half must succeed");
    let events = collect_stream(&split, &pinned_chat_request("split")).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Done { .. })),
        "the streaming half must run to completion: {events:?}"
    );

    let non_streaming = whole.performance_stats("whole:whole").expect("recorded");
    let streaming = split.performance_stats("split:split").expect("recorded");
    assert_eq!(
        non_streaming.throughput_samples, 1,
        "the non-streaming path must contribute a throughput sample: {non_streaming:?}"
    );
    assert_eq!(
        streaming.throughput_samples, 1,
        "the streaming path must contribute a throughput sample: {streaming:?}"
    );

    // Bounds chosen against the DEFECT, not against a notion of precision: the
    // bug halves the streaming path's divisor, so it lands at ratio 2.0, and
    // anything under 1.55 separates from it cleanly. Reaching either bound
    // honestly would take a ~65ms stall on one path and not the other.
    let ratio = streaming.mean_tokens_per_sec / non_streaming.mean_tokens_per_sec;
    assert!(
        (0.65..=1.55).contains(&ratio),
        "identical work ({SETUP_DELAY:?} setup + {GENERATION_DELAY:?} generation, \
         {SPLIT_DELAY_OUTPUT_TOKENS} output tokens) must report the same throughput \
         whichever entry point served it, but streaming reported \
         {} tok/s against non-streaming's {} tok/s (ratio {ratio:.3}) — the streaming \
         dispatch is measuring a different span",
        streaming.mean_tokens_per_sec,
        non_streaming.mean_tokens_per_sec,
    );
}

/// A [`crate::store::GatewayStore`] that keeps every row it is handed, so a
/// test can assert on a persisted FIELD.
///
/// `InMemoryStore` cannot serve this: no `GatewayStore` READ exposes
/// `duration_ms` at all. `get_inference_calls_by_session` — the only read that
/// returns whole rows — matches only calls attributed to that session (a
/// request without one is recorded unattributed and matches nothing), and
/// every other read is a dollar/token aggregate.
///
/// The reads are `unimplemented!()` rather than empty so a future test that
/// leans on one fails loudly instead of silently asserting over nothing.
///
/// It also keeps every `reserve`, `commit` and `release` it is handed, in
/// arrival order with their arguments (see [`QuotaCall`]), so a test can assert
/// how the engine ended a reservation and with what. Every reservation is
/// GRANTED: this store counts nothing, so it can show what the engine asked for
/// and never that a limit refused it — a test of a refusal wants
/// `InMemoryStore`.
#[derive(Default)]
pub(super) struct RecordingStore {
    calls: std::sync::Mutex<Vec<crate::store::InferenceCall>>,
    traces: std::sync::Mutex<Vec<crate::store::StoredTrace>>,
    quota: std::sync::Mutex<Vec<QuotaCall>>,
}

/// One call the engine made on a [`RecordingStore`]'s reservation surface, with
/// the arguments it passed.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum QuotaCall {
    /// `reserve(subject, deltas, limits)`, and the reservation the store
    /// granted for it — the value a later `Commit` or `Release` must name.
    Reserve {
        subject: Uuid,
        deltas: Vec<(MeterUnit, Window, u64)>,
        limits: Vec<QuotaLimit>,
        reservation: crate::store::Reservation,
    },
    /// `commit(reservation, actual)`.
    Commit {
        reservation: crate::store::Reservation,
        actual: crate::store::UsageTotals,
    },
    /// `release(reservation)`.
    Release {
        reservation: crate::store::Reservation,
    },
}

impl RecordingStore {
    /// The rows persisted for `adapter`, in insertion order.
    pub(super) fn calls_for(&self, adapter: &str) -> Vec<crate::store::InferenceCall> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.adapter == adapter)
            .cloned()
            .collect()
    }

    /// Every trace persisted, in insertion order. Recorded rather than
    /// `unimplemented!()` because `execute` writes one per call it records — served
    /// or exhausted — so an unrecorded write would be a panic in every test that
    /// attaches this store.
    pub(super) fn traces(&self) -> Vec<crate::store::StoredTrace> {
        self.traces.lock().unwrap().clone()
    }

    /// Every `reserve`, `commit` and `release` received, in arrival order.
    pub(super) fn quota_calls(&self) -> Vec<QuotaCall> {
        self.quota.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl crate::store::GatewayStore for RecordingStore {
    async fn insert_inference_call(
        &self,
        call: &crate::store::InferenceCall,
    ) -> Result<Uuid, GatewayError> {
        self.calls.lock().unwrap().push(call.clone());
        Ok(call.id)
    }

    async fn get_inference_calls_by_session(
        &self,
        _session_id: Uuid,
    ) -> Result<Vec<crate::store::InferenceCall>, GatewayError> {
        unimplemented!("RecordingStore records writes; read the rows with `calls_for`")
    }

    async fn get_spend_since(&self, _since: chrono::DateTime<Utc>) -> Result<f64, GatewayError> {
        unimplemented!("RecordingStore records writes; read the rows with `calls_for`")
    }

    async fn get_spend_by_model_since(
        &self,
        _since: chrono::DateTime<Utc>,
    ) -> Result<Vec<(String, f64)>, GatewayError> {
        unimplemented!("RecordingStore records writes; read the rows with `calls_for`")
    }

    async fn get_usage_since(
        &self,
        _subject_id: Uuid,
        _since: chrono::DateTime<Utc>,
    ) -> Result<crate::store::UsageTotals, GatewayError> {
        unimplemented!("RecordingStore records writes; read the rows with `calls_for`")
    }

    async fn reserve(
        &self,
        subject: Uuid,
        deltas: &[(MeterUnit, Window, u64)],
        limits: &[QuotaLimit],
    ) -> Result<crate::store::Reservation, GatewayError> {
        let reservation = crate::store::Reservation {
            id: Uuid::new_v4(),
            subject_id: subject,
        };
        self.quota.lock().unwrap().push(QuotaCall::Reserve {
            subject,
            deltas: deltas.to_vec(),
            limits: limits.to_vec(),
            reservation: reservation.clone(),
        });
        Ok(reservation)
    }

    async fn commit(
        &self,
        reservation: &crate::store::Reservation,
        actual: &crate::store::UsageTotals,
    ) -> Result<(), GatewayError> {
        self.quota.lock().unwrap().push(QuotaCall::Commit {
            reservation: reservation.clone(),
            actual: actual.clone(),
        });
        Ok(())
    }

    async fn release(&self, reservation: &crate::store::Reservation) -> Result<(), GatewayError> {
        self.quota.lock().unwrap().push(QuotaCall::Release {
            reservation: reservation.clone(),
        });
        Ok(())
    }

    async fn insert_execution_trace(
        &self,
        trace: &crate::store::StoredTrace,
    ) -> Result<Uuid, GatewayError> {
        self.traces.lock().unwrap().push(trace.clone());
        Ok(trace.id)
    }

    async fn get_execution_trace(
        &self,
        _id: Uuid,
    ) -> Result<Option<crate::store::StoredTrace>, GatewayError> {
        unimplemented!("RecordingStore records inference calls only")
    }

    async fn get_traces_by_call(
        &self,
        _inference_call_id: Uuid,
    ) -> Result<Vec<crate::store::StoredTrace>, GatewayError> {
        unimplemented!("RecordingStore records inference calls only")
    }
}

/// SP-ROUTE-1.2 AC3 — the same unlike-spans argument as the test above, on the
/// PERSISTED column rather than the dispatch. `InferenceCall.duration_ms` was
/// written from `stream_start` (generation time alone) while `execute` writes
/// the same column with the whole attempt's wall time, so `inference_calls`
/// mixed two quantities under one name and any analytics over it was wrong with
/// nothing surfacing the fact. The completion dispatch directly above this row's
/// construction had already been moved to `attempt_start` for exactly this
/// reason; the metering row was simply never brought along.
///
/// `SplitDelayStreamer` is what makes it visible: `SETUP_DELAY` elapses BEFORE
/// the first byte, so a row measured from `stream_start` sees `GENERATION_DELAY`
/// alone — half the span, a 2x separation no scheduler jitter closes.
///
/// Both assertions are RELATIONAL against the fixture's own known delays, never
/// an absolute millisecond ceiling: a stalled runner can only stretch these
/// spans UPWARD, and both bounds are lower bounds, so a loaded machine cannot
/// turn either red. (A streaming-vs-unary RATIO was considered for the parity
/// half and rejected — it fails whenever one path alone is stalled, which tests
/// the machine rather than the code.)
#[tokio::test]
async fn a_streamed_calls_persisted_duration_includes_acquisition() {
    let store = Arc::new(RecordingStore::default());

    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let split = Gateway::new(single_endpoint_config("split"), AdapterRegistry::new(), cb)
        .with_store(store.clone());
    split
        .adapters
        .register_chat(Arc::new(SplitDelayStreamer {
            id: "split".to_string(),
        }))
        .await;

    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let whole = Gateway::new(single_endpoint_config("whole"), AdapterRegistry::new(), cb)
        .with_store(store.clone());
    whole
        .adapters
        .register_chat(Arc::new(WholeCallDelayAdapter {
            id: "whole".to_string(),
        }))
        .await;

    let events = collect_stream(&split, &pinned_chat_request("split")).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Done { .. })),
        "the streaming half must run to completion: {events:?}"
    );
    whole
        .execute(&pinned_chat_request("whole"))
        .await
        .expect("the non-streaming half must succeed");

    let total = (SETUP_DELAY + GENERATION_DELAY).as_millis() as u64;

    let streamed = store.calls_for("split");
    assert_eq!(streamed.len(), 1, "one streamed call, one metering row");
    assert!(
        streamed[0].duration_ms >= total,
        "the persisted duration must cover the TOTAL attempt span \
         (>= {total}ms = {SETUP_DELAY:?} pre-first-byte + {GENERATION_DELAY:?} generation), \
         not generation alone; got {}ms",
        streamed[0].duration_ms
    );

    // The parity half of AC3: `execute` writes this same column, and the row it
    // writes for the IDENTICAL work must clear the same bar. Both are then the
    // one quantity — output over total attempt wall time — that an analytics
    // query over `inference_calls` can pool.
    let unary = store.calls_for("whole");
    assert_eq!(unary.len(), 1, "one unary call, one metering row");
    assert!(
        unary[0].duration_ms >= total,
        "`execute` records the whole attempt's wall time in the same column \
         (>= {total}ms); got {}ms — if this ever stops holding, the streaming \
         row above is matching a quantity that moved",
        unary[0].duration_ms
    );
}

// --- SP-ROUTE-1 Task 5 review fixes: one attempt casts one verdict to every
// health recorder, not just `PerformanceRecorder` ---
//
// The review found that `AttemptPhase::StreamAcquired` — deliberately a
// latency-only observation, per Task 4 — was read ONLY by
// `PerformanceRecorder`. Every other recorder (`CircuitBreakerSink`,
// `ModelLockoutSink`, `ConnectionCooldownSink`) treated it as a full
// observation, so the acquisition dispatch's `success: true` reached
// `record_success` / `store.clear()` on EVERY streaming attempt — a real
// production defect (Critical 3 below). The tests in this section drove the
// mutation that proved it, then pin the `AttemptPhase::is_verdict()` fix.

/// A single-router/single-model ("mid"/"mid") config with NO fallback
/// candidate — used below so the point of each test is watching ONE
/// endpoint's health state evolve across repeated attempts, not fallback.
pub(super) fn mid_gateway_config() -> GatewayConfig {
    let mut routers = HashMap::new();
    routers.insert(
        "mid".to_string(),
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
    let mut models = HashMap::new();
    models.insert(
        "mid".to_string(),
        ModelConfig {
            id: "mid".to_string(),
            api_model_id: None,
            provider: "mid".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 4096,
            max_output_tokens: 1024,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );
    GatewayConfig {
        routers,
        models,
        chains: HashMap::new(),
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    }
}

/// A chat request pinned directly at the "mid" router/model (no chain).
pub(super) fn mid_chat_request() -> InferenceRequest {
    InferenceRequest {
        capability: Capability::TextChat,
        model: Some("mid".to_string()),
        router: Some("mid".to_string()),
        chain: None,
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

/// Critical 3, primary symptom. Before the `is_verdict()` fix, the
/// acquisition dispatch (`success: true`, phase `StreamAcquired`) reached
/// `CircuitBreakerSink` and called `record_success`, which RESETS
/// `Closed { failure_count }` to 0. The mid-stream failure then
/// re-incremented it to 1. Every attempt: 0 → 1 → 0 → 1 — the breaker could
/// never reach `threshold` no matter how many streams failed halfway.
#[tokio::test]
async fn repeated_mid_stream_failures_open_the_breaker() {
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig {
        threshold: 5,
        ..Default::default()
    });
    let gw = Gateway::new(mid_gateway_config(), AdapterRegistry::new(), cb.clone());
    gw.adapters
        .register_chat(Arc::new(FakeStreamMidFailer {
            id: "mid".to_string(),
        }))
        .await;
    let request = mid_chat_request();

    // try_drain_stream tolerates the breaker opening partway through: once
    // Open, selection gates the candidate and `execute_stream` returns Err
    // before any stream — a no-op for the loop, not a panic.
    for _ in 0..10 {
        try_drain_stream(&gw, &request).await;
    }

    assert_eq!(
        cb.get_state("mid:mid").name(),
        "open",
        "an endpoint failing every stream halfway must eventually be skipped"
    );
}

/// Critical 3, second symptom. A successful stream dispatches TWO
/// `success: true` outcomes (acquisition, then completion); in `HalfOpen`,
/// `record_success` increments `success_count` on each — so
/// `half_open_max_requests: 3` would close the breaker after two streaming
/// attempts, not three.
#[tokio::test]
async fn a_streaming_success_casts_one_breaker_vote_not_two() {
    use crate::circuit_breaker::BreakerState;

    let cb = CircuitBreakerManager::new(CircuitBreakerConfig {
        threshold: 1,
        timeout: std::time::Duration::from_millis(0),
        half_open_max_requests: 3,
        ..Default::default()
    });
    // Drive "mid:mid" into HalfOpen directly: one failure to Open, then one
    // `can_execute` (timeout already expired) for the Open -> HalfOpen
    // transition — mirrors `circuit_breaker.rs`'s own tests.
    cb.can_execute("mid:mid");
    cb.record_failure("mid:mid");
    assert!(cb.can_execute("mid:mid"), "expired Open must admit");
    match cb.get_state("mid:mid") {
        BreakerState::HalfOpen { success_count, .. } => assert_eq!(success_count, 0),
        other => panic!(
            "expected HalfOpen{{success_count:0}} before the attempt, got {}",
            other.name()
        ),
    }

    let gw = Gateway::new(mid_gateway_config(), AdapterRegistry::new(), cb.clone());
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "mid".to_string(),
        }))
        .await;

    let _ = collect_stream(&gw, &mid_chat_request()).await;

    match cb.get_state("mid:mid") {
        BreakerState::HalfOpen { success_count, .. } => assert_eq!(
            success_count, 1,
            "one successful streaming attempt must cast exactly one breaker vote"
        ),
        other => panic!(
            "expected still HalfOpen{{success_count:1}}, got {}",
            other.name()
        ),
    }
}

/// Critical 3, third symptom. A consumer that drops a stream after one chunk
/// (a normal SSE client disconnect) leaves only the acquisition dispatch on
/// the wire. That dispatch must NOT hand the breaker a free `record_success`
/// for an attempt whose outcome nobody knows — proven by pre-seeding a
/// NONZERO failure count and confirming an abandoned stream does not reset
/// it. A latency sample IS still legitimately recorded (`PerformanceRecorder`
/// treats `StreamAcquired` as a latency-only observation, unaffected by this
/// fix).
#[tokio::test]
async fn an_abandoned_stream_casts_no_verdict_at_all() {
    use crate::circuit_breaker::BreakerState;
    use futures::StreamExt;

    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default()); // threshold 5
    cb.can_execute("mid:mid");
    cb.record_failure("mid:mid");
    cb.record_failure("mid:mid");
    match cb.get_state("mid:mid") {
        BreakerState::Closed { failure_count } => assert_eq!(failure_count, 2),
        other => panic!(
            "expected Closed{{failure_count:2}} before the attempt, got {}",
            other.name()
        ),
    }

    let gw = Gateway::new(mid_gateway_config(), AdapterRegistry::new(), cb.clone());
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "mid".to_string(),
        }))
        .await;

    let mut stream = gw
        .execute_stream(&mid_chat_request())
        .await
        .expect("stream should start");
    let first = stream.next().await;
    assert!(
        matches!(first, Some(StreamEvent::Chunk { .. })),
        "expected the first chunk, got {first:?}"
    );
    drop(stream); // abandon mid-stream — never polled again

    match cb.get_state("mid:mid") {
        BreakerState::Closed { failure_count } => assert_eq!(
            failure_count, 2,
            "an abandoned stream must not reset the failure count via a phantom record_success"
        ),
        other => panic!("the breaker must stay Closed{{2}}, got {}", other.name()),
    }

    let stats = gw
        .performance_stats("mid:mid")
        .expect("the acquisition latency observation IS legitimately recorded");
    assert_eq!(
        stats.verdict_samples, 0,
        "nobody knows whether the abandoned stream succeeded or failed"
    );
    assert_eq!(
        stats.samples, 1,
        "the acquisition dispatch still contributes a latency sample"
    );
}

/// Critical 2 — half of AC9 had no test at all: mutating the mid-stream
/// dispatch's `error: Some(&e)` to `error: None` survived the whole suite
/// (358/358). `ConnectionCooldownSink` matches on `o.error`, so a mid-stream
/// transport fault must reach it exactly as a setup-time one already does.
#[tokio::test]
async fn a_mid_stream_timeout_cools_the_router() {
    let gw = Gateway::new(
        mid_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    register_stream_mid_err(&gw, "mid", || GatewayError::Timeout {
        adapter: "mid".to_string(),
        model: "mid".to_string(),
        duration_ms: 1,
    })
    .await;

    let _ = collect_stream(&gw, &mid_chat_request()).await;

    assert!(
        gw.cooldown.cooling_until("mid").is_some(),
        "a mid-stream Timeout must cool the router exactly like a setup-time one"
    );
}

/// Critical 2, second half — the same gap on the lockout sink: a mid-stream
/// 429 must lock the endpoint exactly like a setup-time one.
#[tokio::test]
async fn a_mid_stream_rate_limit_locks_the_endpoint() {
    use crate::gates::lockout::{LockReason, ModelLockoutRead};

    let gw = Gateway::new(
        mid_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    register_stream_mid_err(&gw, "mid", || GatewayError::RateLimit {
        adapter: "mid".to_string(),
        retry_after_ms: Some(2000),
    })
    .await;

    let _ = collect_stream(&gw, &mid_chat_request()).await;

    let locked = gw
        .model_lockout
        .locked("mid:mid")
        .expect("a mid-stream 429 must lock the endpoint exactly like a setup-time one");
    assert_eq!(locked.reason, LockReason::RateLimit);
}

/// Important 3 — a single mid-stream 429 now locks the endpoint, so on a
/// single-candidate config the NEXT `execute_stream` is gated before any
/// stream starts: `Err(AllGated { resume_after: Some(_) })`, which the
/// orchestrator turns into a durable pause. A defensible policy, but a new
/// user-visible escalation with no test before this — pinned here.
#[tokio::test]
async fn a_mid_stream_rate_limit_pauses_the_next_stream_request() {
    let gw = Gateway::new(
        mid_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    register_stream_mid_err(&gw, "mid", || GatewayError::RateLimit {
        adapter: "mid".to_string(),
        retry_after_ms: Some(2000),
    })
    .await;

    let _ = collect_stream(&gw, &mid_chat_request()).await; // locks "mid:mid"

    match gw.execute_stream(&mid_chat_request()).await {
        Err(GatewayError::AllGated { resume_after, .. }) => {
            assert!(
                resume_after.is_some(),
                "a timed 429 lock must carry a resume instant, not fail outright"
            );
        }
        Err(other) => panic!("expected AllGated, got: {other}"),
        Ok(_) => {
            panic!("expected the SECOND stream request to be paused as AllGated, not admitted")
        }
    }
}

/// Important 3, secondary — the OTHER practical effect of the C3 fix. Before
/// it, the acquisition dispatch's `store.clear(o.endpoint)` in
/// `ModelLockoutSink` (its `success: true` branch) ran on EVERY streaming
/// attempt, wiping the escalation counter immediately before the mid-stream
/// failure dispatch that followed in the SAME attempt — so a relock after a
/// prior lock expired always looked like a fresh lock (escalation reset to
/// 0) and could never escalate past the base backoff.
#[tokio::test]
async fn a_second_mid_stream_rate_limit_escalates_past_the_first() {
    let gw = Gateway::new(
        mid_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    register_stream_mid_err(&gw, "mid", || GatewayError::RateLimit {
        adapter: "mid".to_string(),
        retry_after_ms: None, // synthetic backoff, so escalation shows up in `until`
    })
    .await;
    let now = Instant::now();

    // Pre-seed as though a first lock -> release cycle already happened: an
    // EXPIRED rate-limit lock at escalation 0 — exactly what a real first
    // mid-stream 429 leaves behind once its base cooldown elapses.
    gw.apply_lockout(
        "mid:mid",
        crate::gates::lockout::LockReason::RateLimit,
        Some(now - std::time::Duration::from_secs(1)),
    );

    let _ = collect_stream(&gw, &mid_chat_request()).await; // a genuine relock

    use crate::gates::lockout::ModelLockoutRead;
    let until = gw
        .model_lockout
        .locked("mid:mid")
        .expect("relocked")
        .until
        .expect("timed lock");
    let base = crate::gates::lockout::ModelLockoutPolicy::default().rate_limit_base;
    assert!(
        until > now + base + std::time::Duration::from_secs(30),
        "a genuine relock must escalate strictly past the base backoff (~60s): \
         until={until:?} now+base={:?}",
        now + base
    );
}

/// Minor 2 — the completion dispatch sits BEFORE `yield StreamEvent::Done` in
/// `stream.rs`, and that ordering is load-bearing: in an `async_stream`
/// generator, code after a `yield` runs only on the NEXT poll. A real SSE
/// handler that stops polling once it observes the terminal `Done` event (as
/// any sane consumer does) would never resume the generator far enough to
/// run a dispatch placed AFTER that yield — the verdict would silently
/// vanish. `collect_stream` drains to `None` and would not catch a
/// regression here; this test stops exactly where a real consumer stops.
#[tokio::test]
async fn a_consumer_that_stops_at_done_still_sees_its_verdict_recorded() {
    use futures::StreamExt;

    let gw = Gateway::new(
        mid_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "mid".to_string(),
        }))
        .await;

    let mut stream = gw
        .execute_stream(&mid_chat_request())
        .await
        .expect("stream should start");
    loop {
        match stream.next().await {
            Some(StreamEvent::Done { .. }) => break,
            Some(_) => continue,
            None => panic!("stream ended without a terminal Done event"),
        }
    }
    drop(stream); // stop exactly where a real consumer stops — no further polling

    let stats = gw
        .performance_stats("mid:mid")
        .expect("recorded by the time Done was observed");
    assert_eq!(
        stats.verdict_samples, 1,
        "the verdict must already be recorded once Done is observed, not only after the \
         stream is fully drained to None"
    );
}

/// SP-ROUTE-1.2 AC1 — the same trap as the test above, one concern over: a
/// consumer that stops polling at `Done` must still be BILLED.
/// `insert_inference_call` sat AFTER the `yield`, so a streamed request was
/// metered only when its caller happened to over-poll, while a non-streaming
/// request is always metered. This is billing data.
///
/// Deliberately NOT written against `collect_stream`: that drains to `None` and
/// passes whether the write is above or below the yield, which is exactly how
/// this survived the review that caught the sibling dispatch beside it.
///
/// Asserts through `get_usage_since`, not `get_inference_calls_by_session`: this
/// request sets no session, so its row is recorded unattributed and the
/// session-keyed read cannot return it. `get_usage_since` is the only `InMemoryStore` read
/// that yields an exact ROW COUNT (`requests`) — the two spend reads are dollar
/// aggregates that read 0.0 on this unpriced config and could not tell one row
/// from none.
#[tokio::test]
async fn a_consumer_that_stops_at_done_is_still_metered() {
    use crate::store::GatewayStore;
    use futures::StreamExt;

    let store = Arc::new(InMemoryStore::default());
    let gw = Gateway::new(
        mid_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone());
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "mid".to_string(),
        }))
        .await;

    // The subject is what carries the row into `get_usage_since`: the streaming
    // path populates `InferenceCall::subject_id` from `request.auth`.
    let subject = Uuid::new_v4();
    let mut request = mid_chat_request();
    request.auth = Some(AuthContext {
        subject_id: subject,
        tier: None,

        caller: None,
    });

    let mut stream = gw
        .execute_stream(&request)
        .await
        .expect("stream should start");
    loop {
        match stream.next().await {
            Some(StreamEvent::Done { .. }) => break,
            Some(_) => continue,
            None => panic!("stream ended without a terminal Done event"),
        }
    }
    drop(stream); // stop exactly where a real consumer stops — no further polling

    let usage = store
        .get_usage_since(subject, Utc::now() - chrono::Duration::hours(1))
        .await
        .expect("the in-memory store never errors");
    assert_eq!(
        usage.requests, 1,
        "the metering row must exist once Done is observed, not only after the stream is \
         fully drained to None — otherwise a normal SSE consumer is never billed: {usage:?}"
    );
}

/// Minor 3 — a mid-stream failure's dispatch must carry `output_tokens:
/// None`, even when the provider's last good chunk reported usage. A failed
/// attempt has no meaningful rate; contributing a throughput sample for it
/// would let Task 9 average in a broken attempt's partial output.
#[tokio::test]
async fn a_mid_stream_failure_with_usage_contributes_no_throughput() {
    let gw = Gateway::new(
        mid_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    gw.adapters
        .register_chat(Arc::new(FakeStreamMidFailerWithUsage {
            id: "mid".to_string(),
        }))
        .await;

    let events = collect_stream(&gw, &mid_chat_request()).await;
    assert!(matches!(events.last(), Some(StreamEvent::Error { .. })));

    let stats = gw.performance_stats("mid:mid").expect("recorded");
    assert_eq!(
        stats.throughput_samples, 0,
        "a failed attempt must not contribute a throughput sample, even though its last \
         chunk carried usage: {stats:?}"
    );
}

/// SP-ROUTE-1 Task 6 review — Important 1. `with_random`/`with_performance`
/// have exactly one call site in the repo today (a unit test): production
/// (`execute`, `execute_stream`) builds its `ModelSelectionService` via
/// `Gateway::selection_service`, which calls `ModelSelectionService::new` and
/// nothing else. So today every production request routes off the fixed-seed
/// `DEFAULT_RNG`, and this asserts exactly that against the REAL production
/// construction path — `selection_service` is the one place both `execute`
/// and `execute_stream` build the service, extracted for this reason — not a
/// hand-mirrored copy of it.
///
/// `#[ignore]`d because it is expected to fail until SP-ROUTE-1 Task 10 adds
/// `.with_random(entropy_source)` (and, per the plan, `.with_performance`)
/// inside `selection_service`. Un-ignoring it then turns it into the
/// regression guard: if a future edit to `selection_service` drops the
/// `with_random` call, this goes red again.
#[test]
fn production_selection_never_uses_the_fixed_seed_default() {
    let gw = test_gateway();
    let config = test_config_with_noop();
    let svc = gw.selection_service(&config);
    assert!(
        !svc.uses_default_rng(),
        "production must pass an entropy-seeded source via with_random; the fixed-seed \
         DEFAULT_RNG makes every process draw the identical sequence, so weighted routing \
         synchronises across the fleet instead of spreading"
    );
}

/// `chat_chain`'s two endpoints, observed TWICE each: `noop` fast, `fail-model`
/// slow. Two is deliberately one BELOW the default `min_samples` of 3, so the
/// same fixture reads as "not measured" under the default and as "measured"
/// under a threshold of 2 — which is the only way to observe the threshold
/// itself rather than the observations.
pub(super) fn observe_twice(gw: &Gateway) {
    for _ in 0..2 {
        for (endpoint, router, duration_ms) in [
            ("failing:fail-model", "failing", 500),
            ("noop:noop", "noop", 10),
        ] {
            gw.record_outcome(&crate::gates::AttemptOutcome {
                endpoint,
                router,
                success: true,
                error: None,
                duration_ms,
                output_tokens: Some(10),
                phase: crate::gates::AttemptPhase::Complete,
            });
        }
    }
}

/// A `sort: latency` selection over `chat_chain`, through the real production
/// construction path.
pub(super) fn latency_route(gw: &Gateway, config: &GatewayConfig) -> Vec<String> {
    gw.selection_service(config)
        .select_all(&SelectionCriteria {
            capability: Capability::TextChat,
            model: None,
            router: None,
            chain: Some("chat_chain".to_string()),
            budget: None,
            input_tokens: None,
            input_tokens_pessimistic: None,
            max_output_tokens: None,
            needs_structured_output: false,
            needs_tool_calling: false,
            needs_vision: false,
            preferences: Some(crate::types::request::RoutingPreferences {
                sort: Some(crate::types::request::SortKey::Latency),
                ..Default::default()
            }),
            caller_credentials: Default::default(),
        })
        .all_candidates
        .iter()
        .map(|c| c.model.clone())
        .collect()
}

/// `ResilienceConfig::min_samples` must REACH the metric sort.
///
/// Every step of that wiring was independently deletable with a green suite —
/// `.with_performance(…, 0)`, dropping the `with_resilience` assignment,
/// `DEFAULT_MIN_SAMPLES = 1` — because nothing observed the THRESHOLD, only the
/// observations. The `→ 0` direction is the live hazard, and it is what
/// `StrategyCtx::min_samples`'s own doc warns about: an endpoint carrying live
/// samples of ONE counter while the counter being read sits at `0` beside a
/// mean of `0.0`. At zero that `0.0` is trusted, so a candidate with zero
/// LATENCY samples (a failed `Complete` casts a verdict and contributes no
/// latency) sorts first under `sort: latency`, and a candidate with zero
/// VERDICTS (a `StreamAcquired` with no completion yet) is weighed
/// `reliability: Some(0.0)` and goes last under the default.
///
/// What zero does NOT do — and an earlier version of this comment claimed it
/// did — is break a cold process. A never-observed endpoint never reaches a
/// `>=` at all: `PerformanceStore::stats` returns `None` from `m.get()?` or
/// from its `live.is_empty()` guard, and `None` is unmeasured at every
/// threshold.
///
/// The fixture holds the OBSERVATIONS fixed at two and varies only the
/// threshold, so the two halves differ in exactly the quantity under test.
#[test]
fn resilience_min_samples_reaches_the_metric_sort() {
    let config = test_config_with_failing_and_noop();

    let strict = test_gateway_with_chain();
    observe_twice(&strict);
    assert_eq!(
        latency_route(&strict, &config),
        vec!["fail-model", "noop"],
        "2 observations is BELOW the default min_samples of 3, so neither \
         candidate counts as measured and the latency sort must leave priority \
         order alone"
    );

    let lenient = test_gateway_with_chain().with_resilience(crate::resilience::ResilienceConfig {
        min_samples: 2,
        ..Default::default()
    });
    // AFTER `with_resilience`, which REBUILDS the performance store — observing
    // first would hand the samples to the store this call then discards.
    observe_twice(&lenient);
    assert_eq!(
        latency_route(&lenient, &config),
        vec!["noop", "fail-model"],
        "min_samples: 2 must reach `StrategyCtx`, so the SAME two observations \
         now count and noop's 10ms beats fail-model's 500ms despite its worse \
         priority"
    );
}

/// SP-ROUTE-1 Task 10 — the OTHER half of `selection_service`'s wiring, which no
/// tripwire covered: `.with_performance`.
///
/// Rule 2 from Task 9's Critical: **a fixture that returns a constant cannot
/// test a live source.** Production reads the gateway's REAL `PerformanceStore`
/// — the one every completing attempt mutates through `record_outcome` — so this
/// asserts the answer CHANGES: same gateway, same criteria, a different route
/// once observations land. Every metric test in `selection.rs` and `strategy.rs`
/// uses a fixed fixture and is structurally unable to make that claim, so
/// `.with_performance` could be dropped from `selection_service` and all of them
/// would stay green.
///
/// Both halves are asserted, and the BEFORE half is what makes the AFTER half
/// mean anything: a test asserting only the final order would pass against a
/// chain that was already in that order. Here the before and after orders are
/// REVERSES of each other, so no fixed answer satisfies both.
#[test]
fn production_selection_reads_the_gateways_live_performance_store() {
    let gw = test_gateway_with_chain();
    let config = test_config_with_failing_and_noop();
    // `chat_chain`: fail-model@failing is priority 1, noop@noop is priority 2 —
    // so priority order and the observed-latency order below disagree.
    let criteria = SelectionCriteria {
        capability: Capability::TextChat,
        model: None,
        router: None,
        chain: Some("chat_chain".to_string()),
        budget: None,
        input_tokens: None,
        input_tokens_pessimistic: None,
        max_output_tokens: None,
        needs_structured_output: false,
        needs_tool_calling: false,
        needs_vision: false,
        preferences: Some(crate::types::request::RoutingPreferences {
            sort: Some(crate::types::request::SortKey::Latency),
            ..Default::default()
        }),
        caller_credentials: Default::default(),
    };
    let route = || -> Vec<String> {
        gw.selection_service(&config)
            .select_all(&criteria)
            .all_candidates
            .iter()
            .map(|c| c.model.clone())
            .collect()
    };

    assert_eq!(
        route(),
        vec!["fail-model", "noop"],
        "with nothing observed a latency sort degrades to priority order (AC7) — \
         this is the BEFORE state a live read has to move away from"
    );

    // The gateway's OWN write path: `record_outcome` fans out to the
    // `PerformanceRecorder`, which holds a clone of the very store
    // `selection_service` has to read. `min_samples` is 3, so three each.
    let observe = |endpoint: &str, router: &str, duration_ms: u64| {
        gw.record_outcome(&crate::gates::AttemptOutcome {
            endpoint,
            router,
            success: true,
            error: None,
            duration_ms,
            output_tokens: Some(10),
            phase: crate::gates::AttemptPhase::Complete,
        });
    };
    for _ in 0..3 {
        observe("failing:fail-model", "failing", 500);
        observe("noop:noop", "noop", 10);
    }

    assert_eq!(
        route(),
        vec!["noop", "fail-model"],
        "`noop` is observed at 10ms against `fail-model`'s 500ms, so a latency \
         sort must now put it first DESPITE its worse priority. Same gateway and \
         same criteria as the assertion above — only the live store moved, which \
         is the one thing a constant fixture cannot demonstrate"
    );
}

// -----------------------------------------------------------------------------
// Task 11 — AC10 at the PRODUCTION construction site.
//
// `reliability` and `weight` come from the performance port and from the price
// the config carries. A bare `ModelSelectionService::new(...)` gets the NULL
// performance port, so those two fields are the ones a bare fixture structurally
// cannot observe — which is exactly why they are the two most worth asserting.
// These drive `gw.selection_service(&config)` and `gw.execute(...)` instead.
// -----------------------------------------------------------------------------

/// [`test_config_with_failing_and_noop`] with PRICES attached, chosen so that
///
/// - the estimate is EXACTLY the configured price, independently of how large
///   the request payload happens to be (1000 output tokens at `price` per 1k),
///   so the inverse-square weight below is a hand-checkable number rather than
///   an artefact of `estimate_input_tokens`; and
/// - price order (`noop` at 1.0, then `fail-model` at 2.0) is the REVERSE of
///   priority order (`fail-model` is 1, `noop` is 2), so a `sort: price` that
///   silently did nothing is visible.
pub(super) fn priced_failing_and_noop() -> GatewayConfig {
    let mut config = test_config_with_failing_and_noop();
    for (model, price) in [("fail-model", 2.0), ("noop", 1.0)] {
        let m = config.models.get_mut(model).expect("fixture model exists");
        m.max_output_tokens = 1_000;
        m.pricing = Some(ModelPricing {
            input_per_1k: 0.0,
            output_per_1k: price,
            per_request: None,
            cached_input_per_1k: None,
            cache_write_per_1k: None,
        });
    }
    config
}

pub(super) fn priced_chain_criteria() -> SelectionCriteria {
    SelectionCriteria {
        capability: Capability::TextChat,
        model: None,
        router: None,
        chain: Some("chat_chain".to_string()),
        budget: None,
        input_tokens: None,
        input_tokens_pessimistic: None,
        max_output_tokens: None,
        needs_structured_output: false,
        needs_tool_calling: false,
        needs_vision: false,
        // No `sort` ⇒ the weighted default, the one strategy that produces
        // weights at all.
        preferences: None,
        caller_credentials: Default::default(),
    }
}

/// AC10, and the half a bare fixture cannot reach: the recorded `reliability`
/// and `weight` are the values the strategy ACTUALLY used, taken from the
/// gateway's LIVE performance store.
///
/// Built on `gw.selection_service(&config)` — the real production construction
/// site — and fed through `gw.record_outcome`, the gateway's own write path, the
/// same way `production_selection_reads_the_gateways_live_performance_store`
/// does. A `ModelSelectionService::new(...)` built by hand holds the null
/// performance port, so every `stats()` is `None` and `reliability` could only
/// ever be `None`: the assertion below is one the null port CANNOT satisfy.
///
/// The two endpoints are asserted together on purpose. One is observed and one
/// is not, so a single fixture pins three separate claims at once: that a
/// measured rate reaches the trace, that an unmeasured one stays `None`, and —
/// because the two prices differ — that reliability MULTIPLIES the price weight
/// rather than replacing or being ignored by it.
#[test]
fn production_selection_records_the_weight_and_reliability_it_actually_used() {
    let config = priced_failing_and_noop();
    let gw = Gateway::new(
        config.clone(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );

    // The gateway's OWN write path. `min_samples` is 3, so exactly three
    // verdicts — two successes and one failure — put `failing:fail-model` at a
    // success rate of 2/3, a number no default and no null port produces.
    let observe = |success: bool| {
        gw.record_outcome(&crate::gates::AttemptOutcome {
            endpoint: "failing:fail-model",
            router: "failing",
            success,
            error: None,
            duration_ms: 100,
            output_tokens: Some(10),
            phase: crate::gates::AttemptPhase::Complete,
        });
    };
    observe(true);
    observe(true);
    observe(false);
    // `noop:noop` is deliberately never observed.

    let result = gw
        .selection_service(&config)
        .select_all(&priced_chain_criteria());
    let decision = result
        .decision
        .expect("a chain resolution always records a decision");
    let of = |endpoint: &str| {
        decision
            .order
            .iter()
            .find(|c| c.endpoint == endpoint)
            .unwrap_or_else(|| panic!("{endpoint} must be admitted by this fixture"))
    };

    let observed = of("failing:fail-model");
    assert_eq!(
        observed.cost,
        Some(2.0),
        "1000 output tokens at 2.0 per 1k — the price the weight is derived from"
    );
    assert_eq!(
        observed.reliability,
        Some(2.0 / 3.0),
        "two successes and one failure through the gateway's own recorder. The \
         null performance port a hand-built service would hold cannot produce \
         this — it can only ever produce `None`"
    );
    assert_eq!(
        observed.weight,
        Some(0.25 * (2.0 / 3.0)),
        "`1/2² × 2/3`. Exact rather than approximate: 0.25 is a power of two, so \
         scaling by it is lossless and this is bit-identical to what `classify` \
         computed. A weight of 0.25 would mean reliability never reached the \
         draw; a weight of 2/3 would mean price never did"
    );

    let unobserved = of("noop:noop");
    assert_eq!(unobserved.cost, Some(1.0));
    assert_eq!(
        unobserved.reliability, None,
        "never observed — and `None` rather than `Some(0.0)`, which is the \
         difference between a cold endpoint and a dead one"
    );
    assert_eq!(
        unobserved.weight,
        Some(1.0),
        "`1/1² × 1.0`: unmeasured weighs 1.0, so a cold endpoint competes on \
         price alone rather than being starved of the traffic it needs to cast \
         its first verdict"
    );

    assert_ne!(
        observed.reliability, unobserved.reliability,
        "the whole point of reading a LIVE store is that the two endpoints come \
         back different; a constant source would make them agree"
    );
}

/// AC10 — the decision escapes selection and reaches the caller.
///
/// `SelectionResult::decision` populated but never attached is a wiring point
/// deletable with a green suite, which has been a Critical in four separate
/// tasks of this slice. This is the test that kills that mutation: drop the
/// attachment in `engine/execute.rs` and the `expect` below fires.
///
/// `sort: price` rather than the default, because the price order here is the
/// REVERSE of priority order — so the recorded sequence cannot be mistaken for
/// the chain's authored one, and a decision that described the wrong ordering
/// would be visible rather than coincidentally right.
#[tokio::test]
async fn the_routing_decision_reaches_the_inference_response() {
    let gw = Gateway::new(
        priced_failing_and_noop(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    // Only the `noop` router gets an adapter; `failing` has none, so a walk that
    // reached it would fall through. It never does here — `noop` is cheapest, so
    // the price sort puts it first.
    register_noop(&gw).await;

    let request = InferenceRequest {
        chain: Some("chat_chain".to_string()),
        routing: Some(crate::types::request::RoutingPreferences {
            sort: Some(crate::types::request::SortKey::Price),
            ..Default::default()
        }),
        ..chat_request()
    };

    let response = gw
        .execute(&request)
        .await
        .expect("the noop adapter answers");
    let decision = response
        .routing
        .expect("execute must attach the selection's routing decision to the response");

    assert_eq!(decision.strategy, "price");
    assert_eq!(
        decision
            .order
            .iter()
            .map(|c| c.endpoint.clone())
            .collect::<Vec<_>>(),
        vec!["noop:noop", "failing:fail-model"],
        "price order (1.0 then 2.0) is the reverse of the chain's authored \
         priority order, so this sequence can only come from the strategy that \
         actually ran"
    );
    assert_eq!(
        decision.order[0].cost,
        Some(1.0),
        "and the per-candidate detail travels with it, not just the order"
    );
}

/// AC10 — the WEIGHTS reach the response, not merely the order.
///
/// `the_routing_decision_reaches_the_inference_response` drives `sort: price`,
/// and `PriceStrategy` returns `OrderingReport::default()` by construction — no
/// weights, no reliability. So that test asserts the production artefact only
/// for `strategy`, `order` and `cost`, while
/// `production_selection_records_the_weight_and_reliability_it_actually_used`
/// asserts the weights but never calls `execute`. Each half of the feature was
/// tested on a path where the other half is absent, which left the attachment
/// free to be replaced by a re-derivation that drops the two fields a bare
/// fixture cannot produce — verified surviving before this test existed.
///
/// So: the weighted DEFAULT, through `execute`, with the live store moved
/// first. Nothing here is reachable without both the draw's own numbers and the
/// wiring that carries them out.
#[tokio::test]
async fn the_response_carries_the_weights_the_draw_actually_used() {
    let gw = Gateway::new(
        priced_failing_and_noop(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    // Only `noop` gets an adapter. `fail-model` leads on priority and has none,
    // so the walk falls through to `noop` and the call succeeds — the decision
    // still describes both candidates.
    register_noop(&gw).await;

    let observe = |success: bool| {
        gw.record_outcome(&crate::gates::AttemptOutcome {
            endpoint: "failing:fail-model",
            router: "failing",
            success,
            error: None,
            duration_ms: 100,
            output_tokens: Some(10),
            phase: crate::gates::AttemptPhase::Complete,
        });
    };
    observe(true);
    observe(true);
    observe(false);
    // `noop:noop` is deliberately never observed.

    // No `sort`: the weighted default is the only strategy that weighs anything.
    let request = InferenceRequest {
        chain: Some("chat_chain".to_string()),
        ..chat_request()
    };
    let response = gw
        .execute(&request)
        .await
        .expect("the noop adapter answers");
    let decision = response
        .routing
        .expect("execute must attach the selection's routing decision");

    assert_eq!(decision.strategy, "grouped_weighted");
    let of = |endpoint: &str| {
        decision
            .order
            .iter()
            .find(|c| c.endpoint == endpoint)
            .unwrap_or_else(|| panic!("{endpoint} must be admitted by this fixture"))
    };

    assert_eq!(
        of("failing:fail-model").reliability,
        Some(2.0 / 3.0),
        "two successes and one failure through the gateway's own recorder, \
         carried all the way out to the caller's response"
    );
    assert_eq!(
        of("failing:fail-model").weight,
        Some(0.25 * (2.0 / 3.0)),
        "`1/2² × 2/3` — the draw weight the ordering actually used, not a \
         number re-derived at the attachment site"
    );
    assert_eq!(
        of("noop:noop").reliability,
        None,
        "never observed — and `None` must survive the trip out rather than \
         being flattened on the way"
    );
    assert_eq!(of("noop:noop").weight, Some(1.0), "`1/1² × 1.0`");
}

/// The `RoutingDecision` carried on a collected stream's terminal `Done`.
///
/// Panics rather than returning an `Option<Option<_>>` when the stream did not
/// end in a `Done` at all: a stream that ended in an `Error` would otherwise
/// read as "no decision", which is a different claim entirely.
pub(super) fn done_routing(events: &[StreamEvent]) -> Option<crate::types::trace::RoutingDecision> {
    match events.last() {
        Some(StreamEvent::Done { routing, .. }) => routing.clone(),
        other => panic!("expected a terminal Done event, got {other:?}"),
    }
}

/// AC4 — a streaming caller can ask why its provider was chosen.
///
/// Preferences already APPLY on this path: `execute_stream` builds the same
/// `SelectionCriteria` as `execute`, so filtering and ordering both work
/// identically. Only the EXPLANATION was missing — the stream yields
/// `StreamEvent`s rather than an `InferenceResponse`, so the `RoutingDecision`
/// had nowhere to ride until it joined `model`, `tokens` and `cost` on the
/// terminal `Done`.
///
/// `sort: price` rather than the default, for the same reason
/// `the_routing_decision_reaches_the_inference_response` uses it: the price
/// order here is the REVERSE of the chain's authored priority order, so the
/// recorded sequence cannot be mistaken for the chain as written.
#[tokio::test]
async fn a_streamed_request_carries_its_routing_decision() {
    let gw = Gateway::new(
        priced_failing_and_noop(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    // Only `noop` gets an adapter — and it is also the cheapest, so the price
    // sort puts it first and the walk never needs `failing`.
    register_noop(&gw).await;

    let request = InferenceRequest {
        chain: Some("chat_chain".to_string()),
        routing: Some(crate::types::request::RoutingPreferences {
            sort: Some(crate::types::request::SortKey::Price),
            ..Default::default()
        }),
        ..chat_request()
    };

    let events = collect_stream(&gw, &request).await;
    let decision = done_routing(&events)
        .expect("execute_stream must carry the selection's routing decision on `Done`");

    assert_eq!(decision.strategy, "price");
    assert_eq!(
        decision
            .order
            .iter()
            .map(|c| c.endpoint.clone())
            .collect::<Vec<_>>(),
        vec!["noop:noop", "failing:fail-model"],
        "price order (1.0 then 2.0) is the reverse of the chain's authored \
         priority order, so this sequence can only come from the strategy that \
         actually ran"
    );
}

/// AC5 — and it is the decision the selection PRODUCED, not a re-derivation at
/// the attachment site.
///
/// SP-ROUTE-1 Task 11 shipped exactly that defect on the unary path, and it
/// survived the whole suite: a decision rebuilt where the artefact is assembled
/// reproduces `strategy` and `order` perfectly, because both are derivable from
/// the candidate list already in scope there. What it cannot reproduce is
/// `reliability` and `weight` — those are the draw's own numbers, read from a
/// LIVE performance window inside `order_group`, and the code that records them
/// says outright that a second read is not guaranteed to return what the first
/// one did.
///
/// So: the weighted DEFAULT, with the gateway's own recorder moved first, and
/// the streamed decision compared WHOLE against what `execute` reports for the
/// same request and chain — per-candidate cost, reliability and weight
/// included. Then the numbers themselves, so that two matching empties cannot
/// pass for agreement.
///
/// Not flaky despite the draw being random: `chat_chain`'s two entries carry
/// DISTINCT priorities, and `GroupedWeightedStrategy` only ever reorders WITHIN
/// a priority group — so every group here is a singleton, the order is priority
/// order on both paths, and the randomness has nothing to act on.
#[tokio::test]
async fn the_streamed_decision_matches_what_execute_reports() {
    let gw = Gateway::new(
        priced_failing_and_noop(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    // `fail-model` leads on priority and has no adapter, so BOTH paths fall
    // through to `noop` — while the decision still describes both candidates.
    register_noop(&gw).await;

    // The gateway's OWN write path. `min_samples` is 3, so exactly three
    // verdicts — two successes and one failure — put `failing:fail-model` at a
    // success rate of 2/3, a number no default and no hand-built fixture
    // produces.
    let observe = |success: bool| {
        gw.record_outcome(&crate::gates::AttemptOutcome {
            endpoint: "failing:fail-model",
            router: "failing",
            success,
            error: None,
            duration_ms: 100,
            output_tokens: Some(10),
            phase: crate::gates::AttemptPhase::Complete,
        });
    };
    observe(true);
    observe(true);
    observe(false);
    // `noop:noop` is deliberately never observed here. The two calls below each
    // cast exactly ONE verdict on it, which stays below `min_samples`, so it
    // reads unmeasured for both selections and the act of measuring cannot
    // drift the two decisions apart. `failing:fail-model` takes the no-adapter
    // arm, which dispatches no outcome at all, so its 2/3 is untouched.

    // No `sort`: the weighted default is the only strategy that weighs anything.
    let request = InferenceRequest {
        chain: Some("chat_chain".to_string()),
        ..chat_request()
    };

    let unary = gw
        .execute(&request)
        .await
        .expect("the noop adapter answers")
        .routing
        .expect("execute attaches the selection's routing decision");
    let events = collect_stream(&gw, &request).await;
    let streamed = done_routing(&events)
        .expect("execute_stream must carry the selection's routing decision on `Done`");

    assert_eq!(
        &streamed,
        unary.as_ref(),
        "the streamed decision must equal the one `execute` reports for the \
         same request and chain — strategy, degradation, and every candidate's \
         cost, reliability and weight"
    );

    // ...and it is a REAL decision rather than two matching blanks: every
    // number below exists only inside the draw that actually ran.
    assert_eq!(streamed.strategy, "grouped_weighted");
    let of = |endpoint: &str| {
        streamed
            .order
            .iter()
            .find(|c| c.endpoint == endpoint)
            .unwrap_or_else(|| panic!("{endpoint} must be admitted by this fixture"))
    };
    assert_eq!(
        of("failing:fail-model").reliability,
        Some(2.0 / 3.0),
        "two successes and one failure through the gateway's own recorder, \
         carried all the way out to the STREAMING caller. A decision rebuilt at \
         the attachment site has no window to read and could only say `None`"
    );
    assert_eq!(
        of("failing:fail-model").weight,
        Some(0.25 * (2.0 / 3.0)),
        "`1/2² × 2/3` — the draw weight the ordering actually used, not a \
         number re-derived at the attachment site"
    );
    assert_eq!(
        of("noop:noop").reliability,
        None,
        "never observed above `min_samples` — and `None` must survive the trip \
         out rather than being flattened on the way"
    );
    assert_eq!(of("noop:noop").weight, Some(1.0), "`1/1² × 1.0`");
}

// ───────────────────────────────────────────────────────────────────────────
// SP-ROUTE-1.2 whole-slice review — C2, C1, I1, M1
// ───────────────────────────────────────────────────────────────────────────

/// A store whose `insert_inference_call` stalls. Models the failure mode that
/// actually bites a metering write — a saturated connection pool or an
/// unreachable database — which is LATENCY, not an `Err`. A store that returns
/// an error promptly was already handled; one that never answers was not.
pub(super) struct StalledStore {
    pub(super) stall: std::time::Duration,
}

#[async_trait::async_trait]
impl crate::store::GatewayStore for StalledStore {
    async fn insert_inference_call(
        &self,
        call: &crate::store::InferenceCall,
    ) -> Result<Uuid, GatewayError> {
        tokio::time::sleep(self.stall).await;
        Ok(call.id)
    }

    async fn get_inference_calls_by_session(
        &self,
        _session_id: Uuid,
    ) -> Result<Vec<crate::store::InferenceCall>, GatewayError> {
        unimplemented!("StalledStore exists to stall a write")
    }

    async fn get_spend_since(&self, _since: chrono::DateTime<Utc>) -> Result<f64, GatewayError> {
        unimplemented!("StalledStore exists to stall a write")
    }

    async fn get_spend_by_model_since(
        &self,
        _since: chrono::DateTime<Utc>,
    ) -> Result<Vec<(String, f64)>, GatewayError> {
        unimplemented!("StalledStore exists to stall a write")
    }

    async fn get_usage_since(
        &self,
        _subject_id: Uuid,
        _since: chrono::DateTime<Utc>,
    ) -> Result<crate::store::UsageTotals, GatewayError> {
        unimplemented!("StalledStore exists to stall a write")
    }

    async fn insert_execution_trace(
        &self,
        _trace: &crate::store::StoredTrace,
    ) -> Result<Uuid, GatewayError> {
        unimplemented!("StalledStore exists to stall a write")
    }

    async fn get_execution_trace(
        &self,
        _id: Uuid,
    ) -> Result<Option<crate::store::StoredTrace>, GatewayError> {
        unimplemented!("StalledStore exists to stall a write")
    }

    async fn get_traces_by_call(
        &self,
        _inference_call_id: Uuid,
    ) -> Result<Vec<crate::store::StoredTrace>, GatewayError> {
        unimplemented!("StalledStore exists to stall a write")
    }
}

/// Setup-failing adapter that burns a known span BEFORE failing, so a timer
/// that wrongly spans the whole walk is separable from one scoped to the
/// winning candidate. `FakeStreamFailer` fails instantly and cannot tell the
/// two apart.
pub(super) struct SlowSetupFailer {
    pub(super) id: String,
}

impl crate::adapters::capability::Model for SlowSetupFailer {
    fn id(&self) -> &str {
        &self.id
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for SlowSetupFailer {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        tokio::time::sleep(FAILED_CANDIDATE_SPAN).await;
        Err(GatewayError::ProviderError {
            adapter: self.id.clone(),
            message: "slow setup failure".to_string(),
            status: Some(500),
        })
    }

    async fn chat_stream(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<Item = Result<crate::types::request::StreamChunk, GatewayError>>
                    + Send,
            >,
        >,
        GatewayError,
    > {
        tokio::time::sleep(FAILED_CANDIDATE_SPAN).await;
        Err(GatewayError::ProviderError {
            adapter: self.id.clone(),
            message: "slow setup failure".to_string(),
            status: Some(500),
        })
    }
}

/// The span the FIRST, failing candidate burns in `the_persisted_duration_excludes_a_failed_candidates_span`.
pub(super) const FAILED_CANDIDATE_SPAN: std::time::Duration = std::time::Duration::from_millis(250);

/// C2 — the terminal `Done` must not be hostage to the metering write.
///
/// Task 1 moved `insert_inference_call` ABOVE the `yield` so a consumer that
/// stops at `Done` is still billed (AC1). That is correct and stays. What it
/// introduced is a head-of-line block the comment beside it mis-justified as
/// "the same price the dispatch above already charges": `dispatch_outcome` is a
/// SYNCHRONOUS fold over in-memory recorders and awaits nothing, while
/// `insert_inference_call` is an `async` call into a consumer-supplied store
/// with no timeout anywhere in this crate. A stalled pool therefore delayed —
/// or with a per-event consumer timeout, destroyed — the terminal event, which
/// carries the tokens, the cost and the routing decision. "Delivered but
/// unbilled" became "not delivered and unbilled".
///
/// Runs on a PAUSED clock, so it costs no wall time and measures the virtual
/// span the generator actually waited. Under the pre-fix code the assertion
/// reads the full `STALL`.
#[tokio::test(start_paused = true)]
async fn a_stalled_store_does_not_hold_the_terminal_event() {
    use futures::StreamExt;

    const STALL: std::time::Duration = std::time::Duration::from_secs(30);

    let gw = Gateway::new(
        mid_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(Arc::new(StalledStore { stall: STALL }));
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "mid".to_string(),
        }))
        .await;

    let started = tokio::time::Instant::now();
    let mut stream = gw
        .execute_stream(&mid_chat_request())
        .await
        .expect("stream should start");
    loop {
        match stream.next().await {
            Some(StreamEvent::Done { .. }) => break,
            Some(_) => continue,
            None => panic!("stream ended without a terminal Done event"),
        }
    }
    let waited = started.elapsed();

    assert!(
        waited < STALL,
        "the terminal Done must not wait on a stalled metering write: waited {waited:?} \
         of the store's {STALL:?} stall. Metering is best-effort, and that has to be \
         true of LATENCY as well as of success."
    );
}

/// C1 — a stream that dies mid-generation must still be metered.
///
/// Task 1 fixed the SUCCESS path only. The mid-stream `Err` arm returns without
/// any `insert_inference_call`, so real generated tokens — reported by the
/// provider on its last good chunk, and billed by it — were recorded nowhere.
/// `execute` writes a `CallStatus::Failed` row for the analogous exhaustion
/// (`execute.rs`, "observability + request counting"), so this was a live
/// unary-vs-streamed parity break, not a design choice.
///
/// Drained with `collect_stream` deliberately: the absence is STRUCTURAL, not a
/// polling artefact, and draining to `None` proves that — this row is missing
/// even for a consumer that over-polls.
#[tokio::test]
async fn a_stream_that_dies_mid_generation_is_still_metered() {
    let store = Arc::new(RecordingStore::default());
    let gw = Gateway::new(
        mid_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone());
    gw.adapters
        .register_chat(Arc::new(FakeStreamMidFailerWithUsage {
            id: "mid".to_string(),
        }))
        .await;

    let events = collect_stream(&gw, &mid_chat_request()).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Error { .. })),
        "the fixture must die mid-stream: {events:?}"
    );

    let rows = store.calls_for("mid");
    assert_eq!(
        rows.len(),
        1,
        "a failed stream is recorded exactly as `execute` records a failed call"
    );
    assert_eq!(rows[0].status, CallStatus::Failed);
    assert!(
        rows[0].error_type.is_some(),
        "the failure must be classified on the row, not left null"
    );
    assert_eq!(
        rows[0].output_tokens,
        Some(50),
        "the tokens the provider reported before dying are the tokens it BILLS; \
         the row is accounting, not a health observation (the recorder dispatch \
         deliberately sends None here, for a different reason)"
    );
}

/// C1, second `return` site — chain exhaustion is the other unmetered failure.
///
/// Every candidate failing at setup yields a terminal `Error` and returns with
/// no row, while `execute`'s exhaustion branch writes one attributed to the
/// last attempted candidate. Same defect, different arm; a fix to the
/// mid-stream arm alone would leave this one open.
#[tokio::test]
async fn a_stream_that_exhausts_its_chain_is_still_metered() {
    let store = Arc::new(RecordingStore::default());
    let gw = Gateway::new(
        mid_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone());
    gw.adapters
        .register_chat(Arc::new(FakeStreamFailer {
            id: "mid".to_string(),
            status: 500,
        }))
        .await;

    let events = collect_stream(&gw, &mid_chat_request()).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Error { .. })),
        "the single candidate must fail at setup: {events:?}"
    );

    let rows = store.calls_for("mid");
    assert_eq!(
        rows.len(),
        1,
        "an exhausted stream is recorded, as `execute` records an exhausted call"
    );
    assert_eq!(rows[0].status, CallStatus::Failed);
    assert_eq!(
        rows[0].output_tokens, None,
        "field-for-field parity with `execute`'s failed row, which writes \
         `tokens: None`. `Some(0)` was the tempting value and is wrong: a setup \
         failure does not prove the provider generated nothing, only that we \
         never saw a usage report. `None` is 'unknown', which is what this is."
    );
    assert_eq!(
        rows[0].cost_usd, 0.0,
        "no usage was reported, so there is nothing to cost — as `execute` does"
    );
}

/// I1 — AC3's parity claim, on the only branch where the two paths can diverge.
///
/// `a_streamed_calls_persisted_duration_includes_acquisition` uses a
/// single-candidate, first-candidate-success fixture and asserts two LOWER
/// bounds. AC3's actual requirement is stronger — the same quantity `execute`
/// records, which is the WINNING CANDIDATE's span, not the request's — and a
/// lower bound cannot tell those apart on a fixture that never falls back.
///
/// Both timers are re-bound per candidate today, so this passes. It is the
/// mutation it kills that earns it: hoisting `attempt_start` above the
/// `for (idx, candidate)` loop is a plausible one-line edit that leaves all 442
/// shipped tests green while making the streamed row absorb the failed
/// candidate's 250ms against the unary row's ~0ms — reintroducing precisely the
/// "two quantities under one name" mixing AC3 exists to end.
#[tokio::test]
async fn the_persisted_duration_excludes_a_failed_candidates_span() {
    let store = Arc::new(RecordingStore::default());
    let gw = Gateway::new(
        test_config_with_failing_and_noop(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone());
    register_noop(&gw).await;
    gw.adapters
        .register_chat(Arc::new(SlowSetupFailer {
            id: "failing".to_string(),
        }))
        .await;

    let request = InferenceRequest {
        chain: Some("chat_chain".to_string()),
        ..chat_request()
    };

    // BOTH entry points, against one store, so the comparison is like-for-like.
    let events = collect_stream(&gw, &request).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Done { .. })),
        "the second candidate must win: {events:?}"
    );
    gw.execute(&request)
        .await
        .expect("the unary half must fall back and succeed");

    let rows = store.calls_for("noop");
    assert_eq!(rows.len(), 2, "one streamed row and one unary row");
    for r in &rows {
        assert!(
            r.duration_ms < FAILED_CANDIDATE_SPAN.as_millis() as u64,
            "the winner's row must not absorb the failed candidate's {FAILED_CANDIDATE_SPAN:?}; \
             got {}ms",
            r.duration_ms
        );
        assert_eq!(
            r.fallback_sequence, 1,
            "the winner is the second candidate on both paths"
        );
    }
}

/// M1 — `Done.routing`'s documented `None` case, pinned.
///
/// The rustdoc says "`None` when no strategy ordered anything (a tier-1 direct
/// request)". That was true but unasserted, so
/// `routing: decision.or_else(|| Some(RoutingDecision::default()))` — a
/// plausible "helpful" edit that would make every direct request report a
/// fabricated empty decision — passed the whole suite. A `Some` here is a claim
/// that a strategy ran, and on this path none did.
#[tokio::test]
async fn a_direct_streamed_request_carries_no_routing_decision() {
    let gw = Gateway::new(
        mid_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "mid".to_string(),
        }))
        .await;

    // `mid_chat_request` names router AND model: one candidate, nothing ordered.
    let events = collect_stream(&gw, &mid_chat_request()).await;
    assert!(
        done_routing(&events).is_none(),
        "a direct router+model request orders nothing, so there is no decision \
         to report — reporting an empty one would claim a strategy ran"
    );
}

// ───────────────────────────────────────────────────────────────────────────
// §9.6 of the System One plan — the execution-trace writer
// ───────────────────────────────────────────────────────────────────────────

/// A store that takes the ledger row and REFUSES every trace — the shape the real
/// one produces when Postgres is unhappy (torii's `db_err`: `GatewayError` has no
/// Storage variant).
pub(super) struct TraceFailingStore {
    pub(super) calls: std::sync::Mutex<Vec<crate::store::InferenceCall>>,
}

#[async_trait::async_trait]
impl crate::store::GatewayStore for TraceFailingStore {
    async fn insert_inference_call(
        &self,
        call: &crate::store::InferenceCall,
    ) -> Result<Uuid, GatewayError> {
        self.calls.lock().unwrap().push(call.clone());
        Ok(call.id)
    }

    async fn insert_execution_trace(
        &self,
        _trace: &crate::store::StoredTrace,
    ) -> Result<Uuid, GatewayError> {
        Err(GatewayError::ProviderError {
            adapter: "postgres".into(),
            message: "the trace table is unreachable".into(),
            status: None,
        })
    }

    async fn get_inference_calls_by_session(
        &self,
        _session_id: Uuid,
    ) -> Result<Vec<crate::store::InferenceCall>, GatewayError> {
        unimplemented!("TraceFailingStore exists to refuse a trace write")
    }

    async fn get_spend_since(&self, _since: chrono::DateTime<Utc>) -> Result<f64, GatewayError> {
        unimplemented!("TraceFailingStore exists to refuse a trace write")
    }

    async fn get_spend_by_model_since(
        &self,
        _since: chrono::DateTime<Utc>,
    ) -> Result<Vec<(String, f64)>, GatewayError> {
        unimplemented!("TraceFailingStore exists to refuse a trace write")
    }

    async fn get_usage_since(
        &self,
        _subject_id: Uuid,
        _since: chrono::DateTime<Utc>,
    ) -> Result<crate::store::UsageTotals, GatewayError> {
        unimplemented!("TraceFailingStore exists to refuse a trace write")
    }

    async fn get_execution_trace(
        &self,
        _id: Uuid,
    ) -> Result<Option<crate::store::StoredTrace>, GatewayError> {
        unimplemented!("TraceFailingStore exists to refuse a trace write")
    }

    async fn get_traces_by_call(
        &self,
        _inference_call_id: Uuid,
    ) -> Result<Vec<crate::store::StoredTrace>, GatewayError> {
        unimplemented!("TraceFailingStore exists to refuse a trace write")
    }
}

/// A trace is observability, so a store that cannot take one must not fail the
/// call it describes.
///
/// The sibling `record_call` has had this property for as long as it has
/// existed, and `the_persisted_duration_excludes_a_failed_candidates_span`'s
/// doc records what happens when a metering write is treated as a precondition.
/// The trace write is a SECOND round trip on the same hot path — the one place a
/// `?` would turn an observability outage into an inference outage — so it is
/// pinned rather than assumed.
#[tokio::test]
async fn a_failing_trace_write_cannot_fail_the_call() {
    let store = Arc::new(TraceFailingStore {
        calls: std::sync::Mutex::new(Vec::new()),
    });
    let gw = test_gateway().with_store(store.clone());
    register_noop(&gw).await;

    let resp = gw
        .execute(&chat_request())
        .await
        .expect("a refused trace write must not fail the call");

    assert_eq!(resp.attempts.len(), 1, "the call ran and returned");
    assert_eq!(
        store.calls.lock().unwrap().len(),
        1,
        "and the ledger row lands: the two writes are independent"
    );
}

/// AG-8 #151 — the `chains()` accessor: the live chain configs, mirroring
/// `config.chains` one-for-one.
#[tokio::test]
async fn chains_lists_the_configured_chains() {
    let gw = test_gateway();
    let chains = gw.chains().await;
    assert_eq!(
        chains.keys().cloned().collect::<Vec<_>>(),
        vec!["chat_chain"],
        "the single configured chain, by id: {chains:?}"
    );
    assert_eq!(
        chains["chat_chain"].capability,
        Capability::TextChat,
        "and with its own config, not just its name"
    );
}

/// The accessor reads the LIVE config (a swapped config is visible on the next
/// call — nothing is cached); an empty config reads back empty.
#[tokio::test]
async fn chains_follows_update_config_and_reads_empty() {
    let gw = test_gateway();
    let mut config = test_config_with_noop();
    config.chains.insert(
        "other".into(),
        FallbackChainConfig {
            id: "other".into(),
            capability: Capability::TextEmbed,
            models: vec![],
            fallback_triggers: vec![],
        },
    );
    gw.update_config(config).await;
    let ids: Vec<String> = {
        let mut keys: Vec<_> = gw.chains().await.keys().cloned().collect();
        keys.sort();
        keys
    };
    assert_eq!(
        ids,
        vec!["chat_chain", "other"],
        "both chains after the swap"
    );

    let gw = Gateway::new(
        GatewayConfig::default(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    assert!(
        gw.chains().await.is_empty(),
        "no chains configured ⇒ no chains"
    );
}

/// gh#204: the labelled metric series beside the three unlabelled gh#106
/// counters — per-attempt counters with router/model labels, the latency
/// histogram, token/cost series, the fallback counter, and gate decisions —
/// plus the `correlation_id` span fields, pinned through a test recorder and
/// a span capture (the metrics crate's `Recorder` + `with_local_recorder`
/// pattern).
#[cfg(feature = "metrics")]
mod metrics_observability_tests {
    use super::*;
    use metrics::{
        Counter, CounterFn, Gauge, Histogram, HistogramFn, Key, KeyName, Label, Metadata, Recorder,
        SharedString, Unit,
    };
    use std::collections::HashMap;
    use std::sync::Arc;

    #[derive(Debug, Default)]
    struct RecorderState {
        counters: std::sync::Mutex<HashMap<Key, u64>>,
        histograms: std::sync::Mutex<HashMap<Key, Vec<f64>>>,
    }

    struct TestRecorder {
        state: Arc<RecorderState>,
    }

    impl TestRecorder {
        fn new() -> Self {
            Self {
                state: Arc::default(),
            }
        }

        fn counter_value(&self, key: &Key) -> u64 {
            self.state
                .counters
                .lock()
                .unwrap()
                .get(key)
                .copied()
                .unwrap_or(0)
        }

        fn histogram_values(&self, key: &Key) -> Vec<f64> {
            self.state
                .histograms
                .lock()
                .unwrap()
                .get(key)
                .cloned()
                .unwrap_or_default()
        }
    }

    fn key(name: &str, labels: &[(&str, &str)]) -> Key {
        Key::from_parts(
            name.to_string(),
            labels
                .iter()
                .map(|(k, v)| Label::new((*k).to_string(), (*v).to_string()))
                .collect::<Vec<_>>(),
        )
    }

    struct CounterOp {
        state: Arc<RecorderState>,
        key: Key,
    }

    impl CounterFn for CounterOp {
        fn increment(&self, value: u64) {
            *self
                .state
                .counters
                .lock()
                .unwrap()
                .entry(self.key.clone())
                .or_insert(0) += value;
        }

        fn absolute(&self, value: u64) {
            *self
                .state
                .counters
                .lock()
                .unwrap()
                .entry(self.key.clone())
                .or_insert(0) = value;
        }
    }

    struct HistogramOp {
        state: Arc<RecorderState>,
        key: Key,
    }

    impl HistogramFn for HistogramOp {
        fn record(&self, value: f64) {
            self.state
                .histograms
                .lock()
                .unwrap()
                .entry(self.key.clone())
                .or_default()
                .push(value);
        }
    }

    impl Recorder for TestRecorder {
        fn describe_counter(&self, _key: KeyName, _unit: Option<Unit>, _description: SharedString) {
        }

        fn describe_gauge(&self, _key: KeyName, _unit: Option<Unit>, _description: SharedString) {}

        fn describe_histogram(
            &self,
            _key: KeyName,
            _unit: Option<Unit>,
            _description: SharedString,
        ) {
        }

        fn register_counter(&self, key: &Key, _metadata: &Metadata<'_>) -> Counter {
            Counter::from_arc(Arc::new(CounterOp {
                state: self.state.clone(),
                key: key.clone(),
            }))
        }

        fn register_gauge(&self, _key: &Key, _metadata: &Metadata<'_>) -> Gauge {
            Gauge::noop()
        }

        fn register_histogram(&self, key: &Key, _metadata: &Metadata<'_>) -> Histogram {
            Histogram::from_arc(Arc::new(HistogramOp {
                state: self.state.clone(),
                key: key.clone(),
            }))
        }
    }

    #[test]
    fn labelled_metrics_and_latency_histogram_are_emitted_per_attempt() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let recorder = TestRecorder::new();
        let response = metrics::with_local_recorder(&recorder, || {
            runtime.block_on(async {
                let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
                let gw = Gateway::new(priced_gateway_config(), AdapterRegistry::new(), cb);
                gw.adapters.register_chat(Arc::new(UsageAdapter)).await;
                let mut request = priced_chat_request();
                request.correlation_id = Some("corr-204".to_string());
                gw.execute(&request).await.unwrap()
            })
        });
        assert!(response.success);

        // Back-compat (gh#106): the three unlabelled counters still fire.
        assert_eq!(recorder.counter_value(&key("gateway.calls", &[])), 1);
        assert_eq!(
            recorder.counter_value(&key("gateway.calls.success", &[])),
            1
        );
        assert_eq!(recorder.counter_value(&key("gateway.calls.failed", &[])), 0);

        // Labelled per-attempt counter: router/model/status.
        assert_eq!(
            recorder.counter_value(&key(
                "gateway.attempts",
                &[
                    ("router", "priced"),
                    ("model", "priced"),
                    ("status", "success")
                ]
            )),
            1
        );

        // Token counters by kind (input 1000 / output 500 / total 1500).
        for (kind, expected) in [("input", 1000), ("output", 500), ("total", 1500)] {
            assert_eq!(
                recorder.counter_value(&key(
                    "gateway.tokens_total",
                    &[("router", "priced"), ("model", "priced"), ("kind", kind)]
                )),
                expected,
                "tokens_total{{router=priced, model=priced, kind={kind}}}"
            );
        }

        // Latency histogram: one value, per attempt, with labels.
        let latency = recorder.histogram_values(&key(
            "gateway.attempt_latency_ms",
            &[
                ("router", "priced"),
                ("model", "priced"),
                ("status", "success"),
            ],
        ));
        assert_eq!(latency.len(), 1, "one latency value per attempt");
        assert!(latency[0] >= 0.0);

        // Cost counter in micro-dollars (`metrics` counters are u64):
        // 1000/1000 * 0.0008 + 500/1000 * 0.004 = 0.0028 USD = 2800 micro-USD.
        assert_eq!(
            recorder.counter_value(&key(
                "gateway.cost_micro_usd_total",
                &[("router", "priced"), ("model", "priced")]
            )),
            2800
        );

        // No fallback, no gates on the happy path.
        assert_eq!(
            recorder.counter_value(&key(
                "gateway.fallbacks",
                &[("router", "priced"), ("model", "priced")]
            )),
            0
        );
        assert_eq!(
            recorder.counter_value(&key("gateway.gates.decisions", &[])),
            0
        );
    }
}

/// gh#204: spans around `execute` and each candidate attempt carry the
/// caller's `correlation_id`, so a trace exporter can join span trees back
/// to the `ExecutionTrace::request_id` the same value lands on.
pub(crate) mod span_observability_tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id};
    use tracing::{Metadata, Subscriber};

    #[derive(Debug)]
    struct CapturedSpan {
        name: String,
        fields: HashMap<String, String>,
    }

    #[derive(Clone, Default)]
    pub(crate) struct SpanCapture {
        spans: Arc<std::sync::Mutex<HashMap<u64, CapturedSpan>>>,
        next_id: Arc<AtomicU64>,
        events: Arc<std::sync::Mutex<Vec<HashMap<String, String>>>>,
    }

    /// Install a fresh capture as this thread's default subscriber, and return it
    /// with the guard that uninstalls it. Same construction as the orchestrator's
    /// `CapturingSubscriber::install`, which measures why a bare `set_default`
    /// is not enough: `tracing`'s callsite `Interest` rebuilder takes a `JustOne`
    /// fast path while at most one `Dispatch` is registered process-wide, and
    /// that path resolves interest from the CURRENT THREAD's subscriber — so a
    /// subscriber-less test touching `execute`'s callsite first caches
    /// `Interest::never()` for the life of the process and blinds this capture.
    /// One always-alive `Dispatch` disarms the fast path for the whole install
    /// window (two live registrations force the registry path, which rebuilds
    /// interest against all live dispatchers on each `Dispatch::new`).
    pub(crate) fn install_capture() -> (SpanCapture, tracing::subscriber::DefaultGuard) {
        static KEEPALIVE: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
        KEEPALIVE.get_or_init(|| tracing::Dispatch::new(SpanCapture::default()));
        let capture = SpanCapture::default();
        let guard = tracing::subscriber::set_default(capture.clone());
        (capture, guard)
    }

    impl SpanCapture {
        fn field_of(&self, name: &str, field: &str) -> Option<String> {
            self.spans
                .lock()
                .unwrap()
                .values()
                .find(|span| span.name == name)
                .and_then(|span| span.fields.get(field).cloned())
        }

        /// Every span-field and event-field value captured, concatenated —
        /// the text a leak would show up in (gh#240 S5).
        pub(crate) fn all_fields_text(&self) -> String {
            let mut text = String::new();
            for span in self.spans.lock().unwrap().values() {
                for value in span.fields.values() {
                    text.push_str(value);
                    text.push('\n');
                }
            }
            for event in self.events.lock().unwrap().iter() {
                for value in event.values() {
                    text.push_str(value);
                    text.push('\n');
                }
            }
            text
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<_> = self
                .spans
                .lock()
                .unwrap()
                .values()
                .map(|s| s.name.clone())
                .collect();
            names.sort();
            names
        }
    }

    struct Fields(HashMap<String, String>);

    impl Visit for Fields {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_string(), value.to_string());
        }

        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0
                .insert(field.name().to_string(), format!("{value:?}"));
        }

        fn record_u64(&mut self, field: &Field, value: u64) {
            self.0.insert(field.name().to_string(), value.to_string());
        }

        fn record_i64(&mut self, field: &Field, value: i64) {
            self.0.insert(field.name().to_string(), value.to_string());
        }

        fn record_bool(&mut self, field: &Field, value: bool) {
            self.0.insert(field.name().to_string(), value.to_string());
        }
    }

    impl Subscriber for SpanCapture {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, attrs: &Attributes<'_>) -> Id {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
            let mut fields = Fields(HashMap::new());
            attrs.record(&mut fields);
            self.spans.lock().unwrap().insert(
                id,
                CapturedSpan {
                    name: attrs.metadata().name().to_string(),
                    fields: fields.0,
                },
            );
            Id::from_u64(id)
        }

        fn record(&self, _span: &Id, values: &tracing::span::Record<'_>) {
            let _ = values;
        }

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut fields = Fields(HashMap::new());
            event.record(&mut fields);
            self.events.lock().unwrap().push(fields.0);
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }

    #[test]
    fn execute_and_attempt_spans_carry_the_callers_correlation_id() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (capture, _guard) = install_capture();
        runtime.block_on(async {
            let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
            let gw = Gateway::new(priced_gateway_config(), AdapterRegistry::new(), cb);
            gw.adapters.register_chat(Arc::new(UsageAdapter)).await;
            let mut request = priced_chat_request();
            request.correlation_id = Some("corr-204-span".to_string());
            let response = gw.execute(&request).await.unwrap();
            assert!(response.success);
        });

        assert_eq!(
            capture.field_of("execute", "correlation_id").as_deref(),
            Some("corr-204-span"),
            "captured spans: {:?}",
            capture.names()
        );
        assert_eq!(
            capture
                .field_of("attempt_candidate", "correlation_id")
                .as_deref(),
            Some("corr-204-span"),
            "captured spans: {:?}",
            capture.names()
        );
    }
}

// ---------------------------------------------------------------------------
// gh#241 S5: one costing rule in the engine
// ---------------------------------------------------------------------------

fn priced_noop_gateway(pricing: Option<ModelPricing>) -> Gateway {
    let mut config = test_config_with_noop();
    let model = config.models.get_mut("noop").expect("noop model");
    model.pricing = pricing;
    model.capabilities = vec![Capability::TextChat, Capability::ImageGenerate];
    Gateway::new(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
}

#[tokio::test]
async fn a_zero_priced_model_that_reports_no_usage_costs_zero_not_none() {
    let gw = priced_noop_gateway(Some(ModelPricing {
        cache_write_per_1k: None,
        input_per_1k: 0.0,
        output_per_1k: 0.0,
        per_request: None,
        cached_input_per_1k: None,
    }));
    register_noop(&gw).await;
    let resp = gw.execute(&chat_request()).await.expect("noop serves");
    let actual = resp.actual_cost.expect("zero-priced call has a cost");
    assert_eq!(actual.total_cost, 0.0);
}

#[tokio::test]
async fn a_per_request_priced_call_reports_its_fee_without_usage() {
    let gw = priced_noop_gateway(Some(ModelPricing {
        cache_write_per_1k: None,
        input_per_1k: 0.0,
        output_per_1k: 0.0,
        per_request: Some(0.04),
        cached_input_per_1k: None,
    }));
    register_noop(&gw).await;
    let req = InferenceRequest {
        capability: Capability::ImageGenerate,
        model: Some("noop".to_string()),
        router: Some("noop".to_string()),
        payload: Payload::ImageGenerate {
            prompt: "a cat".to_string(),
            size: None,
            quality: None,
            style: None,
            n: 1,
        },
        ..chat_request()
    };
    let resp = gw.execute(&req).await.expect("noop generates");
    let actual = resp.actual_cost.expect("fee-priced call has a cost");
    assert!(
        (actual.total_cost - 0.04).abs() < 1e-12,
        "{}",
        actual.total_cost
    );
}

#[tokio::test]
async fn a_token_priced_call_without_usage_reports_no_actual_cost() {
    let gw = priced_noop_gateway(Some(ModelPricing {
        cache_write_per_1k: None,
        input_per_1k: 0.010,
        output_per_1k: 0.030,
        per_request: None,
        cached_input_per_1k: None,
    }));
    register_noop(&gw).await;
    let resp = gw.execute(&chat_request()).await.expect("noop serves");
    assert!(resp.actual_cost.is_none());
}

// ---------------------------------------------------------------------------
// gh#241 S6b: unary responses carry attribution; rows carry basis + charge
// ---------------------------------------------------------------------------

fn usage_fake(
    id: &'static str,
    input: u32,
    output: u32,
) -> Arc<dyn crate::adapters::capability::ChatModel> {
    struct UsageFake {
        id: &'static str,
        input: u32,
        output: u32,
    }
    impl crate::adapters::capability::Model for UsageFake {
        fn id(&self) -> &str {
            self.id
        }
    }
    #[async_trait::async_trait]
    impl crate::adapters::capability::ChatModel for UsageFake {
        async fn chat(
            &self,
            _cfg: &RouterConfig,
            _req: &crate::types::io::ChatRequest,
        ) -> Result<crate::types::io::ChatResponse, GatewayError> {
            Ok(crate::types::io::ChatResponse {
                content: Some("ok".into()),
                usage: Some(TokenUsage {
                    input_tokens: self.input,
                    output_tokens: self.output,
                    total_tokens: self.input + self.output,
                    ..TokenUsage::default()
                }),
                ..Default::default()
            })
        }
    }
    Arc::new(UsageFake { id, input, output })
}

fn chain_gateway_with(
    models: Vec<ModelConfig>,
    routers: Vec<&str>,
    chain: Vec<ChainEntry>,
) -> Gateway {
    let mut config = priced_gateway_config();
    for r in routers {
        config.routers.insert(
            r.to_string(),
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
    }
    for m in models {
        config.models.insert(m.id.clone(), m);
    }
    config.chains.insert(
        "c".to_string(),
        FallbackChainConfig {
            id: "c".to_string(),
            capability: Capability::TextChat,
            models: chain,
            fallback_triggers: vec![],
        },
    );
    Gateway::new(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
}

fn chain_entry(model: &str, router: &str, priority: u8) -> ChainEntry {
    ChainEntry {
        model: model.to_string(),
        router: Some(router.to_string()),
        api_model_id: None,
        priority,
        plane: Default::default(),
    }
}

fn chain_request() -> InferenceRequest {
    InferenceRequest {
        chain: Some("c".to_string()),
        ..chat_request()
    }
}

#[tokio::test]
async fn every_served_response_carries_its_attribution() {
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    gw.adapters.register_chat(Arc::new(UsageAdapter)).await;
    let resp = gw.execute(&priced_chat_request()).await.expect("serves");
    let a = resp
        .attribution
        .as_deref()
        .expect("attribution on every Ok");
    assert_eq!(a.router, "priced");
    assert_eq!(a.model, "priced");
    assert_eq!(a.api_model_id, "priced");
    assert_eq!(a.usage.as_ref().map(|u| u.input_tokens), Some(1000));
    let cost = resp.actual_cost.as_ref().expect("actual cost");
    let attributed = a.cost.as_ref().expect("attributed cost");
    assert_eq!(attributed.total_cost, cost.total_cost);
    assert_eq!(attributed.input_cost, cost.input_cost);
    assert_eq!(attributed.output_cost, cost.output_cost);
    assert_eq!(a.cost_basis, crate::types::cost::CostBasis::Priced);
    assert_eq!(
        a.charged_usd_micros,
        crate::types::cost::usd_to_micros_ceil(cost.total_cost)
    );
    assert_eq!(
        a.credential_source,
        Some(crate::types::credential::CredentialSource::Operator)
    );
}

#[tokio::test]
async fn the_attribution_names_the_router_that_served_not_the_models_default() {
    use crate::store::{GatewayStore, InMemoryStore};
    // Model "priced" defaults to provider "priced"; the chain entry
    // routes it through router "y", whose adapter reports usage.
    let mut model = priced_gateway_config().models["priced"].clone();
    model.id = "m".to_string();
    model.provider = "priced".to_string();
    let store = Arc::new(InMemoryStore::default());
    let gw = chain_gateway_with(vec![model], vec!["y"], vec![chain_entry("m", "y", 1)])
        .with_store(store.clone());
    gw.adapters.register_chat(usage_fake("y", 100, 50)).await;

    let session_id = Uuid::new_v4();
    let mut req = chain_request();
    req.session_id = Some(session_id);
    let resp = gw.execute(&req).await.expect("serves via y");
    let a = resp.attribution.as_deref().expect("attribution");
    assert_eq!(a.router, "y");
    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].adapter, "y");
}

#[tokio::test]
async fn the_attribution_names_the_model_the_adapter_received() {
    let seen = Arc::new(std::sync::Mutex::new(None));
    let mut config = test_config_with_noop();
    config
        .models
        .get_mut("noop")
        .expect("noop model")
        .api_model_id = Some("noop-v2".to_string());
    let gw = Gateway::new(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    gw.adapters
        .register_chat(Arc::new(RecordingAdapter {
            seen_model: seen.clone(),
        }))
        .await;
    let mut req = chat_request();
    req.chain = Some("chat_chain".to_string());
    let resp = gw.execute(&req).await.expect("serves");
    assert_eq!(*seen.lock().unwrap(), Some("noop-v2".to_string()));
    let a = resp.attribution.as_deref().expect("attribution");
    assert_eq!(a.api_model_id, "noop-v2");
    assert_eq!(a.model, "noop");
}

#[tokio::test]
async fn the_attribution_names_the_recorded_row() {
    use crate::store::{GatewayStore, InMemoryStore};
    let store = Arc::new(InMemoryStore::default());
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone());
    gw.adapters.register_chat(Arc::new(UsageAdapter)).await;

    let session_id = Uuid::new_v4();
    let mut req = priced_chat_request();
    req.session_id = Some(session_id);
    let resp = gw.execute(&req).await.expect("serves");
    let a = resp.attribution.as_deref().expect("attribution");

    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(a.call_id, row.id);
    assert_eq!(row.cost_basis, Some(crate::types::cost::CostBasis::Priced));
    let cost = a.cost.as_ref().expect("attributed cost");
    assert_eq!(row.cost_usd, cost.total_cost);
    assert_eq!(row.charged_usd_micros, Some(a.charged_usd_micros));
}

#[tokio::test]
async fn a_store_less_gateway_still_attributes_the_call() {
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    gw.adapters.register_chat(Arc::new(UsageAdapter)).await;
    let first = gw.execute(&priced_chat_request()).await.expect("serves");
    let second = gw.execute(&priced_chat_request()).await.expect("serves");
    let a = first.attribution.as_deref().expect("attribution");
    let b = second.attribution.as_deref().expect("attribution");
    assert_ne!(a.call_id, b.call_id);
    assert_ne!(a.call_id, Uuid::nil());
    assert_ne!(b.call_id, Uuid::nil());
}

#[tokio::test]
async fn an_unpriced_response_is_attributed_with_no_cost_and_says_why() {
    let gw = test_gateway();
    register_noop(&gw).await;
    let resp = gw.execute(&chat_request()).await.expect("serves");
    let a = resp.attribution.as_deref().expect("attribution");
    assert!(a.cost.is_none());
    assert_eq!(a.cost_basis, crate::types::cost::CostBasis::Unpriced);
    assert_eq!(a.charged_usd_micros, 0);
}

#[tokio::test]
async fn a_fallback_response_attributes_the_candidate_that_served() {
    struct RateLimitedFake;
    impl crate::adapters::capability::Model for RateLimitedFake {
        fn id(&self) -> &str {
            "bad"
        }
    }
    #[async_trait::async_trait]
    impl crate::adapters::capability::ChatModel for RateLimitedFake {
        async fn chat(
            &self,
            _cfg: &RouterConfig,
            _req: &crate::types::io::ChatRequest,
        ) -> Result<crate::types::io::ChatResponse, GatewayError> {
            Err(GatewayError::RateLimit {
                adapter: "bad".into(),
                retry_after_ms: None,
            })
        }
    }
    let bad_model = ModelConfig {
        id: "bad".to_string(),
        api_model_id: None,
        provider: "bad".to_string(),
        family: None,
        capabilities: vec![Capability::TextChat],
        context_window: 4096,
        max_output_tokens: 1024,
        pricing: None,
        catalog: None,
        supports_structured_output: true,
        supports_tool_calling: true,
        supports_vision: true,
    };
    let gw = chain_gateway_with(
        vec![bad_model],
        vec!["bad"],
        vec![
            chain_entry("bad", "bad", 1),
            chain_entry("priced", "priced", 2),
        ],
    );
    gw.adapters.register_chat(Arc::new(RateLimitedFake)).await;
    gw.adapters.register_chat(Arc::new(UsageAdapter)).await;

    let resp = gw.execute(&chain_request()).await.expect("second serves");
    let a = resp.attribution.as_deref().expect("attribution");
    assert_eq!(a.model, "priced");
    assert_eq!(a.router, "priced");
    assert_eq!(resp.attempts.len(), 2);
}

#[tokio::test]
async fn a_rejected_attempt_before_a_fallback_reports_its_tokens_and_cost() {
    use crate::store::{GatewayStore, InMemoryStore};
    struct RejectingFake;
    impl crate::adapters::capability::Model for RejectingFake {
        fn id(&self) -> &str {
            "rej"
        }
    }
    #[async_trait::async_trait]
    impl crate::adapters::capability::ChatModel for RejectingFake {
        async fn chat(
            &self,
            _cfg: &RouterConfig,
            _req: &crate::types::io::ChatRequest,
        ) -> Result<crate::types::io::ChatResponse, GatewayError> {
            Err(GatewayError::InputRejected {
                adapter: "rej".into(),
                message: "bad input".into(),
                usage: Some(TokenUsage {
                    input_tokens: 100,
                    output_tokens: 50,
                    total_tokens: 150,
                    ..TokenUsage::default()
                }),
            })
        }
    }
    let rej_model = ModelConfig {
        id: "rej".to_string(),
        api_model_id: None,
        provider: "rej".to_string(),
        family: None,
        capabilities: vec![Capability::TextChat],
        context_window: 4096,
        max_output_tokens: 1024,
        pricing: Some(ModelPricing {
            cache_write_per_1k: None,
            input_per_1k: 0.0008,
            output_per_1k: 0.004,
            per_request: None,
            cached_input_per_1k: None,
        }),
        catalog: None,
        supports_structured_output: true,
        supports_tool_calling: true,
        supports_vision: true,
    };
    let store = Arc::new(InMemoryStore::default());
    let gw = chain_gateway_with(
        vec![rej_model],
        vec!["rej"],
        vec![
            chain_entry("rej", "rej", 1),
            chain_entry("priced", "priced", 2),
        ],
    )
    .with_store(store.clone());
    gw.adapters.register_chat(Arc::new(RejectingFake)).await;
    gw.adapters.register_chat(Arc::new(UsageAdapter)).await;

    let session_id = Uuid::new_v4();
    let mut req = chain_request();
    req.session_id = Some(session_id);
    let resp = gw.execute(&req).await.expect("second serves");
    let first = &resp.attempts[0];
    assert_eq!(first.tokens.as_ref().map(|u| u.input_tokens), Some(100));
    // 100 in @ 0.0008/1k + 50 out @ 0.004/1k = $0.00028.
    let first_cost = first.cost.expect("rejected attempt costed");
    assert!((first_cost - 0.00028).abs() < 1e-12, "{first_cost}");

    let a = resp.attribution.as_deref().expect("attribution");
    let served = crate::types::cost::usd_to_micros_ceil(
        resp.actual_cost.as_ref().expect("served cost").total_cost,
    );
    assert_eq!(a.charged_usd_micros, 280u64.saturating_add(served));

    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].charged_micros(), a.charged_usd_micros);
}

#[tokio::test]
async fn a_credential_never_reaches_the_attribution_the_error_or_the_row() {
    use crate::store::{GatewayStore, InMemoryStore};
    struct CapFake {
        fail: bool,
    }
    impl crate::adapters::capability::Model for CapFake {
        fn uses_router_credential(&self) -> bool {
            true
        }
        fn id(&self) -> &str {
            "cap"
        }
    }
    #[async_trait::async_trait]
    impl crate::adapters::capability::ChatModel for CapFake {
        async fn chat(
            &self,
            _cfg: &RouterConfig,
            _req: &crate::types::io::ChatRequest,
        ) -> Result<crate::types::io::ChatResponse, GatewayError> {
            if self.fail {
                return Err(GatewayError::ProviderError {
                    adapter: "cap".into(),
                    message: "boom".into(),
                    status: Some(500),
                });
            }
            Ok(crate::types::io::ChatResponse {
                content: Some("ok".into()),
                usage: Some(TokenUsage {
                    input_tokens: 10,
                    output_tokens: 5,
                    total_tokens: 15,
                    ..TokenUsage::default()
                }),
                ..Default::default()
            })
        }
    }
    const SENTINEL: &str = "SENTINEL-credential-value";

    // Served call: sentinel absent from attribution JSON and row JSON.
    let mut config = cap_config();
    config
        .models
        .get_mut("cap-model")
        .expect("cap model")
        .pricing = Some(ModelPricing {
        cache_write_per_1k: None,
        input_per_1k: 0.001,
        output_per_1k: 0.002,
        per_request: None,
        cached_input_per_1k: None,
    });
    let store = Arc::new(InMemoryStore::default());
    let adapters = AdapterRegistry::new();
    adapters
        .register_chat(Arc::new(CapFake { fail: false }))
        .await;
    let gw = Gateway::new(
        config.clone(),
        adapters,
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone());
    let session_id = Uuid::new_v4();
    let mut req = chat_request();
    req.session_id = Some(session_id);
    req.credentials
        .insert("cap".to_string(), SENTINEL.to_string());
    let resp = gw.execute(&req).await.expect("serves on caller key");
    let a = resp.attribution.as_deref().expect("attribution");
    assert_eq!(
        a.credential_source,
        Some(crate::types::credential::CredentialSource::Caller)
    );
    let attribution_json = serde_json::to_string(a).expect("attribution json");
    assert!(!attribution_json.contains(SENTINEL), "{attribution_json}");
    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    let row_json = serde_json::to_string(&rows[0]).expect("row json");
    assert!(!row_json.contains(SENTINEL), "{row_json}");

    // Failed call: sentinel absent from the error's Display and Debug.
    let adapters = AdapterRegistry::new();
    adapters
        .register_chat(Arc::new(CapFake { fail: true }))
        .await;
    let gw = Gateway::new(
        config,
        adapters,
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    let mut req = chat_request();
    req.credentials
        .insert("cap".to_string(), SENTINEL.to_string());
    let err = gw.execute(&req).await.expect_err("fails");
    assert!(!err.to_string().contains(SENTINEL), "{err}");
    assert!(!format!("{err:?}").contains(SENTINEL), "{err:?}");
}

// ---------------------------------------------------------------------------
// gh#241 S7: exhaustion errors carry the failed call's attribution
// ---------------------------------------------------------------------------

fn err_fake(
    id: &'static str,
    make: fn(&str) -> GatewayError,
) -> Arc<dyn crate::adapters::capability::ChatModel> {
    struct ErrFake {
        id: &'static str,
        make: fn(&str) -> GatewayError,
    }
    impl crate::adapters::capability::Model for ErrFake {
        fn id(&self) -> &str {
            self.id
        }
    }
    #[async_trait::async_trait]
    impl crate::adapters::capability::ChatModel for ErrFake {
        async fn chat(
            &self,
            _cfg: &RouterConfig,
            _req: &crate::types::io::ChatRequest,
        ) -> Result<crate::types::io::ChatResponse, GatewayError> {
            Err((self.make)(self.id))
        }
    }
    Arc::new(ErrFake { id, make })
}

#[tokio::test]
async fn an_exhausted_call_returns_the_attribution_of_its_failed_row() {
    use crate::store::{GatewayStore, InMemoryStore};
    let store = Arc::new(InMemoryStore::default());
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone());
    gw.adapters
        .register_chat(err_fake("priced", |a| GatewayError::ProviderError {
            adapter: a.to_string(),
            message: "boom".into(),
            status: Some(500),
        }))
        .await;

    let session_id = Uuid::new_v4();
    let mut req = priced_chat_request();
    req.session_id = Some(session_id);
    let err = gw.execute(&req).await.expect_err("exhausted");
    assert!(
        matches!(err, GatewayError::AllAttemptsFailed { .. }),
        "got {err:?}"
    );
    let a = err.attribution().expect("failed row attribution");
    assert_eq!(a.cost_basis, crate::types::cost::CostBasis::Unbilled);
    assert!(a.cost.is_none());

    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, crate::store::CallStatus::Failed);
    assert_eq!(a.call_id, rows[0].id);
}

#[tokio::test]
async fn an_all_gated_exhaustion_after_attempts_keeps_its_attempts_and_attribution() {
    let rate_limited = |a: &str| GatewayError::RateLimit {
        adapter: a.to_string(),
        retry_after_ms: Some(60_000),
    };
    let bad1 = ModelConfig {
        id: "bad1".to_string(),
        api_model_id: None,
        provider: "bad1".to_string(),
        family: None,
        capabilities: vec![Capability::TextChat],
        context_window: 4096,
        max_output_tokens: 1024,
        pricing: None,
        catalog: None,
        supports_structured_output: true,
        supports_tool_calling: true,
        supports_vision: true,
    };
    let bad2 = ModelConfig {
        id: "bad2".to_string(),
        provider: "bad2".to_string(),
        ..bad1.clone()
    };
    let gw = chain_gateway_with(
        vec![bad1, bad2],
        vec!["bad1", "bad2"],
        vec![
            chain_entry("bad1", "bad1", 1),
            chain_entry("bad2", "bad2", 2),
        ],
    );
    gw.adapters
        .register_chat(err_fake("bad1", rate_limited))
        .await;
    gw.adapters
        .register_chat(err_fake("bad2", rate_limited))
        .await;

    let err = gw.execute(&chain_request()).await.expect_err("all gated");
    match &err {
        GatewayError::AllGated {
            attempts_detail,
            attribution,
            ..
        } => {
            assert_eq!(attempts_detail.len(), 2, "both attempts kept");
            let a = attribution.as_deref().expect("attribution attached");
            assert_eq!(a.model, "bad2", "the last attempted candidate");
        }
        other => panic!("expected AllGated, got {other:?}"),
    }
    assert!(err.attribution().is_some());
}

#[tokio::test]
async fn a_walk_that_finds_no_adapter_is_attributed_as_unbilled() {
    use crate::store::{GatewayStore, InMemoryStore};
    let store = Arc::new(InMemoryStore::default());
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone());
    // No adapter registered at all.

    let session_id = Uuid::new_v4();
    let mut req = priced_chat_request();
    req.session_id = Some(session_id);
    let err = gw.execute(&req).await.expect_err("no adapter");
    let a = err.attribution().expect("attributed despite no adapter");
    assert_eq!(a.cost_basis, crate::types::cost::CostBasis::Unbilled);

    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1, "a failed row exists");
    assert_eq!(a.call_id, rows[0].id);
}

#[tokio::test]
async fn an_error_raised_before_any_attempt_has_no_attribution() {
    use crate::store::{GatewayStore, InMemoryStore};
    // NoCandidates: nothing configured can serve the request.
    let store = Arc::new(InMemoryStore::default());
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone());
    gw.adapters.register_chat(Arc::new(UsageAdapter)).await;
    let session_id = Uuid::new_v4();
    let mut req = priced_chat_request();
    req.model = Some("ghost".to_string());
    req.session_id = Some(session_id);
    let err = gw.execute(&req).await.expect_err("no candidates");
    assert!(
        matches!(err, GatewayError::NoCandidates { .. }),
        "got {err:?}"
    );
    assert!(err.attribution().is_none());
    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert!(rows.is_empty(), "no row before any attempt");

    // QuotaExceeded: refused pre-flight by the store.
    let store = Arc::new(InMemoryStore::default());
    let constraints = ConstraintsConfig {
        tiers: HashMap::from([(
            "free".to_string(),
            TierConstraints {
                quota: requests_per_day(1),
                per_capability: HashMap::new(),
            },
        )]),
        default: None,
        require_auth: false,
    };
    let gw = constrained_gateway(constraints, store.clone());
    register_noop(&gw).await;
    let subject = Uuid::new_v4();
    let req = authed(subject, Some("free"));
    gw.execute(&req).await.unwrap();
    let err = gw.execute(&req).await.expect_err("over quota");
    assert!(
        matches!(err, GatewayError::QuotaExceeded { .. }),
        "got {err:?}"
    );
    assert!(err.attribution().is_none());
}

#[tokio::test]
async fn a_call_that_times_out_is_presumed_and_charged() {
    use crate::store::{GatewayStore, InMemoryStore};
    let mut config = test_config_with_failing_and_noop();
    config
        .models
        .get_mut("fail-model")
        .expect("fail model")
        .pricing = Some(ModelPricing {
        cache_write_per_1k: None,
        input_per_1k: 0.001,
        output_per_1k: 0.002,
        per_request: None,
        cached_input_per_1k: None,
    });
    let store = Arc::new(InMemoryStore::default());
    let gw = Gateway::new(
        config.clone(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone());
    gw.adapters.register_chat(Arc::new(SlowAdapter)).await;

    let session_id = Uuid::new_v4();
    let mut req = chat_request();
    req.chain = Some("chat_chain".to_string());
    req.allow_fallback = false;
    req.timeout_ms = Some(50);
    req.session_id = Some(session_id);
    let err = gw.execute(&req).await.expect_err("times out");
    let a = err.attribution().expect("presumed attribution");
    assert_eq!(a.cost_basis, crate::types::cost::CostBasis::Presumed);
    assert!(a.cost.is_none(), "no usage was reported");

    let candidate = crate::selection::SelectedModel {
        model: "fail-model".to_string(),
        router: "failing".to_string(),
        router_config: config.routers["failing"].clone(),
        model_config: config.models["fail-model"].clone(),
        api_model_id: "fail-model".to_string(),
        priority: 1,
        cost_estimate: None,
        plane: Default::default(),
    };
    let presumption = super::util::hold_usd(
        &candidate,
        super::util::estimate_input_tokens_pessimistic(&req.payload),
        None,
    )
    .expect("priced candidate has a presumption");
    assert_eq!(
        a.charged_usd_micros,
        crate::types::cost::usd_to_micros_ceil(presumption)
    );

    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].charged_micros(), a.charged_usd_micros);
}

// ---------------------------------------------------------------------------
// gh#241 S8: StreamEvent::Done carries attribution
// ---------------------------------------------------------------------------

struct StreamUsageFake {
    usage: Option<TokenUsage>,
}

impl crate::adapters::capability::Model for StreamUsageFake {
    fn id(&self) -> &str {
        "priced"
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for StreamUsageFake {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        Ok(crate::types::io::ChatResponse::default())
    }

    async fn chat_stream(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<Item = Result<crate::types::request::StreamChunk, GatewayError>>
                    + Send,
            >,
        >,
        GatewayError,
    > {
        let usage = self.usage.clone();
        let chunks = vec![
            Ok(crate::types::request::StreamChunk {
                content: "hello".to_string(),
                finish_reason: None,
                usage: None,
                tool_calls: Vec::new(),
            }),
            Ok(crate::types::request::StreamChunk {
                content: String::new(),
                finish_reason: Some("stop".to_string()),
                usage,
                tool_calls: Vec::new(),
            }),
        ];
        Ok(Box::pin(futures::stream::iter(chunks)))
    }
}

fn done_attribution(events: &[StreamEvent]) -> Box<crate::types::cost::Attribution> {
    match events.last() {
        Some(StreamEvent::Done { attribution, .. }) => attribution.clone(),
        other => panic!("expected Done, got {other:?}"),
    }
}

async fn priced_stream_gateway(
    pricing: Option<ModelPricing>,
    usage: Option<TokenUsage>,
    with_store: bool,
) -> (Gateway, Option<Arc<InMemoryStore>>) {
    let mut config = priced_gateway_config();
    if pricing.is_some() {
        config
            .models
            .get_mut("priced")
            .expect("priced model")
            .pricing = pricing;
    } else {
        config
            .models
            .get_mut("priced")
            .expect("priced model")
            .pricing = None;
    }
    let gw = Gateway::new(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    gw.adapters
        .register_chat(Arc::new(StreamUsageFake { usage }))
        .await;
    if with_store {
        let store = Arc::new(InMemoryStore::default());
        let store2 = store.clone();
        (gw.with_store(store), Some(store2))
    } else {
        (gw, None)
    }
}

#[tokio::test]
async fn a_finished_stream_carries_the_same_attribution_as_its_row() {
    use crate::store::GatewayStore;
    let usage = TokenUsage {
        input_tokens: 1000,
        output_tokens: 500,
        total_tokens: 1500,
        ..TokenUsage::default()
    };
    let (gw, store) = priced_stream_gateway(
        priced_gateway_config().models["priced"].pricing.clone(),
        Some(usage),
        true,
    )
    .await;
    let store = store.expect("store");
    let session_id = Uuid::new_v4();
    let mut req = priced_chat_request();
    req.session_id = Some(session_id);
    let events = collect_stream(&gw, &req).await;
    let a = done_attribution(&events);
    assert_eq!(a.cost_basis, crate::types::cost::CostBasis::Priced);
    let cost = a.cost.as_ref().expect("priced");
    assert!(
        (cost.total_cost - 0.0028).abs() < 1e-12,
        "{}",
        cost.total_cost
    );

    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(a.call_id, row.id);
    assert_eq!(row.cost_basis, Some(crate::types::cost::CostBasis::Priced));
    assert_eq!(row.cost_usd, cost.total_cost);
    assert_eq!(row.charged_usd_micros, Some(a.charged_usd_micros));
    assert_eq!(row.input_tokens, Some(1000));
}

#[tokio::test]
async fn a_stream_without_reported_usage_is_unmetered_not_free() {
    use crate::store::GatewayStore;
    let (gw, store) = priced_stream_gateway(
        priced_gateway_config().models["priced"].pricing.clone(),
        None,
        true,
    )
    .await;
    let store = store.expect("store");
    let session_id = Uuid::new_v4();
    let mut req = priced_chat_request();
    req.session_id = Some(session_id);
    let events = collect_stream(&gw, &req).await;
    let a = done_attribution(&events);
    assert!(a.cost.is_none(), "unknown cost is never reported as zero");
    assert_eq!(a.cost_basis, crate::types::cost::CostBasis::Unmetered);
    assert!(a.usage.is_none());

    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].input_tokens, None);
    assert_eq!(rows[0].cost_usd, 0.0);
    assert_eq!(
        rows[0].cost_basis,
        Some(crate::types::cost::CostBasis::Unmetered)
    );
}

#[tokio::test]
async fn a_fee_priced_stream_without_usage_no_longer_costs_just_the_fee() {
    use crate::store::GatewayStore;
    let mut pricing = priced_gateway_config().models["priced"]
        .pricing
        .clone()
        .unwrap();
    pricing.per_request = Some(0.01);
    let (gw, store) = priced_stream_gateway(Some(pricing.clone()), None, true).await;
    let store = store.expect("store");
    let session_id = Uuid::new_v4();
    let mut req = priced_chat_request();
    req.session_id = Some(session_id);
    let events = collect_stream(&gw, &req).await;
    let a = done_attribution(&events);
    assert_eq!(a.cost_basis, crate::types::cost::CostBasis::Unmetered);

    let candidate = crate::selection::SelectedModel {
        model: "priced".to_string(),
        router: "priced".to_string(),
        router_config: priced_gateway_config().routers["priced"].clone(),
        model_config: {
            let mut m = priced_gateway_config().models["priced"].clone();
            m.pricing = Some(pricing);
            m
        },
        api_model_id: "priced".to_string(),
        priority: 1,
        cost_estimate: None,
        plane: Default::default(),
    };
    let presumption = super::util::hold_usd(
        &candidate,
        super::util::estimate_input_tokens_pessimistic(&req.payload),
        None,
    )
    .expect("priced candidate presumption");

    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].cost_usd, 0.0, "not just the fee");
    assert_eq!(
        rows[0].cost_basis,
        Some(crate::types::cost::CostBasis::Unmetered)
    );
    assert_eq!(
        rows[0].charged_micros(),
        crate::types::cost::usd_to_micros_ceil(presumption)
    );
    assert_eq!(a.charged_usd_micros, rows[0].charged_micros());
}

#[tokio::test]
async fn a_store_less_stream_still_attributes_the_call() {
    let (gw, _) = priced_stream_gateway(
        priced_gateway_config().models["priced"].pricing.clone(),
        Some(TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
            total_tokens: 15,
            ..TokenUsage::default()
        }),
        false,
    )
    .await;
    let first = done_attribution(&collect_stream(&gw, &priced_chat_request()).await);
    let second = done_attribution(&collect_stream(&gw, &priced_chat_request()).await);
    assert_ne!(first.call_id, Uuid::nil());
    assert_ne!(first.call_id, second.call_id);
}

// ---------------------------------------------------------------------------
// gh#241 S9: StreamEvent::Error carries attribution
// ---------------------------------------------------------------------------

struct DiesMidStreamFake;

impl crate::adapters::capability::Model for DiesMidStreamFake {
    fn id(&self) -> &str {
        "priced"
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for DiesMidStreamFake {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        Ok(crate::types::io::ChatResponse::default())
    }

    async fn chat_stream(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<Item = Result<crate::types::request::StreamChunk, GatewayError>>
                    + Send,
            >,
        >,
        GatewayError,
    > {
        let chunks: Vec<Result<crate::types::request::StreamChunk, GatewayError>> = vec![
            Ok(crate::types::request::StreamChunk {
                content: "partial".to_string(),
                finish_reason: None,
                usage: Some(TokenUsage {
                    input_tokens: 100,
                    output_tokens: 10,
                    total_tokens: 110,
                    ..TokenUsage::default()
                }),
                tool_calls: Vec::new(),
            }),
            Err(GatewayError::Timeout {
                adapter: "priced".to_string(),
                model: "priced".to_string(),
                duration_ms: 250,
            }),
        ];
        Ok(Box::pin(futures::stream::iter(chunks)))
    }
}

fn error_event_attribution(events: &[StreamEvent]) -> Option<Box<crate::types::cost::Attribution>> {
    match events.last() {
        Some(StreamEvent::Error { attribution, .. }) => attribution.clone(),
        other => panic!("expected Error, got {other:?}"),
    }
}

#[tokio::test]
async fn a_stream_that_dies_mid_stream_reports_its_attribution_and_presumed_charge() {
    use crate::store::GatewayStore;
    let (gw, store) = priced_stream_gateway(
        priced_gateway_config().models["priced"].pricing.clone(),
        None,
        true,
    )
    .await;
    // Swap the usage fake for the dying one (same adapter id).
    gw.adapters.register_chat(Arc::new(DiesMidStreamFake)).await;
    let store = store.expect("store");
    let session_id = Uuid::new_v4();
    let mut req = priced_chat_request();
    req.session_id = Some(session_id);
    let events = collect_stream(&gw, &req).await;
    let a = error_event_attribution(&events).expect("attribution on the Error");
    assert_eq!(a.cost_basis, crate::types::cost::CostBasis::Presumed);
    assert_eq!(a.usage.as_ref().map(|u| u.input_tokens), Some(100));
    let lower = a.cost.as_ref().expect("reported usage lower bound");
    assert!(
        (lower.total_cost - 0.00012).abs() < 1e-12,
        "{}",
        lower.total_cost
    );

    let candidate = crate::selection::SelectedModel {
        model: "priced".to_string(),
        router: "priced".to_string(),
        router_config: priced_gateway_config().routers["priced"].clone(),
        model_config: priced_gateway_config().models["priced"].clone(),
        api_model_id: "priced".to_string(),
        priority: 1,
        cost_estimate: None,
        plane: Default::default(),
    };
    let presumption = super::util::hold_usd(
        &candidate,
        super::util::estimate_input_tokens_pessimistic(&req.payload),
        None,
    )
    .expect("presumption");
    let expected = crate::types::cost::usd_to_micros_ceil(presumption)
        .max(crate::types::cost::usd_to_micros_ceil(lower.total_cost));
    assert_eq!(a.charged_usd_micros, expected);

    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(a.call_id, rows[0].id);
    assert_eq!(rows[0].charged_micros(), a.charged_usd_micros);
    assert_eq!(
        rows[0].cost_basis,
        Some(crate::types::cost::CostBasis::Presumed)
    );
}

#[tokio::test]
async fn a_stream_that_fails_at_setup_reports_a_failed_row_and_attribution() {
    use crate::store::GatewayStore;
    let (gw, store) = priced_stream_gateway(
        priced_gateway_config().models["priced"].pricing.clone(),
        None,
        true,
    )
    .await;
    gw.adapters
        .register_chat(err_fake("priced", |a| GatewayError::ProviderError {
            adapter: a.to_string(),
            message: "boom".into(),
            status: Some(500),
        }))
        .await;
    let store = store.expect("store");
    let session_id = Uuid::new_v4();
    let mut req = priced_chat_request();
    req.session_id = Some(session_id);
    let events = collect_stream(&gw, &req).await;
    let a = error_event_attribution(&events).expect("attribution on the Error");
    assert_eq!(a.cost_basis, crate::types::cost::CostBasis::Unbilled);
    assert!(a.cost.is_none());

    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, crate::store::CallStatus::Failed);
    assert_eq!(a.call_id, rows[0].id);
}

#[tokio::test]
async fn a_stream_rejected_by_a_gate_reports_no_attribution() {
    use crate::store::GatewayStore;
    let (gw, store) = priced_stream_gateway(
        priced_gateway_config().models["priced"].pricing.clone(),
        None,
        true,
    )
    .await;
    let store = store.expect("store");
    // Far beyond the 4096-token context window: gate-rejected at
    // selection, before any attempt or row.
    let session_id = Uuid::new_v4();
    let mut req = chat_request_of_length(200_000);
    req.model = Some("priced".to_string());
    req.router = Some("priced".to_string());
    req.session_id = Some(session_id);
    let err = match gw.execute_stream(&req).await {
        Ok(_) => panic!("gate rejected before any stream"),
        Err(e) => e,
    };
    assert!(err.attribution().is_none(), "got {err:?}");
    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert!(rows.is_empty(), "no row for a gate rejection");
}

#[tokio::test]
async fn a_stream_that_finds_no_candidate_reports_no_attribution() {
    let (gw, _) = priced_stream_gateway(
        priced_gateway_config().models["priced"].pricing.clone(),
        None,
        false,
    )
    .await;
    let mut req = priced_chat_request();
    req.model = Some("ghost".to_string());
    let err = match gw.execute_stream(&req).await {
        Ok(_) => panic!("no candidates"),
        Err(e) => e,
    };
    assert!(
        matches!(err, GatewayError::NoCandidates { .. }),
        "got {err:?}"
    );
    assert!(err.attribution().is_none());
}

// ---------------------------------------------------------------------------
// gh#239 S5: unary structured-output enforcement and accounting
// ---------------------------------------------------------------------------

struct ScriptedChatFake {
    id: &'static str,
    content: Option<String>,
    usage: Option<TokenUsage>,
    finish_reason: Option<crate::types::io::FinishReason>,
    tool_calls: Vec<crate::types::request::ToolCall>,
    degraded: bool,
    calls: Arc<std::sync::atomic::AtomicUsize>,
    seen: Arc<std::sync::Mutex<Option<crate::types::io::ChatRequest>>>,
}

impl ScriptedChatFake {
    fn new(id: &'static str, content: &str) -> Self {
        Self {
            id,
            content: Some(content.to_string()),
            usage: Some(TokenUsage {
                input_tokens: 1000,
                output_tokens: 500,
                total_tokens: 1500,
                ..TokenUsage::default()
            }),
            finish_reason: Some(crate::types::io::FinishReason::Stop),
            tool_calls: Vec::new(),
            degraded: false,
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            seen: Arc::new(std::sync::Mutex::new(None)),
        }
    }
    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl crate::adapters::capability::Model for ScriptedChatFake {
    fn id(&self) -> &str {
        self.id
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for ScriptedChatFake {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self.seen.lock().unwrap() = Some(req.clone());
        Ok(crate::types::io::ChatResponse {
            content: self.content.clone(),
            tool_calls: self.tool_calls.clone(),
            usage: self.usage.clone(),
            model: req.model.clone(),
            finish_reason: self.finish_reason,
            degraded: self.degraded,
        })
    }
}

fn verdict_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "required": ["verdict"],
        "properties": {
            "verdict": {"enum": ["pass", "fail"]},
            "confidence": {"type": "number"}
        }
    })
}

fn with_response_format(req: &mut InferenceRequest, rf: crate::types::request::ResponseFormat) {
    let Payload::Chat {
        response_format, ..
    } = &mut req.payload
    else {
        panic!("chat payload expected");
    };
    *response_format = Some(rf);
}

fn schema_request() -> InferenceRequest {
    let mut req = priced_chat_request();
    with_response_format(
        &mut req,
        crate::types::request::ResponseFormat::JsonSchema {
            name: "verdict".to_string(),
            schema: verdict_schema(),
            strict: false,
        },
    );
    req
}

async fn scripted_priced_gateway(fake: Arc<ScriptedChatFake>) -> Gateway {
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    gw.adapters.register_chat(fake).await;
    gw
}

fn rejection_of(err: &GatewayError) -> &crate::types::error::StructuredOutputRejection {
    match err {
        GatewayError::StructuredOutputInvalid(r) => r,
        other => panic!("expected StructuredOutputInvalid, got {other:?}"),
    }
}

#[tokio::test]
async fn a_conforming_structured_reply_is_returned_unchanged() {
    let fake = Arc::new(ScriptedChatFake::new(
        "priced",
        r#"{"verdict":"pass","confidence":0.9}"#,
    ));
    let gw = scripted_priced_gateway(fake.clone()).await;
    let resp = gw.execute(&schema_request()).await.expect("conforming");
    assert!(resp.success);
    assert_eq!(
        resp.content.as_deref(),
        Some(r#"{"verdict":"pass","confidence":0.9}"#)
    );
    assert_eq!(fake.calls(), 1);
    let seen = fake.seen.lock().unwrap().clone().expect("request seen");
    assert!(seen.response_format.is_some(), "schema reached the adapter");
}

#[tokio::test]
async fn a_non_json_reply_to_a_schema_request_is_a_typed_error_not_content() {
    let fake = Arc::new(ScriptedChatFake::new("priced", "hello there"));
    let gw = scripted_priced_gateway(fake).await;
    let err = gw.execute(&schema_request()).await.expect_err("typed");
    let r = rejection_of(&err);
    assert!(
        matches!(
            r.failure,
            crate::types::error::StructuredOutputFailure::NotJson { line: 1, .. }
        ),
        "got {:?}",
        r.failure
    );
}

#[tokio::test]
async fn a_schema_violating_reply_is_a_typed_error_naming_the_schema_paths() {
    let fake = Arc::new(ScriptedChatFake::new("priced", r#"{"verdict":"maybe"}"#));
    let gw = scripted_priced_gateway(fake).await;
    let err = gw.execute(&schema_request()).await.expect_err("typed");
    let r = rejection_of(&err);
    let crate::types::error::StructuredOutputFailure::SchemaMismatch { violations, total } =
        &r.failure
    else {
        panic!("expected SchemaMismatch, got {:?}", r.failure);
    };
    assert!(*total >= 1);
    assert!(
        violations
            .iter()
            .any(|v| v.schema_path.contains("verdict") && v.schema_path.contains("enum")),
        "violations: {violations:?}"
    );
    assert!(
        !err.to_string().contains('/'),
        "Display carries no pointer: {err}"
    );
}

#[tokio::test]
async fn a_truncated_structured_reply_reports_truncated_and_the_finish_reason() {
    let mut fake = ScriptedChatFake::new("priced", r#"{"verdict":"pa"#);
    fake.finish_reason = Some(crate::types::io::FinishReason::Length);
    let gw = scripted_priced_gateway(Arc::new(fake)).await;
    let err = gw.execute(&schema_request()).await.expect_err("typed");
    let r = rejection_of(&err);
    assert_eq!(
        r.failure,
        crate::types::error::StructuredOutputFailure::Truncated
    );
    assert_eq!(
        r.finish_reason,
        Some(crate::types::io::FinishReason::Length)
    );
}

#[tokio::test]
async fn a_request_without_response_format_is_not_validated() {
    let fake = Arc::new(ScriptedChatFake::new("priced", "hello there"));
    let gw = scripted_priced_gateway(fake).await;
    let resp = gw
        .execute(&priced_chat_request())
        .await
        .expect("unvalidated reply passes through");
    assert_eq!(resp.content.as_deref(), Some("hello there"));
}

fn priced_model_cfg(id: &str, pricing: Option<ModelPricing>, structured: bool) -> ModelConfig {
    ModelConfig {
        id: id.to_string(),
        api_model_id: None,
        provider: id.to_string(),
        family: None,
        capabilities: vec![Capability::TextChat],
        context_window: 4096,
        max_output_tokens: 1024,
        pricing,
        catalog: None,
        supports_structured_output: structured,
        supports_tool_calling: true,
        supports_vision: true,
    }
}

fn all_triggers_chain(
    models: Vec<ModelConfig>,
    routers: Vec<&str>,
    entries: Vec<ChainEntry>,
) -> Gateway {
    let mut config = priced_gateway_config();
    for r in routers {
        config.routers.insert(
            r.to_string(),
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
    }
    for m in models {
        config.models.insert(m.id.clone(), m);
    }
    config.chains.insert(
        "c".to_string(),
        FallbackChainConfig {
            id: "c".to_string(),
            capability: Capability::TextChat,
            models: entries,
            fallback_triggers: vec![
                FallbackTrigger::RateLimit,
                FallbackTrigger::Timeout,
                FallbackTrigger::ProviderError,
                FallbackTrigger::ModelUnavailable,
                FallbackTrigger::BudgetExceeded,
            ],
        },
    );
    Gateway::new(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
}

#[tokio::test]
async fn an_invalid_structured_reply_never_falls_back_even_with_every_trigger_listed() {
    let bad = Arc::new(ScriptedChatFake::new("bad", "not json"));
    let good = Arc::new(ScriptedChatFake::new("good", r#"{"verdict":"pass"}"#));
    let pricing = priced_gateway_config().models["priced"].pricing.clone();
    let gw = all_triggers_chain(
        vec![
            priced_model_cfg("bad", pricing.clone(), true),
            priced_model_cfg("good", pricing, true),
        ],
        vec!["bad", "good"],
        vec![chain_entry("bad", "bad", 1), chain_entry("good", "good", 2)],
    );
    gw.adapters.register_chat(bad.clone()).await;
    gw.adapters.register_chat(good.clone()).await;

    let mut req = chain_request();
    with_response_format(
        &mut req,
        crate::types::request::ResponseFormat::JsonSchema {
            name: "verdict".to_string(),
            schema: verdict_schema(),
            strict: false,
        },
    );
    let err = gw.execute(&req).await.expect_err("typed, no fall-back");
    let r = rejection_of(&err);
    assert_eq!(r.model, "bad");
    assert_eq!(bad.calls(), 1);
    assert_eq!(good.calls(), 0, "the next candidate is never called");
}

#[tokio::test]
async fn a_retry_that_ignores_the_rejected_model_is_served_by_the_next_candidate() {
    use crate::types::request::RoutingPreferences;
    let bad = Arc::new(ScriptedChatFake::new("bad", "not json"));
    let good = Arc::new(ScriptedChatFake::new("good", r#"{"verdict":"pass"}"#));
    let pricing = priced_gateway_config().models["priced"].pricing.clone();
    let gw = all_triggers_chain(
        vec![
            priced_model_cfg("bad", pricing.clone(), true),
            priced_model_cfg("good", pricing, true),
        ],
        vec!["bad", "good"],
        vec![chain_entry("bad", "bad", 1), chain_entry("good", "good", 2)],
    );
    gw.adapters.register_chat(bad.clone()).await;
    gw.adapters.register_chat(good.clone()).await;

    let mut req = chain_request();
    with_response_format(
        &mut req,
        crate::types::request::ResponseFormat::JsonSchema {
            name: "verdict".to_string(),
            schema: verdict_schema(),
            strict: false,
        },
    );
    let err = gw.execute(&req).await.expect_err("first call rejected");
    let rejected_model = rejection_of(&err).model.clone();

    let mut retry = req.clone();
    retry.routing = Some(RoutingPreferences {
        sort: None,
        only: None,
        ignore: Some(crate::types::request::CandidateSet {
            routers: Vec::new(),
            models: vec![rejected_model],
        }),
        order: None,
        ranking: None,
    });
    let resp = gw.execute(&retry).await.expect("retry served by next");
    assert_eq!(resp.model.as_deref(), Some("good"));
    assert_eq!(good.calls(), 1);
}

#[tokio::test]
async fn a_structured_request_falls_past_an_unsupporting_candidate_and_names_the_model_that_answered()
 {
    let unsupported = err_fake("bad", |a| GatewayError::Unsupported {
        adapter: a.to_string(),
        what: "response_format".to_string(),
    });
    let good = Arc::new(ScriptedChatFake::new("good", r#"{"verdict":"pass"}"#));
    let pricing = priced_gateway_config().models["priced"].pricing.clone();
    let gw = all_triggers_chain(
        vec![
            priced_model_cfg("bad", pricing.clone(), true),
            priced_model_cfg("good", pricing, true),
        ],
        vec!["bad", "good"],
        vec![chain_entry("bad", "bad", 1), chain_entry("good", "good", 2)],
    );
    gw.adapters.register_chat(unsupported).await;
    gw.adapters.register_chat(good).await;

    let mut req = chain_request();
    with_response_format(
        &mut req,
        crate::types::request::ResponseFormat::JsonSchema {
            name: "verdict".to_string(),
            schema: verdict_schema(),
            strict: false,
        },
    );
    let resp = gw.execute(&req).await.expect("second candidate serves");
    assert_eq!(resp.model.as_deref(), Some("good"));
    assert_eq!(resp.attempts.len(), 2);
    assert_eq!(
        resp.attempts[0].status,
        crate::types::trace::AttemptStatus::Failed
    );
}

#[tokio::test]
async fn a_chain_entry_flagged_without_structured_output_is_skipped_not_attempted() {
    let bad = Arc::new(ScriptedChatFake::new("bad", r#"{"verdict":"pass"}"#));
    let good = Arc::new(ScriptedChatFake::new("good", r#"{"verdict":"pass"}"#));
    let pricing = priced_gateway_config().models["priced"].pricing.clone();
    let gw = all_triggers_chain(
        vec![
            priced_model_cfg("bad", pricing.clone(), false),
            priced_model_cfg("good", pricing, true),
        ],
        vec!["bad", "good"],
        vec![chain_entry("bad", "bad", 1), chain_entry("good", "good", 2)],
    );
    gw.adapters.register_chat(bad.clone()).await;
    gw.adapters.register_chat(good).await;

    let mut req = chain_request();
    with_response_format(
        &mut req,
        crate::types::request::ResponseFormat::JsonSchema {
            name: "verdict".to_string(),
            schema: verdict_schema(),
            strict: false,
        },
    );
    let resp = gw.execute(&req).await.expect("served by good");
    assert_eq!(resp.model.as_deref(), Some("good"));
    assert_eq!(bad.calls(), 0, "flagged candidate never attempted");
}

#[tokio::test]
async fn an_invalid_structured_reply_is_recorded_with_the_tokens_and_cost_the_provider_billed() {
    use crate::store::GatewayStore;
    let store = Arc::new(InMemoryStore::default());
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone());
    gw.adapters
        .register_chat(Arc::new(ScriptedChatFake::new("priced", "not json")))
        .await;

    let session_id = Uuid::new_v4();
    let mut req = schema_request();
    req.session_id = Some(session_id);
    let err = gw.execute(&req).await.expect_err("rejected");
    let r = rejection_of(&err);

    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.status, crate::store::CallStatus::Failed);
    assert_eq!(row.input_tokens, Some(1000));
    assert_eq!(row.output_tokens, Some(500));
    assert!(row.cost_usd > 0.0, "cost_usd {}", row.cost_usd);
    assert_eq!(row.id, r.attribution.call_id);
    let error_type = row.error_type.as_deref().expect("error_type");
    assert!(
        error_type.starts_with("structured_output_invalid:"),
        "{error_type}"
    );

    let traces = store.get_traces_by_call(row.id).await.expect("traces");
    assert_eq!(traces.len(), 1);
    assert!(
        traces[0].trace.actual_cost.is_some(),
        "trace actual_cost present"
    );

    let billed = err.billed().expect("billed");
    assert_eq!(billed.adapter, row.adapter);
    assert_eq!(billed.model, row.model);
    assert_eq!(billed.usage.map(|u| u.input_tokens), row.input_tokens);
    assert_eq!(billed.cost.map(|c| c.total_cost), Some(row.cost_usd));
}

#[tokio::test]
async fn a_rejected_reply_commits_its_reservation_exactly_once_with_the_provider_actuals() {
    let store = Arc::new(RecordingStore::default());
    let constraints = ConstraintsConfig {
        require_auth: false,
        tiers: HashMap::from([(
            "free".to_string(),
            TierConstraints {
                quota: requests_per_day(2),
                per_capability: HashMap::new(),
            },
        )]),
        default: None,
    };
    let mut config = priced_gateway_config();
    config.constraints = constraints;
    let gw = Gateway::new(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone() as Arc<dyn crate::store::GatewayStore>);
    gw.adapters
        .register_chat(Arc::new(ScriptedChatFake::new("priced", "not json")))
        .await;

    let mut req = schema_request();
    req.session_id = Some(Uuid::new_v4());
    req.auth = Some(AuthContext {
        caller: None,
        subject_id: Uuid::new_v4(),
        tier: Some("free".to_string()),
    });
    let err = gw.execute(&req).await.expect_err("rejected");
    assert!(
        matches!(err, GatewayError::StructuredOutputInvalid(_)),
        "{err:?}"
    );

    let calls = store.quota_calls();
    let commits: Vec<&QuotaCall> = calls
        .iter()
        .filter(|c| matches!(c, QuotaCall::Commit { .. }))
        .collect();
    assert_eq!(commits.len(), 1, "committed exactly once: {calls:?}");
    let QuotaCall::Commit { actual, .. } = commits[0] else {
        unreachable!()
    };
    assert_eq!(actual.requests, 1);
    assert_eq!(actual.input_tokens, 1000);
    assert_eq!(actual.output_tokens, 500);
    // cost 1000@0.0008 + 500@0.004 = $0.0028 -> 2800 micros.
    assert_eq!(actual.cost_usd_micros, 2800);
    assert!(
        !calls.iter().any(|c| matches!(c, QuotaCall::Release { .. })),
        "never released: {calls:?}"
    );
}

#[tokio::test]
async fn a_rejected_reply_ends_its_hold_so_the_limit_counts_it() {
    use crate::store::GatewayStore;
    let store = Arc::new(InMemoryStore::default());
    let subject = Uuid::new_v4();
    let constraints = ConstraintsConfig {
        require_auth: false,
        tiers: HashMap::from([(
            "free".to_string(),
            TierConstraints {
                quota: requests_per_day(2),
                per_capability: HashMap::new(),
            },
        )]),
        default: None,
    };
    let mut config = priced_gateway_config();
    config.constraints = constraints;
    let gw = Gateway::new(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone());
    gw.adapters
        .register_chat(Arc::new(ScriptedChatFake::new("priced", "not json")))
        .await;

    let mk = |bad: bool| {
        let mut r = if bad {
            schema_request()
        } else {
            priced_chat_request()
        };
        r.session_id = Some(Uuid::new_v4());
        r.auth = Some(AuthContext {
            caller: None,
            subject_id: subject,
            tier: Some("free".to_string()),
        });
        r
    };
    gw.execute(&mk(true)).await.expect_err("rejected");
    // The hold ended as a commit, not a leak: one slot used, one left.
    gw.execute(&mk(false))
        .await
        .expect("second call within limit");
    let err = gw.execute(&mk(false)).await.expect_err("limit exhausted");
    assert!(
        matches!(err, GatewayError::QuotaExceeded { .. }),
        "got {err:?}"
    );
    let usage = store
        .get_usage_since(subject, chrono::Utc::now() - chrono::Duration::hours(1))
        .await
        .expect("usage");
    assert_eq!(usage.requests, 2);
}

#[tokio::test]
async fn a_rejection_carries_its_cost_with_no_store_attached() {
    let fake = Arc::new(ScriptedChatFake::new("priced", "not json"));
    let gw = scripted_priced_gateway(fake).await;
    let err = gw.execute(&schema_request()).await.expect_err("rejected");
    let r = rejection_of(&err);
    assert_eq!(
        r.attribution.cost_basis,
        crate::types::cost::CostBasis::Priced
    );
    assert!(r.attribution.cost.as_ref().unwrap().total_cost > 0.0);
    assert!(err.billed().unwrap().cost.is_some());
}

#[tokio::test]
async fn a_wildcard_error_handler_that_calls_billed_charges_a_rejected_reply() {
    use crate::store::GatewayStore;
    let store = Arc::new(InMemoryStore::default());
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone());
    gw.adapters
        .register_chat(Arc::new(ScriptedChatFake::new("priced", "not json")))
        .await;
    let session_id = Uuid::new_v4();
    let mut req = schema_request();
    req.session_id = Some(session_id);

    // The consumer shape: only Ok and Err arms; the wildcard charges billed().
    let charged: f64 = match gw.execute(&req).await {
        Ok(_) => 0.0,
        Err(e) => e
            .billed()
            .and_then(|b| b.cost)
            .map(|c| c.total_cost)
            .unwrap_or(0.0),
    };
    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(charged, rows[0].cost_usd);
    assert!(charged > 0.0);
}

#[tokio::test]
async fn an_invalid_structured_reply_counts_as_a_healthy_endpoint() {
    let mut gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    gw.adapters
        .register_chat(Arc::new(ScriptedChatFake::new("priced", "not json")))
        .await;
    let outcomes: RecordedOutcomes = Arc::new(std::sync::Mutex::new(Vec::new()));
    gw.recorders
        .push(Arc::new(OutcomeRecorder(outcomes.clone())));

    let _ = gw.execute(&schema_request()).await.expect_err("rejected");
    let outcomes = outcomes.lock().unwrap();
    assert_eq!(outcomes.len(), 1, "one outcome dispatched");
    assert_eq!(outcomes[0].0, crate::gates::AttemptPhase::Complete);
    assert!(outcomes[0].1, "the endpoint answered: success");
    assert_eq!(outcomes[0].2, Some(500));
}

#[tokio::test]
async fn an_invalid_schema_is_refused_before_any_provider_call() {
    let store = Arc::new(RecordingStore::default());
    let constraints = ConstraintsConfig {
        require_auth: false,
        tiers: HashMap::from([(
            "free".to_string(),
            TierConstraints {
                quota: requests_per_day(100),
                per_capability: HashMap::new(),
            },
        )]),
        default: None,
    };
    let mut config = priced_gateway_config();
    config.constraints = constraints;
    let gw = Gateway::new(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone() as Arc<dyn crate::store::GatewayStore>);
    let fake = Arc::new(ScriptedChatFake::new("priced", "{}"));
    gw.adapters.register_chat(fake.clone()).await;

    let mut req = priced_chat_request();
    req.session_id = Some(Uuid::new_v4());
    req.auth = Some(AuthContext {
        caller: None,
        subject_id: Uuid::new_v4(),
        tier: Some("free".to_string()),
    });
    with_response_format(
        &mut req,
        crate::types::request::ResponseFormat::JsonSchema {
            name: "bad".to_string(),
            schema: serde_json::json!({"type": 7}),
            strict: false,
        },
    );
    let err = gw.execute(&req).await.expect_err("invalid schema refused");
    assert!(
        matches!(err, GatewayError::InvalidRequest { .. }),
        "got {err:?}"
    );
    assert_eq!(fake.calls(), 0, "zero adapter calls");
    assert!(
        store.quota_calls().is_empty(),
        "zero reservations: {:?}",
        store.quota_calls()
    );
    assert!(store.calls_for("priced").is_empty(), "zero rows");
}

#[tokio::test]
async fn the_rejection_and_its_ledger_row_do_not_contain_the_reply_text() {
    use crate::store::GatewayStore;
    const SENTINEL: &str = "SENTINEL-reply-text";

    // Sentinel as a model-chosen PROPERTY NAME (additionalProperties).
    for (label, schema, content) in [
        (
            "property name",
            serde_json::json!({
                "type": "object",
                "additionalProperties": {"type": "integer"}
            }),
            format!(r#"{{"{SENTINEL}": "x"}}"#),
        ),
        (
            "instance value",
            serde_json::json!({
                "type": "object",
                "properties": {"a": {"enum": ["ok"]}}
            }),
            format!(r#"{{"a": "{SENTINEL}"}}"#),
        ),
    ] {
        let store = Arc::new(InMemoryStore::default());
        let gw = Gateway::new(
            priced_gateway_config(),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        )
        .with_store(store.clone());
        gw.adapters
            .register_chat(Arc::new(ScriptedChatFake::new("priced", &content)))
            .await;
        let session_id = Uuid::new_v4();
        let mut req = priced_chat_request();
        req.session_id = Some(session_id);
        with_response_format(
            &mut req,
            crate::types::request::ResponseFormat::JsonSchema {
                name: "t".to_string(),
                schema,
                strict: false,
            },
        );
        let err = gw.execute(&req).await.expect_err("rejected");
        let r = rejection_of(&err);
        assert!(!err.to_string().contains(SENTINEL), "{label}: Display");
        assert!(!format!("{err:?}").contains(SENTINEL), "{label}: Debug");
        assert!(
            !format!("{:?}", r.failure).contains(SENTINEL),
            "{label}: failure Debug"
        );
        let last = r.attempts_detail.last().expect("rejected attempt");
        assert!(
            !last.error.as_deref().unwrap_or("").contains(SENTINEL),
            "{label}: attempt error"
        );
        let rows = store
            .get_inference_calls_by_session(session_id)
            .await
            .expect("rows");
        assert_eq!(rows.len(), 1);
        assert!(
            !rows[0]
                .error_type
                .as_deref()
                .unwrap_or("")
                .contains(SENTINEL),
            "{label}: row error_type"
        );
        let row_json = serde_json::to_string(&rows[0]).expect("row JSON");
        assert!(!row_json.contains(SENTINEL), "{label}: row JSON");
    }
}

fn tool_call_turn_fake() -> ScriptedChatFake {
    let mut fake = ScriptedChatFake::new("priced", "");
    fake.content = None;
    fake.finish_reason = Some(crate::types::io::FinishReason::ToolCalls);
    fake.tool_calls = vec![crate::types::request::ToolCall {
        id: "call_1".to_string(),
        name: "ping".to_string(),
        arguments: "{}".to_string(),
    }];
    fake
}

fn ping_tool() -> crate::types::request::ToolDefinition {
    crate::types::request::ToolDefinition {
        name: "ping".to_string(),
        description: None,
        input_schema: serde_json::json!({"type": "object"}),
    }
}

#[tokio::test]
async fn a_tool_call_turn_with_declared_tools_is_not_validated() {
    let gw = scripted_priced_gateway(Arc::new(tool_call_turn_fake())).await;
    let mut req = schema_request();
    match &mut req.payload {
        Payload::Chat { tools, .. } => *tools = vec![ping_tool()],
        _ => unreachable!(),
    }
    let resp = gw.execute(&req).await.expect("tool turn passes");
    assert!(resp.success);
    assert_eq!(resp.tool_calls.len(), 1);
}

#[tokio::test]
async fn a_tool_call_reply_to_a_request_without_tools_is_validated() {
    let gw = scripted_priced_gateway(Arc::new(tool_call_turn_fake())).await;
    let err = gw
        .execute(&schema_request())
        .await
        .expect_err("typed Empty");
    let r = rejection_of(&err);
    assert_eq!(
        r.failure,
        crate::types::error::StructuredOutputFailure::Empty
    );
}

#[tokio::test]
async fn a_tool_call_reply_under_tool_choice_none_is_validated() {
    use crate::types::request::ToolChoice;
    let gw = scripted_priced_gateway(Arc::new(tool_call_turn_fake())).await;
    let mut req = schema_request();
    match &mut req.payload {
        Payload::Chat {
            tools, tool_choice, ..
        } => {
            *tools = vec![ping_tool()];
            *tool_choice = Some(ToolChoice::None);
        }
        _ => unreachable!(),
    }
    let err = gw.execute(&req).await.expect_err("typed Empty");
    let r = rejection_of(&err);
    assert_eq!(
        r.failure,
        crate::types::error::StructuredOutputFailure::Empty
    );
}

#[tokio::test]
async fn a_degraded_placeholder_reply_is_returned_as_before_and_never_reported_as_billed() {
    use crate::store::GatewayStore;
    let store = Arc::new(InMemoryStore::default());
    let gw = test_gateway().with_store(store.clone());
    register_noop(&gw).await;
    let mut req = chat_request();
    with_response_format(
        &mut req,
        crate::types::request::ResponseFormat::JsonSchema {
            name: "verdict".to_string(),
            schema: verdict_schema(),
            strict: false,
        },
    );
    let resp = gw.execute(&req).await.expect("degraded reply returned");
    assert!(!resp.success, "degraded placeholder as before");
    assert!(resp.attribution.is_some());
    let rows = store
        .get_inference_calls_by_session(req.session_id.unwrap_or_default())
        .await
        .expect("rows");
    assert!(
        rows.iter()
            .all(|r| r.status == crate::store::CallStatus::Success),
        "no rejection row: {rows:?}"
    );
}

// ---------------------------------------------------------------------------
// gh#239 S7: streaming hold, validate, release
// ---------------------------------------------------------------------------

struct ScriptedStreamer {
    id: &'static str,
    contents: Vec<String>,
    finish_token: Option<String>,
    usage: Option<TokenUsage>,
    tool_calls: Vec<crate::types::request::ToolCall>,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl ScriptedStreamer {
    fn new(id: &'static str, contents: &[&str]) -> Self {
        Self {
            id,
            contents: contents.iter().map(|c| c.to_string()).collect(),
            finish_token: Some("stop".to_string()),
            usage: Some(TokenUsage {
                input_tokens: 1000,
                output_tokens: 500,
                total_tokens: 1500,
                ..TokenUsage::default()
            }),
            tool_calls: Vec::new(),
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }
    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl crate::adapters::capability::Model for ScriptedStreamer {
    fn id(&self) -> &str {
        self.id
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for ScriptedStreamer {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        Ok(crate::types::io::ChatResponse::default())
    }

    async fn chat_stream(
        &self,
        _cfg: &RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<Item = Result<crate::types::request::StreamChunk, GatewayError>>
                    + Send,
            >,
        >,
        GatewayError,
    > {
        use crate::types::request::StreamChunk;
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut chunks: Vec<Result<StreamChunk, GatewayError>> = self
            .contents
            .iter()
            .map(|c| {
                Ok(StreamChunk {
                    content: c.clone(),
                    finish_reason: None,
                    usage: None,
                    tool_calls: Vec::new(),
                })
            })
            .collect();
        chunks.push(Ok(StreamChunk {
            content: String::new(),
            finish_reason: self.finish_token.clone(),
            usage: self.usage.clone(),
            tool_calls: self.tool_calls.clone(),
        }));
        Ok(Box::pin(futures::stream::iter(chunks)))
    }
}

fn chunk_contents(events: &[StreamEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::Chunk { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_streamed_structured_reply_that_validates_is_released_in_order_then_done() {
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    gw.adapters
        .register_chat(Arc::new(ScriptedStreamer::new(
            "priced",
            &[r#"{"verdict":"#, r#""pass"}"#],
        )))
        .await;
    let events = collect_stream(&gw, &schema_request()).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Done { .. })),
        "terminal is Done: {events:?}"
    );
    let held = chunk_contents(&events);

    // The same script without a contract streams identically.
    let plain = collect_stream(&gw, &priced_chat_request()).await;
    assert_eq!(held, chunk_contents(&plain));
    assert_eq!(held, vec![r#"{"verdict":"#, r#""pass"}"#]);
}

#[tokio::test]
async fn a_streamed_invalid_structured_reply_yields_no_content_chunks() {
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    gw.adapters
        .register_chat(Arc::new(ScriptedStreamer::new("priced", &["not ", "json"])))
        .await;
    let events = collect_stream(&gw, &schema_request()).await;
    assert!(
        chunk_contents(&events).is_empty(),
        "no content reaches the consumer: {events:?}"
    );
    let StreamEvent::Error {
        code, attribution, ..
    } = events.last().expect("terminal event")
    else {
        panic!("terminal is not Error: {events:?}");
    };
    assert_eq!(code, "structured_output_invalid");
    let attribution = attribution.as_ref().expect("attribution rides");
    assert_eq!(
        attribution.cost_basis,
        crate::types::cost::CostBasis::Priced
    );
    assert!(attribution.cost.as_ref().unwrap().total_cost > 0.0);
    assert_eq!(
        attribution.usage.as_ref().map(|u| u.input_tokens),
        Some(1000)
    );
    assert_eq!(
        attribution.usage.as_ref().map(|u| u.output_tokens),
        Some(500)
    );
}

#[tokio::test]
async fn a_streamed_rejection_terminal_carries_the_billed_tokens_and_cost() {
    use crate::store::GatewayStore;
    let store = Arc::new(InMemoryStore::default());
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone());
    gw.adapters
        .register_chat(Arc::new(ScriptedStreamer::new("priced", &["not json"])))
        .await;
    let session_id = Uuid::new_v4();
    let mut req = schema_request();
    req.session_id = Some(session_id);
    let events = collect_stream(&gw, &req).await;

    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, crate::store::CallStatus::Failed);
    let StreamEvent::Error { attribution, .. } = events.last().expect("terminal") else {
        panic!("terminal is not Error: {events:?}");
    };
    let attribution = attribution.as_ref().expect("attribution rides");
    assert_eq!(attribution.call_id, rows[0].id);
    assert_eq!(
        attribution.usage.as_ref().map(|u| u.input_tokens),
        rows[0].input_tokens
    );
    assert_eq!(
        attribution.cost.as_ref().map(|c| c.total_cost),
        Some(rows[0].cost_usd)
    );
    assert!(rows[0].cost_usd > 0.0);
}

#[tokio::test]
async fn a_streamed_rejection_carries_its_cost_with_no_store_attached() {
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    gw.adapters
        .register_chat(Arc::new(ScriptedStreamer::new("priced", &["not json"])))
        .await;
    let events = collect_stream(&gw, &schema_request()).await;
    let StreamEvent::Error {
        code, attribution, ..
    } = events.last().expect("terminal")
    else {
        panic!("terminal is not Error: {events:?}");
    };
    assert_eq!(code, "structured_output_invalid");
    let attribution = attribution.as_ref().expect("attribution rides");
    assert!(attribution.cost.as_ref().unwrap().total_cost > 0.0);
    assert_eq!(
        attribution.usage.as_ref().map(|u| u.output_tokens),
        Some(500)
    );
}

#[tokio::test]
async fn a_streamed_rejection_commits_its_reservation_exactly_once() {
    let store = Arc::new(RecordingStore::default());
    let constraints = ConstraintsConfig {
        require_auth: false,
        tiers: HashMap::from([(
            "free".to_string(),
            TierConstraints {
                quota: requests_per_day(2),
                per_capability: HashMap::new(),
            },
        )]),
        default: None,
    };
    let mut config = priced_gateway_config();
    config.constraints = constraints;
    let gw = Gateway::new(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone() as Arc<dyn crate::store::GatewayStore>);
    gw.adapters
        .register_chat(Arc::new(ScriptedStreamer::new("priced", &["not json"])))
        .await;

    let mut req = schema_request();
    req.session_id = Some(Uuid::new_v4());
    req.auth = Some(AuthContext {
        caller: None,
        subject_id: Uuid::new_v4(),
        tier: Some("free".to_string()),
    });
    let events = collect_stream(&gw, &req).await;
    assert!(matches!(
        events.last(),
        Some(StreamEvent::Error { code, .. }) if code == "structured_output_invalid"
    ));

    let calls = store.quota_calls();
    let commits: Vec<&QuotaCall> = calls
        .iter()
        .filter(|c| matches!(c, QuotaCall::Commit { .. }))
        .collect();
    assert_eq!(commits.len(), 1, "committed exactly once: {calls:?}");
    let QuotaCall::Commit { actual, .. } = commits[0] else {
        unreachable!()
    };
    assert_eq!(actual.requests, 1);
    assert_eq!(actual.input_tokens, 1000);
    assert_eq!(actual.output_tokens, 500);
    assert_eq!(actual.cost_usd_micros, 2800);
    assert!(
        !calls.iter().any(|c| matches!(c, QuotaCall::Release { .. })),
        "never released: {calls:?}"
    );
}

#[tokio::test]
async fn a_streamed_invalid_structured_reply_does_not_switch_provider() {
    let bad = Arc::new(ScriptedStreamer::new("bad", &["not ", "json"]));
    let good = Arc::new(ScriptedStreamer::new("good", &[r#"{"verdict":"pass"}"#]));
    let pricing = priced_gateway_config().models["priced"].pricing.clone();
    let gw = all_triggers_chain(
        vec![
            priced_model_cfg("bad", pricing.clone(), true),
            priced_model_cfg("good", pricing, true),
        ],
        vec!["bad", "good"],
        vec![chain_entry("bad", "bad", 1), chain_entry("good", "good", 2)],
    );
    gw.adapters.register_chat(bad.clone()).await;
    gw.adapters.register_chat(good.clone()).await;

    let mut req = chain_request();
    with_response_format(
        &mut req,
        crate::types::request::ResponseFormat::JsonSchema {
            name: "verdict".to_string(),
            schema: verdict_schema(),
            strict: false,
        },
    );
    let events = collect_stream(&gw, &req).await;
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, StreamEvent::ProviderSwitch { .. })),
        "no ProviderSwitch: {events:?}"
    );
    assert_eq!(bad.calls(), 1);
    assert_eq!(good.calls(), 0, "the next candidate is never streamed");
    assert!(matches!(
        events.last(),
        Some(StreamEvent::Error { code, .. }) if code == "structured_output_invalid"
    ));
}

#[tokio::test]
async fn an_invalid_schema_is_refused_before_a_stream_opens() {
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    let streamer = Arc::new(ScriptedStreamer::new("priced", &["{}"]));
    gw.adapters.register_chat(streamer.clone()).await;

    let mut req = priced_chat_request();
    with_response_format(
        &mut req,
        crate::types::request::ResponseFormat::JsonSchema {
            name: "bad".to_string(),
            schema: serde_json::json!({"type": 7}),
            strict: false,
        },
    );
    let err = match gw.execute_stream(&req).await {
        Ok(_) => panic!("invalid schema refused before a stream exists"),
        Err(e) => e,
    };
    assert!(
        matches!(err, GatewayError::InvalidRequest { .. }),
        "got {err:?}"
    );
    assert_eq!(streamer.calls(), 0, "zero adapter calls");
}

#[tokio::test]
async fn a_streamed_tool_call_turn_with_declared_tools_is_released_unvalidated() {
    let mut streamer = ScriptedStreamer::new("priced", &[]);
    streamer.finish_token = Some("tool_calls".to_string());
    streamer.tool_calls = vec![crate::types::request::ToolCall {
        id: "call_1".to_string(),
        name: "ping".to_string(),
        arguments: "{}".to_string(),
    }];
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    gw.adapters.register_chat(Arc::new(streamer)).await;

    let mut req = schema_request();
    match &mut req.payload {
        Payload::Chat { tools, .. } => *tools = vec![ping_tool()],
        _ => unreachable!(),
    }
    let events = collect_stream(&gw, &req).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Done { .. })),
        "tool turn released then Done: {events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            StreamEvent::Chunk { tool_calls, .. } if !tool_calls.is_empty()
        )),
        "the tool-call chunk is released: {events:?}"
    );
}

#[tokio::test]
async fn stream_validation_reads_the_unredacted_text_and_releases_the_redacted_text() {
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_stream_redactor(Arc::new(MarkerRedactor));
    gw.adapters
        .register_chat(Arc::new(ScriptedStreamer::new(
            "priced",
            &[r#"{"world":true}"#],
        )))
        .await;

    let mut req = priced_chat_request();
    with_response_format(
        &mut req,
        crate::types::request::ResponseFormat::JsonSchema {
            name: "t".to_string(),
            schema: serde_json::json!({
                "type": "object",
                "required": ["world"],
                "properties": {"world": {"type": "boolean"}}
            }),
            strict: false,
        },
    );
    let events = collect_stream(&gw, &req).await;
    // Validation read the PRE-redaction text (`world` present → valid);
    // the released chunk carries the redacted form.
    assert!(
        matches!(events.last(), Some(StreamEvent::Done { .. })),
        "validated against unredacted text: {events:?}"
    );
    let contents = chunk_contents(&events);
    assert_eq!(contents, vec![r#"{"[REDACTED]":true}"#]);
}

#[tokio::test]
async fn a_mid_stream_fault_on_a_held_stream_releases_nothing() {
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    gw.adapters
        .register_chat(Arc::new(FakeStreamMidFailer {
            id: "priced".to_string(),
        }))
        .await;
    let events = collect_stream(&gw, &schema_request()).await;
    assert!(
        chunk_contents(&events).is_empty(),
        "held chunks are dropped on a mid-stream fault: {events:?}"
    );
    let StreamEvent::Error { code, .. } = events.last().expect("terminal") else {
        panic!("terminal is not Error: {events:?}");
    };
    assert_ne!(
        code, "structured_output_invalid",
        "the fault surfaces as itself, not as a rejection"
    );
}

#[tokio::test]
async fn a_streamed_rejection_message_does_not_contain_the_reply_text() {
    use crate::store::GatewayStore;
    const SENTINEL: &str = "SENTINEL-reply-text";
    let store = Arc::new(InMemoryStore::default());
    let gw = Gateway::new(
        priced_gateway_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone());
    let content = format!(r#"{{"{SENTINEL}": "x"}}"#);
    gw.adapters
        .register_chat(Arc::new(ScriptedStreamer::new("priced", &[&content])))
        .await;

    let session_id = Uuid::new_v4();
    let mut req = priced_chat_request();
    req.session_id = Some(session_id);
    with_response_format(
        &mut req,
        crate::types::request::ResponseFormat::JsonSchema {
            name: "t".to_string(),
            schema: serde_json::json!({
                "type": "object",
                "additionalProperties": {"type": "integer"}
            }),
            strict: false,
        },
    );
    let events = collect_stream(&gw, &req).await;
    let StreamEvent::Error { message, .. } = events.last().expect("terminal") else {
        panic!("terminal is not Error: {events:?}");
    };
    assert!(
        !message.contains(SENTINEL),
        "terminal message is content-free: {message}"
    );
    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    assert!(
        !rows[0]
            .error_type
            .as_deref()
            .unwrap_or("")
            .contains(SENTINEL),
        "row error_type is content-free: {:?}",
        rows[0].error_type
    );
}

// ---------------------------------------------------------------------------
// gh#239 S10: panel billed total, schema-once, addressed consensus refusals
// ---------------------------------------------------------------------------

fn two_chain_panel_config() -> GatewayConfig {
    use crate::types::config::{FallbackChainConfig, PanelConfig, PanelSlot};
    let pricing = priced_gateway_config().models["priced"].pricing.clone();
    let mut bad = priced_model_cfg("bad", pricing.clone(), true);
    bad.family = Some("badfam".to_string());
    bad.provider = "bad".to_string();
    let mut good = priced_model_cfg("good", pricing, true);
    good.family = Some("goodfam".to_string());
    good.provider = "good".to_string();
    let mut config = priced_gateway_config();
    for r in ["bad", "good"] {
        config.routers.insert(
            r.to_string(),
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
    }
    config.models.insert("bad".to_string(), bad);
    config.models.insert("good".to_string(), good);
    for (cid, m) in [("cb", "bad"), ("cg", "good")] {
        config.chains.insert(
            cid.to_string(),
            FallbackChainConfig {
                id: cid.to_string(),
                capability: Capability::TextChat,
                models: vec![chain_entry(m, m, 1)],
                fallback_triggers: vec![],
            },
        );
    }
    config.panels.insert(
        "p".to_string(),
        PanelConfig {
            id: "p".to_string(),
            capability: Capability::TextChat,
            distinct_by: crate::types::config::DistinctBy::Family,
            strict: false,
            slots: vec![
                PanelSlot {
                    chain: "cb".to_string(),
                    label: None,
                    system_prompt: None,
                },
                PanelSlot {
                    chain: "cg".to_string(),
                    label: None,
                    system_prompt: None,
                },
            ],
        },
    );
    config
}

#[tokio::test]
async fn a_panel_total_cost_includes_a_slot_that_was_billed_and_rejected() {
    use crate::store::GatewayStore;
    let store = Arc::new(InMemoryStore::default());
    let gw = Gateway::new(
        two_chain_panel_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    )
    .with_store(store.clone());
    gw.adapters
        .register_chat(Arc::new(ScriptedChatFake::new("bad", "not json")))
        .await;
    gw.adapters
        .register_chat(Arc::new(ScriptedChatFake::new(
            "good",
            r#"{"verdict":"pass"}"#,
        )))
        .await;

    let session_id = Uuid::new_v4();
    let mut req = schema_request();
    req.session_id = Some(session_id);
    req.model = None;
    req.router = None;
    let panel = gw
        .config
        .read()
        .await
        .panels
        .get("p")
        .cloned()
        .expect("panel p");
    let resp = gw.execute_panel(&req, &panel).await.expect("panel runs");

    assert_eq!(resp.slots.len(), 2);
    assert!(
        matches!(
            &resp.slots[0].result,
            Err(GatewayError::StructuredOutputInvalid(_))
        ),
        "slot 0 rejected: {:?}",
        resp.slots[0].result
    );
    assert!(resp.slots[1].result.is_ok(), "slot 1 served");

    let rows = store
        .get_inference_calls_by_session(session_id)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 2);
    let billed_total: f64 = rows.iter().map(|r| r.cost_usd).sum();
    assert!(billed_total > 0.0);
    assert!(
        (resp.total_cost.total_cost - billed_total).abs() < 1e-12,
        "panel total {} equals billed rows {}",
        resp.total_cost.total_cost,
        billed_total
    );
}

#[tokio::test]
async fn a_panel_with_an_invalid_schema_fails_once_before_any_slot_runs() {
    let gw = Gateway::new(
        two_chain_panel_config(),
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    let bad = Arc::new(ScriptedChatFake::new("bad", "{}"));
    let good = Arc::new(ScriptedChatFake::new("good", "{}"));
    gw.adapters.register_chat(bad.clone()).await;
    gw.adapters.register_chat(good.clone()).await;

    let mut req = priced_chat_request();
    req.model = None;
    req.router = None;
    with_response_format(
        &mut req,
        crate::types::request::ResponseFormat::JsonSchema {
            name: "bad".to_string(),
            schema: serde_json::json!({"type": 7}),
            strict: false,
        },
    );
    let panel = gw
        .config
        .read()
        .await
        .panels
        .get("p")
        .cloned()
        .expect("panel p");
    let err = gw
        .execute_panel(&req, &panel)
        .await
        .expect_err("invalid schema fails the panel once");
    assert!(
        matches!(err, GatewayError::InvalidRequest { .. }),
        "got {err:?}"
    );
    assert_eq!(bad.calls(), 0, "zero adapter calls");
    assert_eq!(good.calls(), 0, "zero adapter calls");
}

fn addressed_consensus_gateway() -> (Gateway, Arc<ScriptedChatFake>) {
    use crate::types::config::{
        ConsensusConfig, DistinctBy, FallbackChainConfig, PanelConfig, PanelSlot, RoleSpec,
    };
    let mut model = priced_model_cfg("m1", None, true);
    model.provider = "noop".to_string();
    model.family = Some("fam".to_string());
    let mut config = priced_gateway_config();
    config.routers.insert(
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
    config.models.insert("m1".to_string(), model);
    config.chains.insert(
        "c".to_string(),
        FallbackChainConfig {
            id: "c".to_string(),
            capability: Capability::TextChat,
            models: vec![chain_entry("m1", "noop", 1)],
            fallback_triggers: vec![],
        },
    );
    config.consensus.insert(
        "cons".to_string(),
        ConsensusConfig {
            id: "cons".to_string(),
            capability: Capability::TextChat,
            panel: PanelConfig {
                id: "debate".to_string(),
                capability: Capability::TextChat,
                distinct_by: DistinctBy::None,
                strict: false,
                slots: vec![
                    PanelSlot {
                        chain: "c".to_string(),
                        label: None,
                        system_prompt: None,
                    },
                    PanelSlot {
                        chain: "c".to_string(),
                        label: None,
                        system_prompt: None,
                    },
                ],
            },
            synthesizer: RoleSpec {
                chain: "c".to_string(),
                system_prompt: None,
            },
            judge: None,
            judge_quorum: None,
        },
    );
    let fake = Arc::new(ScriptedChatFake::new("noop", "some text"));
    let gw = Gateway::new(
        config,
        AdapterRegistry::new(),
        CircuitBreakerManager::new(CircuitBreakerConfig::default()),
    );
    (gw, fake)
}

#[tokio::test]
async fn addressed_consensus_refuses_a_response_format_it_cannot_honour() {
    let (gw, fake) = addressed_consensus_gateway();
    gw.adapters.register_chat(fake.clone()).await;
    let mut req = chat_request();
    req.consensus = Some("cons".to_string());
    with_response_format(
        &mut req,
        crate::types::request::ResponseFormat::JsonSchema {
            name: "verdict".to_string(),
            schema: verdict_schema(),
            strict: false,
        },
    );
    let err = gw
        .execute_consensus_addressed(&req)
        .await
        .expect_err("refused");
    assert!(
        matches!(err, GatewayError::InvalidRequest { .. }),
        "got {err:?}"
    );
    assert_eq!(fake.calls(), 0, "zero adapter calls");
}

#[tokio::test]
async fn addressed_consensus_refuses_a_tool_choice_it_cannot_honour() {
    use crate::types::request::ToolChoice;
    let (gw, fake) = addressed_consensus_gateway();
    gw.adapters.register_chat(fake.clone()).await;
    let mut req = chat_request();
    req.consensus = Some("cons".to_string());
    match &mut req.payload {
        Payload::Chat { tool_choice, .. } => *tool_choice = Some(ToolChoice::Required),
        _ => unreachable!(),
    }
    let err = gw
        .execute_consensus_addressed(&req)
        .await
        .expect_err("refused");
    assert!(
        matches!(err, GatewayError::InvalidRequest { .. }),
        "got {err:?}"
    );
    assert_eq!(fake.calls(), 0, "zero adapter calls");
}
