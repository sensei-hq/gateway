# Writing a custom adapter

Add a provider the crate doesn't ship. An adapter implements `Model` (its id) + the
capability trait(s) it supports + `RegisterInto` (how it lands in the registry).
It receives **typed** capability requests/responses; the gateway translates at the
boundary, so the public `execute()` facade never changes.

## Minimal chat adapter

```rust
use std::pin::Pin;
use std::sync::Arc;
use async_trait::async_trait;
use futures::Stream;
use gateway::adapters::{AdapterRegistry, RegisterInto, Model, ChatModel};
use gateway::types::config::RouterConfig;
use gateway::types::error::GatewayError;
use gateway::types::io::{ChatRequest, ChatResponse};
use gateway::types::request::StreamChunk;

pub struct MyAdapter { client: reqwest::Client }

impl Model for MyAdapter {
    fn id(&self) -> &str { "myprovider" }   // MUST equal the router key it's configured under
}

#[async_trait]
impl ChatModel for MyAdapter {
    async fn chat(&self, config: &RouterConfig, req: &ChatRequest)
        -> Result<ChatResponse, GatewayError>
    {
        // 1. Resolve creds/endpoint from `config` (config.url, and the key via
        //    gateway::adapters::base::resolve_api_key(config)).
        // 2. Translate `req` (model, messages, system, max_tokens, temperature, tools)
        //    into your provider's wire format and POST it.
        // 3. Map the provider response back into ChatResponse.
        Ok(ChatResponse {
            content: Some("…".into()),
            tool_calls: Vec::new(),
            usage: None,                    // Some(TokenUsage {..}) drives cost + quota
            model: req.model.clone(),
            degraded: false,                // true ⇒ response.success = false
        })
    }

    async fn chat_stream(&self, config: &RouterConfig, req: &ChatRequest)
        -> Result<Pin<Box<dyn Stream<Item = Result<StreamChunk, GatewayError>> + Send>>, GatewayError>
    {
        // Return a stream of StreamChunk { content, usage }. If you can't stream,
        // return GatewayError::Unsupported.
        todo!()
    }
}

#[async_trait]
impl RegisterInto for MyAdapter {
    async fn register_into(self: Arc<Self>, reg: &AdapterRegistry) {
        reg.register_chat(self).await;      // + register_embed(self.clone()) if you impl EmbedModel
    }
}
```

Register + use it exactly like a built-in:

```rust
adapters.register(Arc::new(MyAdapter { client: reqwest::Client::new() })).await;
// config must have a router keyed "myprovider" and a model whose provider = "myprovider"
```

## The capability traits

Implement only what your provider does; register into each:

| Trait | Method(s) | Request / Response |
|---|---|---|
| `ChatModel` | `chat`, `chat_stream` | `ChatRequest` / `ChatResponse` |
| `EmbedModel` | `embed` | `EmbedRequest` / `EmbedResponse` |
| `SttModel` | `transcribe` | `SttRequest` / `SttResponse` |
| `TtsModel` | `speak` | `TtsRequest` / `TtsResponse` |
| `ImageModel` | `generate_image` | `ImageRequest` / `ImageResponse` |
| `VideoModel` | `generate_video` | `VideoRequest` / `VideoResponse` |
| `DecisionModel` | `decide` (no streaming) | `DecisionRequest` / `DecisionResponse` |
| `RerankModel` | `rerank` (no streaming) | `RerankRequest` / `RerankResponse` |

A chat+embed adapter implements both and registers into both maps from its single
`register_into` — one `Arc`, two capabilities.

## Reporting usage and cost (gh#241)

The engine costs what you report; adapters never price:

- Return `usage: Some(TokenUsage { .. })` whenever the provider exposes counts,
  including `cached_read_tokens`, `cache_write_tokens` and `reasoning_tokens`
  when it reports them — each is priced at its own rate when the operator
  configured one (`cached_input_per_1k` / `cache_write_per_1k`), else at the
  input rate. Thinking tokens inside an output count are output-priced.
- `usage: None` on a **served** call is `Unmetered`: no cost is invented, and
  dollar caps charge the candidate's presumption instead of $0. On a stream,
  carry usage on the terminal chunk; a usage-less streamed success records
  `None` tokens (not zeros) — never fabricate counts you did not observe.
- A flat `per_request` fee needs no usage at all: the engine prices it as a
  flat cost (`Cost::flat`) for media/TTS/image-shaped responses.

A host of TypeSafe's System One API (`POST {base}/v1/systemone`) usually needs no new
adapter: `gateway::adapters::systemone::SystemOneAdapter::from_config_with_id("<router id>",
&cfg)` is a decision-only, bearer-auth adapter for any such host — give the router a
`url` (only `openrouter` and `typesafe` have a default). It sends decision images as
`data:<sniffed mime>;base64,…` (PNG / JPEG / WebP / GIF) (except under the id `laya`, which refuses images before
sending; a host that ignores images but is registered under another id still receives
them); a host that only accepts bare base64, as Ollama does, needs its own adapter.
A request your adapter cannot serve while the endpoint is healthy (an unsupported image, a
truncated answer) should return `GatewayError::InputRejected { adapter, message }`: the
engine falls back to the next candidate whatever `fallback_triggers` holds, never retries
it, and never records it in the circuit breaker.

## Reuse the OpenAI-compatible core

If your provider speaks the OpenAI wire format (many do), don't hand-roll it —
delegate to the shared `adapters::openai_compat` core, exactly like the built-in
`ollama` / `grok` / `together` / `huggingface` adapters:

```rust
async fn chat(&self, config: &RouterConfig, req: &ChatRequest) -> Result<ChatResponse, GatewayError> {
    openai_compat::chat(&self.client, base_url(config), "my-provider", config, req).await
}
```

That gives you chat + tools + multimodal + streaming + embeddings for free. Read
`crates/cloud-providers/src/huggingface.rs` as a ~100-line template.

## Rules

- `id()` is fixed and must match the router key — that's how the engine finds you.
- Don't bake in models/endpoints/versions; read them from `RouterConfig` (`url`,
  `headers`) and the request. There is no default model: a call with no `model` is
  `GatewayError::InvalidRequest`, so the caller must pin one.
- Fail fast: return `GatewayError::Authentication` before any network I/O when a
  required key is missing.
