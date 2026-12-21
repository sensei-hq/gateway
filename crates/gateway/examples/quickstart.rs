//! Quickstart example (gh#112): mirrors `docs/llms/quickstart.md` and
//! compiles against the public API only — no test doubles, no network.
//!
//! It registers the built-in `NoopAdapter` (the graceful-degradation
//! fallback) so the whole path — config → gateway → execute — runs offline.
//! Replace it with a real cloud or local adapter for live answers.
//!
//! Run: `cargo run -p sensei-gateway --example quickstart`

use std::collections::HashMap;
use std::sync::Arc;

use gateway::Gateway;
use gateway::adapters::AdapterRegistry;
use gateway::adapters::noop::NoopAdapter;
use gateway::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
use gateway::types::capability::Capability;
use gateway::types::config::{
    ChainEntry, FallbackChainConfig, GatewayConfig, ModelConfig, RouterConfig,
};
use gateway::types::request::{InferenceRequest, Message, MessageRole, Payload};

fn routers() -> HashMap<String, RouterConfig> {
    let mut routers = HashMap::new();
    routers.insert(
        "noop".to_string(),
        RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: "https://example.com".to_string(),
            api_key_env: None,
            api_key: None,
            bearer_token: None,
            enabled: true,
            timeout_ms: None,
            headers: HashMap::new(),
        },
    );
    routers
}

fn models() -> HashMap<String, ModelConfig> {
    let mut models = HashMap::new();
    models.insert(
        "noop".to_string(),
        ModelConfig {
            id: "noop".to_string(),
            api_model_id: None,
            provider: "noop".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: 8000,
            max_output_tokens: 1000,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );
    models
}

fn chains() -> HashMap<String, FallbackChainConfig> {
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
    chains
}

#[tokio::main]
async fn main() {
    let config = GatewayConfig {
        routers: routers(),
        models: models(),
        chains: chains(),
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    };
    let registry = AdapterRegistry::new();
    registry.register(Arc::new(NoopAdapter)).await;
    let breaker = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gateway = Gateway::new(config, registry, breaker);

    let request = InferenceRequest {
        capability: Capability::TextChat,
        model: None,
        router: None,
        chain: Some("chat_chain".to_string()),
        payload: Payload::Chat {
            messages: vec![Message::text(MessageRole::User, "hello")],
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

    let response = gateway.execute(&request).await;
    match response {
        Ok(r) => {
            // Noop returns `degraded: true` → `success: false` by design.
            println!("model={:?} success={}", r.model, r.success);
            println!("content={:?}", r.content);
        }
        Err(e) => {
            eprintln!("execute failed: {e}");
            std::process::exit(1);
        }
    }
}
