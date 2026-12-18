# Quickstart

A minimal end-to-end chat call, then embeddings. Assumes `OPENAI_API_KEY` is set
in the environment.

## Dependencies

```toml
gateway = { package = "sensei-gateway", git = "https://github.com/sensei-hq/gateway", tag = "v0.17.0" }
tokio   = { version = "1", features = ["full"] }
```

## Chat

```rust
use std::sync::Arc;
use std::time::Duration;
use gateway::{Gateway, GatewayBuilder, Capability};
use gateway::adapters::AdapterRegistry;
use gateway::adapters::openai::OpenAIAdapter;
use gateway::circuit_breaker::{CircuitBreakerManager, CircuitBreakerConfig};
use gateway::types::config::{RouterConfig, ModelConfig};
use gateway::types::request::{InferenceRequest, Payload, Message, MessageRole};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. Config — one router (endpoint + credentials), one model.
    let config = GatewayBuilder::new()
        .add_router("openai", RouterConfig {
            adapter: None, // adapter kind (defaults to the router id)
            url: "https://api.openai.com/v1".into(),
            api_key_env: Some("OPENAI_API_KEY".into()), // resolved from env at call time
            api_key: None,                              // or inject a literal key here
            enabled: true,
            timeout_ms: Some(30_000),
            headers: Default::default(),
        })
        .add_model(ModelConfig {
            id: "gpt-4o".into(),
            api_model_id: Some("gpt-4o".into()),        // the id sent on the wire
            provider: "openai".into(),                  // must match a router key
            capabilities: vec![Capability::TextChat],
            context_window: 128_000,
            max_output_tokens: 4096,
            pricing: None,                              // unpriced ≠ free: set ModelPricing (even explicit zeros) to get cost figures; skipped under budgets/dollar caps otherwise
            family: None,                               // lineage for panel distinctness
            catalog: None,                              // free-tier terms + attribute tags
        })
        .build()
        .map_err(|errs| errs.join("; "))?;

    // 2. Adapters — register OpenAI under id "openai" (matches the router key).
    let adapters = AdapterRegistry::new();
    adapters.register(Arc::new(OpenAIAdapter::new()?)).await;

    // 3. Circuit breaker + 4. gateway.
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig {
        threshold: 5,
        timeout: Duration::from_secs(300),
        half_open_max_requests: 3,
    });
    let gateway = Gateway::new(config, adapters, cb);

    // Send a chat request. `model: Some(..)` pins the model directly.
    let req = InferenceRequest {
        capability: Capability::TextChat,
        model: Some("gpt-4o".into()),
        router: None,
        chain: None,
        payload: Payload::Chat {
            messages: vec![Message::text(MessageRole::User, "Say hello in one sentence.")],
            system: None,
            max_tokens: Some(64),
            temperature: Some(0.7),
            tools: Vec::new(),
        },
        budget: None,
        auth: None,
        panel: None,            // not a fan-out panel request
        consensus: None,        // not a consensus workflow request
        allow_fallback: true,   // walk the fallback chain on error
        credentials: Default::default(),
        credential_policy: Default::default(),
        routing: None,          // no per-request provider routing preferences
    };

    let resp = gateway.execute(&req).await?;
    println!("{}", resp.content.unwrap_or_default());
    Ok(())
}
```

## Embeddings

Register an embed-capable adapter (OpenAI covers both), add a model with
`Capability::TextEmbed`, then:

```rust
let req = InferenceRequest {
    capability: Capability::TextEmbed,
    model: Some("text-embedding-3-small".into()),
    router: None, chain: None,
    payload: Payload::Embed { texts: vec!["hello".into(), "world".into()] },
    budget: None, auth: None,
    panel: None, consensus: None,
    allow_fallback: true,
    credentials: Default::default(),
    credential_policy: Default::default(),
    routing: None,
};
let resp = gateway.execute(&req).await?;
let vectors: Vec<Vec<f32>> = resp.embeddings.unwrap_or_default();
```

## Reading the response

`InferenceResponse` has one known shape for every capability — read the field for
what you asked for:

| Capability | Field |
|---|---|
| `TextChat` / `TextComplete` | `content: Option<String>`, `tool_calls: Vec<ToolCall>` |
| `TextEmbed` | `embeddings: Option<Vec<Vec<f32>>>` |
| `AudioTranscribe` | `transcription: Option<String>` |
| `AudioGenerate` | `audio: Option<Vec<u8>>` |
| `ImageGenerate` | `images: Option<Vec<ImageResult>>` |
| `VideoGenerate` | `videos: Option<Vec<VideoResult>>` |
| `Decision` | `decisions: Option<DecisionAnswers>` — keyed by question name, in request order |

For `Decision`, `confidence` is how concentrated the probabilities are, **not** whether
the answer is correct (uncalibrated — never show it as accuracy or gate on it as such);
`noul` is a probability of true, not a bool; `score` is a probability-weighted mean of
zero-based level indices (`0..=levels-1`), not normalized. See
[recipes § decision](recipes.md#ask-a-decision-system-one).

Always present: `success: bool`, `model: Option<String>`, `usage: Option<TokenUsage>`,
`estimated_cost` / `actual_cost`, `attempts: Vec<Attempt>` (the fallback trail).

## Errors

`execute` returns `Result<InferenceResponse, GatewayError>`. Common variants:
`NotConfigured`, `NoCandidates`, `InvalidRequest` (a structurally malformed decision
call, raised before selection — never retried or fallen back), `Authentication`, `RateLimit`, `Timeout`,
`ProviderError`, `InputRejected` (this candidate cannot serve the request's input while its endpoint is healthy — it always falls back, is never retried and never counts toward the breaker), `BudgetExceeded`, `QuotaExceeded`, `AllAttemptsFailed { attempts_detail }`
(carries every attempt's error). Prefer `Gateway::try_new(..)` over `new` to validate
config up front.

Quotas, per-caller caps and `require_auth` live in `constraints` (a governor over
`AuthContext` on the request) — see [recipes](recipes.md);
dollar limits need a store that holds reservations atomically
(`enforces_hard_caps`), checked by `gateway::store_conformance`.

Next: [configuration](configuration.md) for chains + pricing, [recipes](recipes.md)
for streaming/cost/quotas.
