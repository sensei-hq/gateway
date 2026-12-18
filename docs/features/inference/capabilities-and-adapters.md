---
title: Capabilities & Adapters
doctype: feature
module: inference
status: implemented
source: crates/kernel/src/adapters/capability.rs
---

# Capabilities & Adapters

> This page describes the capability-trait model shipped by the
> **adapter-capability-traits** refactor (now landed — the old single
> `InferenceAdapter` trait has been removed). See the design doc
> ([`docs/design/adapter-capability-traits.md`](../design/adapter-capability-traits.md)).

The gateway routes an `InferenceRequest` to whichever provider can serve its
`Capability`. The architecture replaces the former fat `InferenceAdapter`
trait — where `execute` matched on the payload and returned a runtime error for
unsupported kinds — with **one trait per capability**. An adapter implements only
the traits it supports, so a capability mismatch on the dispatch path is a
compile-time impossibility rather than a runtime `ProviderError`.

---

## The `Capability` enum

`crates/kernel/src/types/capability.rs` declares **12** capabilities across five
modalities:

| Modality | Variant | Meaning |
|----------|---------|---------|
| Text  | `TextChat`        | multi-turn messages, tools, system prompts → text |
| Text  | `TextComplete`    | single prompt → text (legacy / Ollama) |
| Text  | `TextEmbed`       | text → dense vectors |
| Text  | `TextRerank`      | candidates + query → ranked list |
| Text  | `TextModerate`    | text → safety labels + scores |
| Image | `ImageGenerate`   | text → image(s) |
| Image | `ImageEdit`       | image + instructions → image |
| Image | `ImageAnalyze`    | image → text (vision, OCR) |
| Audio | `AudioTranscribe` | audio → text (STT) |
| Audio | `AudioGenerate`   | text → audio (TTS) |
| Video | `VideoGenerate`   | text/image → video |
| Decision | `Decision`     | state + typed questions (+ images) → probabilities, not text (System One, gh#72) |

**8** of these have a corresponding `Payload` variant today
(`crates/kernel/src/types/request.rs`): `Chat`, `Embed`, `Rerank`, `Stt`, `Tts`,
`ImageGenerate`, `VideoGenerate`, `Decision`. The other **4** have no `Payload`
of their own:

- `TextComplete` **folds into `ChatModel`** — a single prompt is a one-message
  chat, so no distinct completion path is built unless a provider ever needs one.
- `TextModerate`, `ImageEdit`, `ImageAnalyze` are **deprecated** (gh#208):
  no `Payload`, no typed request/response, and no capability trait. They name
  speculative schema choices without a provider (a moderation category/score
  vocabulary, image-edit mask semantics, an analyze output shape beyond vision
  chat) and no consumer asked for them; the engine answers `Unsupported` for
  them, and a provider integration that owns the choice revives the variant it
  needs. (They were the reserved set; `TextRerank` left it when it was
  implemented.)

So the model builds exactly **8 capability traits** — the ones backed by a
real `Payload`.

---

## The capability traits

A shared supertrait carries identity; each payload-backed capability gets its own
trait. An adapter is a plain struct that implements `Model` plus whichever
capability traits it supports.

```rust
/// Common identity for every adapter, regardless of capability.
trait Model: Send + Sync {
    fn id(&self) -> &str;
}

#[async_trait]
trait ChatModel: Model {
    async fn chat(&self, cfg: &RouterConfig, req: &ChatRequest)
        -> Result<ChatResponse, GatewayError>;

    /// Streaming is opt-in. Providers that stream override this default;
    /// the rest inherit an `Unsupported` error rather than writing a stub.
    /// One chat trait still expresses the streaming capability.
    async fn chat_stream(&self, _cfg: &RouterConfig, _req: &ChatRequest)
        -> Result<Pin<Box<dyn Stream<Item = Result<StreamChunk, GatewayError>> + Send>>, GatewayError> {
        Err(GatewayError::Unsupported { adapter: self.id().into(), what: "streaming".into() })
    }
}

#[async_trait] trait EmbedModel: Model { async fn embed(&self, cfg: &RouterConfig, req: &EmbedRequest) -> Result<EmbedResponse, GatewayError>; }
#[async_trait] trait SttModel:   Model { async fn transcribe(&self, cfg: &RouterConfig, req: &SttRequest) -> Result<SttResponse, GatewayError>; }
#[async_trait] trait TtsModel:   Model { async fn speak(&self, cfg: &RouterConfig, req: &TtsRequest) -> Result<TtsResponse, GatewayError>; }
#[async_trait] trait ImageModel: Model { async fn generate_image(&self, cfg: &RouterConfig, req: &ImageRequest) -> Result<ImageResponse, GatewayError>; }
#[async_trait] trait VideoModel: Model { async fn generate_video(&self, cfg: &RouterConfig, req: &VideoRequest) -> Result<VideoResponse, GatewayError>; }
#[async_trait] trait DecisionModel: Model { async fn decide(&self, cfg: &RouterConfig, req: &DecisionRequest) -> Result<DecisionResponse, GatewayError>; }
#[async_trait] trait RerankModel: Model { async fn rerank(&self, cfg: &RouterConfig, req: &RerankRequest) -> Result<RerankResponse, GatewayError>; }
```

Notes:

- `DecisionModel` and `RerankModel` are non-streaming by contract — there is no `decide_stream` /
  `rerank_stream`, and `execute_stream` refuses every non-chat capability with `Unsupported`.
- `chat_stream` is the only default method — a provider without streaming inherits
  a `GatewayError::Unsupported` instead of being forced to write a stub. (`Unsupported`
  is a new variant added by this refactor to the existing `GatewayError` in
  `crates/kernel/src/types/error.rs`.)
- The naming convention is `*Model` (chat capability = `ChatModel`), chosen over
  `*Adapter` for readability as capability interfaces. The registry keeps the
  `Adapter` name.

---

## Capability ↔ Payload ↔ trait ↔ typed I/O

Every dispatchable capability lines up one-to-one across the enum, the wire
`Payload`, the capability trait, and a focused typed request/response pair. No
more parallel-`Option` product type inside adapters.

| `Capability`      | `Payload` variant | Trait        | Request        | Response        | Fills (unified response) |
|-------------------|-------------------|--------------|----------------|-----------------|--------------------------|
| `TextChat`        | `Chat`            | `ChatModel`  | `ChatRequest`  | `ChatResponse`  | `content`, `tool_calls`, `usage` |
| `TextEmbed`       | `Embed`           | `EmbedModel` | `EmbedRequest` | `EmbedResponse` | `embeddings`, `usage` |
| `AudioTranscribe` | `Stt`             | `SttModel`   | `SttRequest`   | `SttResponse`   | `transcription`, `usage` |
| `AudioGenerate`   | `Tts`             | `TtsModel`   | `TtsRequest`   | `TtsResponse`   | `audio` |
| `ImageGenerate`   | `ImageGenerate`   | `ImageModel` | `ImageRequest` | `ImageResponse` | `images` |
| `VideoGenerate`   | `VideoGenerate`   | `VideoModel` | `VideoRequest` | `VideoResponse` | `videos` |
| `Decision`        | `Decision`        | `DecisionModel` | `DecisionRequest` | `DecisionResponse` | `decisions`, `usage` |
| `TextRerank`      | `Rerank`          | `RerankModel`   | `RerankRequest`   | `RerankResponse`   | `reranked`, `usage`  |

The typed request/response structs mirror each `Payload` variant — e.g.
`ChatRequest { model, messages, system, max_tokens, temperature, tools }` /
`ChatResponse { content, tool_calls, usage, model, finish_reason }` — where
`finish_reason` is the normalised stop (gh#202) described in
[tool-calling](tool-calling.md#5-response-flow--receiving-tool-calls); `EmbedRequest { model, texts }`
/ `EmbedResponse { embeddings, usage }`; `DecisionRequest { model, state, questions,
images, keep_alive }` / `DecisionResponse { answers, usage, model, degraded }`; and so
on for STT, TTS, image, and video.

`ChatRequest` also carries two optional prompt knobs (gh#203): `cacheable: bool`
(request the provider cache the prompt prefix — Anthropic wires `cache_control`;
OpenAI-compatible endpoints cache automatically) and `thinking: Option<ThinkingConfig>`
(`Budget { budget_tokens }` → Anthropic extended thinking / Gemini `thinkingBudget`;
`Effort { effort }` → OpenAI `reasoning_effort`). An adapter that cannot honour a
requested knob parses it without effect and records the loss on
`ChatResponse.degraded` — never silently dropped. Usage breakdowns carried on
`ChatResponse.usage` (`cached_read_tokens`, `cache_write_tokens`, `reasoning_tokens`)
are documented in [Budget & Cost](../governance/budget-and-cost.md).

**Boundary translation lives in the engine**, not in adapters or consumers:

- **In:** `InferenceRequest` → extract `Payload` → build the typed request,
  injecting the chain-resolved `model` exactly as `engine/mod.rs` does today.
- **Out:** typed response → assemble the unified `InferenceResponse`, filling only
  the relevant fields and attaching engine-owned cost/attempts.

Cross-cutting fields (`estimated_cost`, `actual_cost`, `attempts`, `success`) stay
**engine-owned** on `InferenceResponse` — adapters never touch them. The public
`InferenceRequest` / `InferenceResponse` / `Payload` types are **kept unchanged**
for wire compatibility with consumers (`sensei`, `strategos`), and
`Gateway::execute(InferenceRequest) -> InferenceResponse` remains the facade.

---

## Usage reporting and costing (gh#241)

Adapters report usage; the **engine** costs it (see
[Budget & Cost](../governance/budget-and-cost.md) for `CostBasis`/`Attribution`).
What each surface reports since gh#241:

| Surface | Behaviour |
|---|---|
| Gemini | `output_tokens` **includes thinking tokens** (`thoughtsTokenCount` rides inside `candidatesTokenCount`); thinking is priced at the output rate and reported as `reasoning_tokens`. |
| Anthropic | Cache reads/writes are reported **beside** `input_tokens` (unary `input_tokens` already includes cache reads — never double-count). Streamed input tokens arrive on `message_start` and are merged into the terminal usage, cache fields included. |
| OpenRouter / Cloudflare (Workers AI) | Usage rides a **top-level** `usage` field, not the OpenAI `choices[0].usage` nest — the client reads the envelope the host actually sends. |
| Ollama (chat) | `ChatResponseUsage` mirrored into `TokenUsage` (`prompt_eval_count` / `eval_count`). |
| llama.cpp chat | Reports prompt/generated counts derived from the eval path (gh#241 S21). |
| Media / TTS / local engines | Usually **no usage** — costed by the flat `per_request` fee when the operator declares one, else `Unpriced`/`Unmetered` semantics (never an invented zero). |

The engine's rule is uniform: report usage → priced; flat-priced → the fee;
served without usage → `Unmetered` (caps charged the candidate's presumption);
no pricing configured → `Unpriced` (`cost: None`, skipped under a budget or dollar
cap). Zero is an operator-declared price, never inferred from missing data.

---

## The per-capability registry

A single `dyn` object cannot be several traits at once, so storage becomes **one
map per capability**. The *same* `Arc<ConcreteAdapter>` is registered into each map
it qualifies for — a concrete `Arc` coerces to each `dyn *Model` independently.

```rust
struct AdapterRegistry {
    chat:  HashMap<String, Arc<dyn ChatModel>>,
    embed: HashMap<String, Arc<dyn EmbedModel>>,
    stt:   HashMap<String, Arc<dyn SttModel>>,
    tts:   HashMap<String, Arc<dyn TtsModel>>,
    image: HashMap<String, Arc<dyn ImageModel>>,
    video: HashMap<String, Arc<dyn VideoModel>>,
    decision: HashMap<String, Arc<dyn DecisionModel>>,
    rerank: HashMap<String, Arc<dyn RerankModel>>,
}

impl AdapterRegistry {
    fn register_chat (&mut self, a: Arc<dyn ChatModel>)  { self.chat.insert(a.id().into(), a); }
    fn register_embed(&mut self, a: Arc<dyn EmbedModel>) { self.embed.insert(a.id().into(), a); }
    // … one register_* per capability. A provider that does chat+embed calls both.
    fn chat (&self, id: &str) -> Option<Arc<dyn ChatModel>> { self.chat.get(id).cloned() }
}
```

`supports(cap)` is no longer a hand-maintained `match` — it becomes **structural**:
membership in the capability's map. A wrong-capability lookup (e.g. `chat(id)` for
an embed-only adapter) returns `None`, and the engine moves to the next fallback
candidate.

### `RegisterInto`

Registering a multi-capability adapter by hand means one `register_*` call per
trait it implements. `RegisterInto` is the ergonomic wrapper: a concrete adapter
knows every capability it supports, so it inserts the same `Arc` into each map in
one place.

```rust
/// Implemented per concrete adapter. Inserts `self` (as an `Arc`) into every
/// capability map the adapter qualifies for, instead of scattering
/// `register_chat` / `register_embed` / … at each call site.
trait RegisterInto {
    fn register_into(self: Arc<Self>, registry: &mut AdapterRegistry);
}

// e.g. OpenAI does chat + embed + stt + tts + image:
impl RegisterInto for OpenAiAdapter {
    fn register_into(self: Arc<Self>, r: &mut AdapterRegistry) {
        r.register_chat(self.clone());
        r.register_embed(self.clone());
        r.register_stt(self.clone());
        r.register_tts(self.clone());
        r.register_image(self);
    }
}
```

Registration then reads `adapter.register_into(&mut registry)` per provider,
keeping the "which maps does this adapter belong in" decision next to the adapter.

---

## Engine dispatch

`Gateway::execute` resolves the request's capability, then for each fallback
candidate looks up the capability-specific map and calls the typed method:

```rust
match request.capability {
    Capability::TextChat => {
        let Some(model) = self.adapters.chat(&candidate.router) else { /* no adapter → next candidate */ };
        let chat_req = to_chat_request(request, &candidate);
        model.chat(&candidate.router_config, &chat_req).await.map(from_chat_response)
    }
    Capability::TextEmbed => { /* … embed … */ }
    Capability::Decision  => { /* self.adapters.decision(router) → to_decision_request → decide → from_decision_response */ }
    // … one arm per capability; `TextComplete` shares the `TextChat` arm
}
```

The real match lives in `crates/gateway/src/engine/dispatch.rs` and is exhaustive
(no `_` arm), so a new `Capability` variant is a compile error until it is routed.
`TextComplete` dispatches through the same arm as `TextChat` (to `ChatModel`); the three
deprecated capabilities (`TextModerate`, `ImageEdit`, `ImageAnalyze`) return
`GatewayError::Unsupported`. `TextRerank` dispatches through `RerankModel` like the
other real capabilities — a router with no registered reranker is an ordinary
no-adapter miss, not `Unsupported`.

Fallback-chain walking, circuit-breaker record-success/failure, attempt tracing,
and budget filtering are **unchanged** — they already key off `Capability`.

Decision-specific engine behaviour:

- **Validation before selection.** `execute` runs `validate_decision` on a
  `Payload::Decision` before any candidate is selected (`execute_stream` runs the same
  check after its capability check, so a malformed decision payload sent under a chat
  capability is refused before a stream opens). A structural violation — no
  questions or more than `MAX_DECISION_QUESTIONS` (64), a `choice`/`score` question
  with fewer than `MIN_DECISION_CRITERIA` (2) criteria, a whitespace-only string
  `state` / `instructions` (an empty `{}` or `[]` is valid, as upstream), a blank
  question name or choice option key — returns
  `GatewayError::InvalidRequest { message }`. It is never a fallback trigger and not
  retryable: every candidate would reject it identically. Per-provider *upper* bounds
  (e.g. Ollama's 26 options) are left to the provider's own 400 — a `ProviderError`,
  which falls back when the chain lists that trigger.
- **Context-window sizing.** Each scoring prompt holds the shared `state`, **every**
  question (name, instructions, criteria) and the provider's framing — measured on
  Ollama 0.35 as `104 + 38·N` tokens, estimated as `128 + 48·N` — so the
  `ContextWindowGate` skips a decision model whose `context_window` cannot hold one
  whole prompt. The **cost** estimate is `N ×` that prompt: providers score each
  question in its own prompt and bill every one. Each decision image is priced like
  a chat image attachment (`MAX_TOKENS_PER_ATTACHMENT`).
- **Holes are failures.** A 2xx response missing an answer for any asked question
  is a `ProviderError` (it falls back), never `success: true` with gaps. Every
  decision request is bounded by the router's `timeout_ms`, else 120 s.
- **No streaming.** `execute_stream` returns `Unsupported` for `Decision`.
  Panels fan out through `execute`, so they get the same validation and gating.

---

## Capability × provider matrix

Rows are the cloud adapters (`crates/cloud-providers/src/`) plus the 5 embedded
adapters (`crates/local-providers/src/adapters/`). A ✓ means the adapter
implements that capability trait and is registered into that map.

| Adapter | Chat | Embed | STT | TTS | Image | Video | Decision |
|---------|:----:|:-----:|:---:|:---:|:-----:|:-----:|:--------:|
| **Cloud** | | | | | | | |
| `anthropic`  | ✓ |   |   |   |   |   |   |
| `openai`     | ✓ | ✓ | ✓ | ✓ | ✓ |   |   |
| `openrouter` | ✓ | ✓ | ✓ | ✓ | ✓ |   | ✓ |
| `typesafe`   |   |   |   |   |   |   | ✓ |
| `cloudflare` |   |   |   |   |   |   | ✓ |
| `llamacpp`   |   |   |   |   |   |   | ✓ |
| `sglang`     |   |   |   |   |   |   | ✓ |
| `laya`       |   |   |   |   |   |   | ✓ |
| `gemini`     | ✓ | ✓ |   |   |   |   |   |
| `huggingface` | ✓ | ✓ |   |   |   |   |   |
| `bedrock`    | ✓ | ✓ |   |   |   |   |   |
| `ollama`     | ✓ | ✓ |   |   |   |   | ✓ |
| `together`   | ✓ |   |   |   | ✓ |   |   |
| `grok`       | ✓ |   | ✓ | ✓ |   |   |   |
| `flux`       |   |   |   |   | ✓ |   |   |
| `recraft`    |   |   |   |   | ✓ |   |   |
| `stability`  |   |   |   |   | ✓ |   |   |
| `fal`        |   |   |   |   | ✓ | ✓ |   |
| `replicate`  |   |   |   |   | ✓ | ✓ |   |
| `kling`      |   |   |   |   |   | ✓ |   |
| `luma`       |   |   |   |   |   | ✓ |   |
| `runway`     |   |   |   |   |   | ✓ |   |
| `noop`       | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| **Embedded** | | | | | | | |
| `llama_cpp`       | ✓ | ✓ |   |   |   |   |   |
| `embedded_llama`  | ✓ | ✓ |   |   |   |   |   |
| `fastembed`       |   | ✓ |   |   |   |   |   |
| `ort`             |   | ✓ |   |   |   |   |   |
| `kokoro`          |   |   |   | ✓ |   |   |   |

`openrouter` is two adapters under one router id: `OpenAIAdapter` (id `openrouter`,
so it registers OpenAI's fixed chat/embed/STT/TTS/image set — whether OpenRouter
actually serves each of those is up to OpenRouter) plus a decision-only
`SystemOneAdapter`. `typesafe`, `llamacpp`, `sglang` and `laya` are decision-only
`SystemOneAdapter`s; `cloudflare` is the decision-only `CloudflareAdapter`. All six
are auto-registered by the facade when their router id is in config (a chat adapter
you register under `llamacpp`, `sglang` or `laya` lives in the chat map and is
untouched; a *decision* adapter you register under `laya` is replaced by `build()`,
as for every other auto-wired id).
`llamacpp` (a self-hosted `llama-server`) is not the embedded `llama_cpp` engine.

`noop` is the catch-all test/dev adapter — it claims all eight capabilities (its
decision reply is an empty, `degraded` answer set). No cloud or embedded provider
adapter implements `RerankModel` yet (gh#208): only `noop` and consumer-registered
adapters carry rerank, and adding a provider reranker (e.g. Cohere, Together,
Jina) is the follow-up that puts a real model behind the new trait.
`base` and `async_job` under `crates/gateway/src/adapters/` are shared helpers, not
providers, and implement no capability trait.

---

## Decision (System One)

A decision call sends one shared `state` plus 1–64 named, typed questions and gets
back **probabilities**, not text. The wire format is TypeSafe's System One API
(`POST {base}/v1/systemone`), served by Ollama (≥ 0.35), OpenRouter, TypeSafe and
the self-hosted llama.cpp, SGLang and Laya servers; Cloudflare Workers AI serves the same
models (`clef`, `clef-flash`) on its own REST route.
Types live in `crates/kernel/src/types/decision.rs` (`gateway::types::decision`);
`DecisionQuestions` / `DecisionAnswers` are `IndexMap`s because order is semantic —
choice ties follow option order, score levels are lowest-first, and answers come back
in request order.

| Question | Criteria | Answer |
|---|---|---|
| `Choice { instructions, criteria }` | `IndexMap<option key, Option<description>>`, ≥ 2 | `Choice { choice, probabilities, confidence }` |
| `Noul { instructions, criteria }` | optional `NoulCriteria { false, true }` descriptions | `Noul { noul }` |
| `Score { instructions, criteria }` | `Vec<level description>`, lowest first, ≥ 2 | `Score { score, legend, probabilities, confidence }` |

```rust
use gateway::Capability;
use gateway::types::decision::{DecisionAnswer, DecisionQuestion, DecisionQuestions};
use gateway::types::request::{InferenceRequest, Payload};
use serde_json::json;

let questions = DecisionQuestions::from([
    ("intent".to_string(), DecisionQuestion::Choice {
        instructions: json!("What does the customer want?"),
        criteria: [("refund".to_string(), None),
                   ("exchange".to_string(), Some("Swap for another item".to_string()))]
            .into_iter().collect(),
    }),
    ("angry".to_string(), DecisionQuestion::Noul {
        instructions: json!("Is the customer angry?"),
        criteria: None,
    }),
    ("urgency".to_string(), DecisionQuestion::Score {
        instructions: json!("How urgent is this?"),
        criteria: vec!["low".into(), "medium".into(), "high".into()],
    }),
]);

let req = InferenceRequest {
    capability: Capability::Decision,
    model: None, router: None,
    chain: Some("decide".into()),            // a chain of Decision-capable models
    payload: Payload::Decision {
        state: json!("I was charged twice and want my money back today."),
        questions,
        images: vec![],                       // bare base64 (encoded per host); vision decision models only
        keep_alive: None,                     // Ollama only, e.g. json!("5m")
    },
    budget: None, auth: None, panel: None, consensus: None,
    allow_fallback: true,
    credentials: Default::default(),
    credential_policy: Default::default(),
    routing: None,
};

let resp = gateway.execute(&req).await?;     // InvalidRequest if structurally malformed
for (name, answer) in resp.decisions.unwrap_or_default() {
    match answer {
        DecisionAnswer::Choice { choice, probabilities, confidence } => { /* … */ }
        DecisionAnswer::Noul { noul } => { /* P(true), 0–1 */ }
        DecisionAnswer::Score { score, legend, .. } => { /* 0..=levels-1 */ }
    }
}
```

Read the numbers for what they are:

- **`confidence` measures how concentrated the probability mass is on one answer,
  NOT whether that answer is correct.** It is uncalibrated: a confident answer can be
  wrong. Never present it to a user as accuracy, and never gate on it as if it were.
- **`noul` is a probability that the condition is true** (0–1), not a bool.
- **`score` is the probability-weighted mean of the zero-based level indices**, from
  `0` to `levels − 1` — not rounded and not normalized to 0–1. `legend` maps each
  index (as a string) to its description.

Routers:

- **`ollama`** — local, keyless; no default model: a call with no model is `InvalidRequest`
  (through the engine the candidate's `api_model_id` is always sent). Local
  models only: Ollama rejects cloud models on this endpoint with a 400 (a
  `ProviderError`, so it falls back when the chain lists that trigger). Its two
  404s are reworded: a JSON not-found means the model is not pulled
  (``run `ollama pull <model>` ``); a bare `404 page not found` means the server
  predates System One (needs Ollama ≥ 0.35). `OllamaAdapter::probe_decision_model(cfg,
  model)` reports `DecisionModelStatus::{Ready, ServerTooOld { version }, NotPulled,
  NotADecisionModel}` from `/api/version` and `/api/show`'s `capabilities`.
  (`DecisionModelStatus` and `SystemOneAdapter` live in `cloud_providers::systemone`,
  re-exported as `gateway::adapters::systemone` under the `cloud` feature.)
- **`openrouter`**, **`typesafe`** — `SystemOneAdapter` (bearer auth, decision-only).
  Their base URL defaults to `https://openrouter.ai/api` / `https://api.typesafe.ai`
  when `RouterConfig.url` is empty; any other id
  (`SystemOneAdapter::with_id` / `from_config_with_id`) needs a `url`
  (`InvalidConfig` otherwise). Config validation (`GatewayBuilder::build`,
  `Gateway::try_new`) rejects an empty router `url` anyway, so in practice set it —
  `https://openrouter.ai/api` serves both OpenRouter's chat and `/v1/systemone`.
  There is no default model: a call with no model is `InvalidRequest`.
- **`llamacpp`**, **`sglang`** — self-hosted servers, also `SystemOneAdapter`
  (decision-only; bearer only when a key is configured). No default base URL — set
  `url` to the server (e.g. `http://localhost:8091`). No default model.
  - *llama.cpp* needs release b11364+ (nimble) / b11371+ (clef) — Homebrew's formula
    is too old. `/v1/systemone` is always registered but returns 501 `This model is
    not a decision model` unless the GGUF carries `<arch>.decision.type` + a
    `systemone` template; Ollama's `nimble` blob does not — use
    `ggml-org/Bespoke-Nimble-9B-v3-GGUF`. Images ≤ 8, need a vision model +
    `--mmproj` (else 501). The response `model` is the server alias;
    `usage.output_tokens` is always 0.
  - *SGLang* has `/v1/systemone` in v0.5.21, but images and decision checkpoints are
    only on main (#42183) — **v0.5.21 silently drops images** (200, text-only
    answers). A model name containing `:` is parsed as a LoRA adapter → 400; use a
    colon-free name. Optional `--api-key` bearer. `usage.output_tokens` is 0.
- **`laya`** — a local `laya-coreml-serve` (open-weight, CoreML on Apple Silicon; no
  cloud key), also `SystemOneAdapter`, decision-only. No default base URL (set `url`,
  e.g. `http://127.0.0.1:8000`) and no default model: pin `api_model_id` to a
  checkpoint (`english` 512-token window; `multilingual`, `typed-decisions` 1024;
  others via `LAYA_EXTRA_MODELS`). Bearer only when the server sets `LAYA_API_KEY`.
  The response `model` is always `laya-rl-agent` and `usage.output_tokens` is 0.
  - *Security:* `laya-coreml-serve` defaults to `LAYA_HOST=0.0.0.0` with no auth unless
    `LAYA_API_KEY` is set. Keep `LAYA_HOST=127.0.0.1`, or set a key and the router's
    `api_key_env`.
  - *`InputRejected` (D5):* every refusal below is `GatewayError::InputRejected { adapter,
    message }` — "this candidate cannot serve this request's input; the endpoint is
    healthy". It falls back whatever `fallback_triggers` holds (even empty), is never
    retryable (so `with_max_transient_attempts` never repeats it), and is never recorded
    by the circuit breaker, lockout, cooldown or performance recorders. It is neutral to
    `AllGated`: other gated candidates still pause the chain on their gates; only
    rejections give `AllAttemptsFailed { retryable: false }`; beside a hard failure the
    exhaustion stays retryable. Stream code `"input_rejected"`. Chain a second decision
    router.
  - *Images:* Laya ignores them, so the gateway refuses a `laya` decision that carries
    images **before sending**. The guard keys on the exact router id `laya` — a Laya
    server registered under another id would receive images it silently ignores.
  - *Per-question head budget (D6):* Laya silently cuts each question's head
    (`<type> question: <instructions>` plus its options) to `head_max_len` tokens and
    trims every option when the options leave under 16 tokens; it reports neither. For
    router id `laya` the gateway estimates each question before sending and refuses it if
    the head exceeds the budget or its options exceed `budget - 16`. Budgets: `english`
    192; `multilingual` / `typed-decisions` 256; any other name 192. Names are
    canonicalised with Laya's aliases first (`en` / `laya` / `default`; `multi` / `ml` /
    `laya-multilingual`; `typed` / `typed_decisions` / `laya-typed-decisions` /
    `decisions`; the `convaiinnovations/laya-multilingual` and
    `convaiinnovations/laya-typed-decisions` ids); the bundle id `convaiinnovations/laya`
    means "let Laya choose" and gets 192. The estimate is a conservative character-class
    token count (non-ASCII counts its UTF-8 bytes, symbols and digits 1, options as
    rendered: `" " + text` capped at 48, +1 per option), checked against both checkpoints'
    real tokenizers (never under across 52 option and 30 head samples; fixture
    `crates/cloud-providers/tests/fixtures/laya_head_tokens.py`), with safety margins of 2
    tokens per option and 1 on the head (0 under-counts per option across 900 000 random
    keys at margin 2, against 15 at margin 1 and 833+ at 0). It errs high: about 1.7x on
    English (about 300 instruction chars fit on `english`; a 288-character instruction
    estimates 185 of 192, against a real limit near 560), 2-7x on
    non-Latin scripts (Chinese on `multilingual` allows about 70 chars). A
    `LAYA_EXTRA_MODELS` checkpoint with `head_max_len` below 192 is unknown to the gateway
    and can still be cut silently.
  - *Truncation:* over-window input is truncated **silently** (200 with
    `usage.truncated: true`). The gateway reads that flag on every decision host
    response (Ollama and Cloudflare included; only Laya sends it today); `true` is an
    `InputRejected`, not a success, as is a `usage.options` entry with `distinct < total`
    (options collapsed to identical tokens; every host reads it, only Laya sends it).
    A call truncated on a hosted provider was dispatched, but `InputRejected` carries no
    usage, so it is not metered. Set the
    model's `context_window` to its real token window so the context-window gate
    refuses oversize requests before sending.
    Keep Laya's default payload: `LAYA_JEV_STRICT` strips `truncated` and disables the
    check.
  - *Re-routed checkpoint (D7):* Laya auto-routes an unknown model name and returns 200.
    If the response's `routing.model` differs from the requested model (both
    canonicalised), the gateway returns a `ProviderError` (status 200) naming both and the
    valid names, so a misspelled `api_model_id` is refused. Valid names: `english`,
    `multilingual`, `typed-decisions`, their aliases, the two `convaiinnovations/laya-*`
    ids, or a key of the server's `LAYA_EXTRA_MODELS`; `/health` `loaded` shows only the
    checkpoints resident now (`LAYA_MAX_LOADED`, default 2), not the servable names. The
    check runs first: a response both re-routed and truncated is this `ProviderError`.
    The bundle id skips the check; a `routing` that is not an object or has
    no string `model` is ignored.
  - Errors are FastAPI `{"detail": …}`: 401 → `Authentication`; 400/413/422/500/503 →
    `ProviderError` carrying the detail (Laya's 413 and 422 therefore still count toward the breaker). `/v1/systemone/batch` is not used.
- **`cloudflare`** — `CloudflareAdapter` (`cloud_providers::cloudflare`, re-exported as
  `gateway::adapters::cloudflare`), decision-only, for Workers AI's `clef` /
  `clef-flash`. It is a wire **dialect** of the same core, not a copy: `POST
  {url}/run/@cf/cloudflare/{model}` with `url =
  https://api.cloudflare.com/client/v4/accounts/<account_id>/ai` (empty →
  `InvalidConfig`); the body `model` is the short name (a full `@cf/cloudflare/clef…`
  id is accepted and split — path gets the id, body the name); `keep_alive` is not
  sent; the `{result, success, errors, messages}` envelope is unwrapped, and a 2xx
  with `success: false` or no `result` is a `ProviderError`. Bearer: a Workers AI API
  token (Read + Edit) in `api_key` / `api_key_env`. No default model. Host limits:
  images ≤ 4, PNG / JPEG / WebP; `choice` 2–255 options, `score` 2–10 levels, 1–64
  questions. 65,536-token window; input-only pricing ($0.24/M `clef`, $0.09/M
  `clef-flash`).
  **Long state is truncated silently.** Seed the models' `context_window` with
  65,536 so the `ContextWindowGate` — which counts state, every question, the prompt
  framing and each image — keeps every request routed here within it.
- **vLLM** has no upstream `/v1/systemone` (PR #59299 open; only an example proxy) —
  not supported, and there is no `vllm` facade id.

**Image encoding is per host.** Callers always pass bare base64 in `images`. Ollama
receives it verbatim (it rejects data URLs). Every `SystemOneAdapter` id and
`CloudflareAdapter` send `data:<mime>;base64,…` with the mime sniffed from the
decoded magic bytes (PNG / JPEG / WebP / GIF); a value already starting `data:`
passes through. An unrecognisable image is an `InputRejected` before any request is
sent (the chain falls back whatever its triggers), never a guessed type. The exception
is `laya`, which refuses any image before sending (also `InputRejected`).

**Error messages** from every System One host are the provider's extracted message
(`{error:{message}}`, a Cloudflare `{errors:[{message}]}` array, a flat `{message}`, or
a FastAPI `{detail:"…"}` string — what Laya sends — or `{detail:[{loc,msg}]}` list),
falling back to the raw body.

---

## Adding a new adapter

1. **Write the struct** and implement `Model` for identity:

   ```rust
   struct AcmeAdapter { id: String, /* client, config, … */ }
   impl Model for AcmeAdapter { fn id(&self) -> &str { &self.id } }
   ```

2. **Implement one capability trait per capability the provider serves** — and
   *only* those. If Acme does chat and embedding:

   ```rust
   #[async_trait]
   impl ChatModel for AcmeAdapter {
       async fn chat(&self, cfg: &RouterConfig, req: &ChatRequest) -> Result<ChatResponse, GatewayError> { /* … */ }
       // override chat_stream only if the provider streams
   }

   #[async_trait]
   impl EmbedModel for AcmeAdapter {
       async fn embed(&self, cfg: &RouterConfig, req: &EmbedRequest) -> Result<EmbedResponse, GatewayError> { /* … */ }
   }
   ```

   Adapters translate only provider-native results plus `usage`; they never fill
   engine-owned cost/attempts.

3. **Register it** via `RegisterInto`, listing exactly the maps it belongs in:

   ```rust
   impl RegisterInto for AcmeAdapter {
       fn register_into(self: Arc<Self>, r: &mut AdapterRegistry) {
           r.register_chat(self.clone());
           r.register_embed(self);
       }
   }
   ```

That is the whole contract. There is no `supports()` to hand-maintain — the set of
capability-trait impls (and thus the maps the adapter registers into) *is* the
declaration, checked by the compiler. Routing a chat request to Acme works iff
`AcmeAdapter: ChatModel`; there is no way for the declaration to drift from the
implementation.

## Scenarios

```gherkin
Feature: Capabilities & adapters
  Scenario: An adapter registers only into supported capability maps
    Given an adapter implementing only ChatModel
    Then registry.supports(Chat) is true and supports(Embed) is false
  Scenario: An unsupported capability returns Unsupported
    Given a chat-only adapter receives an embed request
    Then it returns GatewayError::Unsupported
```
