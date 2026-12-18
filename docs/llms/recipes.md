# Recipes

Short, task-oriented snippets. All assume a configured `gateway` from
[quickstart](quickstart.md).

## Choose how a request routes

Three modes on `InferenceRequest`, in precedence order:

```rust
// 1. Call one model directly: a `router` and a `model`, both.
InferenceRequest { model: Some("gpt-4o".into()), router: Some("openai".into()), chain: None, .. }

// 2. Use a named fallback chain (tries candidates in priority order).
InferenceRequest { model: None, router: None, chain: Some("chat".into()), .. }

// 3. Name nothing: the gateway picks a chain for the capability (the lowest
//    chain id among the matches, so name the chain when it matters).
InferenceRequest { model: None, router: None, chain: None, .. }
```

A direct call needs both halves. A `model` with no `router`, or a `router` with
no `model`, selects nothing and ends in `NoCandidates`: the gateway does not
look up a model's router for you. A `chain` beside a `model` with no `router`
is `InvalidRequest`; to keep a chain to some of its models, send the chain with
`routing.only.models`. The provider is always asked for the selected
candidate's `api_model_id`. With a `chain`, failures walk to the next candidate
when the error is in the chain's `fallback_triggers`. The `attempts` field on
the response is the full trail (what was tried, what failed, why).

## Shape routing per request

`InferenceRequest.routing` overrides the operator's authored order for one call.
Absent ⇒ unchanged behaviour (the field is skipped on the wire entirely).

```rust
use gateway::types::request::{RoutingPreferences, SortKey, CandidateSet, CandidateRef};

InferenceRequest {
    chain: Some("chat".into()),
    routing: Some(RoutingPreferences {
        sort:   Some(SortKey::Price),                       // price | latency | throughput
        ignore: Some(CandidateSet { routers: vec!["ollama".into()], models: vec![] }),
        only:   None,
        order:  Some(vec![CandidateRef { model: Some("claude-haiku".into()), router: None }]),
    }),
    ..
}
```

Filtering runs first, then ordering: `only`/`ignore` → `sort` (or the default) →
`order`.

- **`only` is AND across non-empty axes; `ignore` is OR.** An empty list is
  "don't care", not "match nothing" — `only: {routers: ["anthropic"]}` admits
  every anthropic candidate. The two have no precedence over each other
  (admission is `only_ok && !ignore_match`), but satisfying `only` does **not**
  exempt a candidate from `ignore`. Excluding *everything* is a terminal
  `NoCandidates`, not a retryable pause.
- **`sort: price`** orders by estimated cost across the whole chain and
  deliberately overrides `priority`.
- **`sort: latency|throughput`** reorders only the candidates it has actually
  measured, in the slots they already occupy — unmeasured candidates never move,
  so a cold process is exactly priority order.
- **`order` is first-matching-ref-wins.** `[{model: "charlie"}, {router: "north"}]`
  means "charlie, then the rest of north". Candidates matching no ref follow as
  fallbacks; `order` never drops anything. Two inert forms to know: `order: []`
  and `order: [CandidateRef::default()]` are both no-ops, and an all-wildcard ref
  placed first shadows every ref after it. A **router-only** ref lifts every
  model on that router above every other priority tier — correct, but it is the
  cross-tier reordering the default strategy will not do on its own.
- **They filter *within* the chain that was already resolved.** A capability
  request (no `chain`) picks one chain by **lowest chain id** before any
  filtering runs, so `only` cannot make it go looking in a different chain — it
  narrows the chosen one, and over-narrowing yields `NoCandidates`. Pin the
  chain by name to combine "this chain" with "these providers".
- **A direct `router` + `model` request is filtered too.** The gate vector runs
  on every resolution path, so an `ignore` naming that pair excludes the one
  candidate and the call fails with `NoCandidates`.

`response.routing` explains what happened: the strategy that ran, the resulting
order, and (for the weighted default) each candidate's cost, reliability and draw
weight. Two readings to get right:

- It is `None` for a direct router+model request, which orders nothing. That
  is **not** "preferences were ignored" — they still filtered it (above).
- `reliability` and `weight` are `null` for every candidate under `sort: price`,
  `sort: latency` and `sort: throughput`, because only the weighted default
  consults them. Read `strategy` before concluding anything about fleet health.

> `execute_stream` applies the same preferences and reports the same explanation:
> the terminal `StreamEvent::Done` carries `routing: Option<RoutingDecision>`,
> the very decision the selection produced. Read it exactly as you read
> `response.routing`, including the two readings above.

Full reference: `docs/features/routing/provider-preferences.md`.

## Stream a chat response

```rust
use futures::StreamExt;
use gateway::types::request::StreamEvent;

let mut stream = gateway.execute_stream(&req).await?;   // chat capabilities only
while let Some(ev) = stream.next().await {
    match ev {
        StreamEvent::Chunk { content }        => print!("{content}"),
        StreamEvent::ProviderSwitch { reason, to_model, .. } =>
            eprintln!("[fell back to {to_model}: {reason}]"),
        StreamEvent::Done { model, tokens, cost, routing } => {
            eprintln!("\n[{model}: {} tok, ${cost:.4}]", tokens.total_tokens);
            if let Some(d) = routing {                 // why this provider won
                eprintln!("[routed by {}: {:?}]", d.strategy,
                          d.order.iter().map(|c| &c.endpoint).collect::<Vec<_>>());
            }
        }
        StreamEvent::Error { code, message }  => eprintln!("[error {code}: {message}]"),
    }
}
```

Fallback is **pre-first-byte only**: once bytes flow, a mid-stream error is terminal
(`Error`), not a switch.

`Done.routing` is the same `RoutingDecision` `execute` puts on
`InferenceResponse::routing` — `None` when no strategy ordered anything (a direct
router+model request). A streamed call is also **always metered**, success or
failure: the `InferenceCall` row is written before the terminal event is
yielded — `Done` or `Error` alike — so breaking out of this loop on the terminal
event, as above, does not skip your billing row. That write is bounded at 2s, so
a stalled store drops the row rather than stalling your stream.

## Read cost + token usage

```rust
let resp = gateway.execute(&req).await?;
if let Some(cost) = resp.actual_cost {          // needs ModelPricing on the model
    println!("${:.6} ({} in / {} out)", cost.total_cost, cost.input_tokens, cost.output_tokens);
}
```

`estimated_cost` is the pre-flight figure (from input tokens + max output);
`actual_cost` is computed from the provider's real `usage`.

## Cap per-request spend (budget)

`budget` is a per-call USD ceiling used during **model selection** — candidates whose
estimated cost exceeds it are filtered out (a cheaper chain entry can still run).

```rust
InferenceRequest { budget: Some(0.05), .. }     // skip any candidate estimated over 5¢
```

This is distinct from windowed subscription quotas (below).

## Persist calls + query burn-rate

Attach a store; the engine then records every terminal call (best-effort — a store
error never fails inference).

```rust
use std::sync::Arc;
use chrono::{Utc, Duration};
use gateway::store::{GatewayStore, InMemoryStore};   // swap InMemoryStore for your DB impl

let store = Arc::new(InMemoryStore::default());
let gateway = Gateway::new(config, adapters, cb).with_store(store.clone());

// … after some calls …
let today = store.get_spend_since(Utc::now() - Duration::hours(24)).await?;      // f64 USD
let by_model = store.get_spend_by_model_since(Utc::now() - Duration::hours(24)).await?;
```

`InMemoryStore` is for tests/dev; implement `GatewayStore` over Postgres for
production (one method, `get_usage_since`, powers quotas — see the upgrade guide's SQL).

## Enforce subscription quotas

Two parts: **config** (the limits) + **request auth** (who to meter). See
`docs/features/subscription-quota.md` for the full model.

```rust
use gateway::types::config::{ConstraintsConfig, TierConstraints, QuotaLimit, MeterUnit, Window};
use gateway::types::request::AuthContext;
use std::collections::HashMap;

// Config: a "free" tier = 100 requests/day.
let constraints = ConstraintsConfig {
    tiers: HashMap::from([("free".into(), TierConstraints {
        quota: vec![QuotaLimit { unit: MeterUnit::Requests, window: Window::Day, limit: 100 }],
        per_capability: HashMap::new(),
    })]),
    default: None,
};
let config = GatewayBuilder::new().add_router(..).add_model(..).constraints(constraints).build()?;
let gateway = Gateway::new(config, adapters, cb).with_store(store); // a store is REQUIRED to enforce

// Request: tag it with the subject + tier (resolved by your auth layer / Kavach).
let req = InferenceRequest {
    auth: Some(AuthContext { subject_id: team_uuid, tier: Some("free".into()), caller: None }),
    .. // capability, payload, etc.
};
// Over quota ⇒ Err(GatewayError::QuotaExceeded { .. }) BEFORE any provider call.
```

No store, no `auth`, or no matching tier ⇒ no enforcement (unchanged behaviour).
Units: `Requests | InputTokens | OutputTokens | TotalTokens | CostUsdMillis`;
windows are rolling `Day | Week | Month`. A refusal is
`GatewayError::QuotaExceeded { unit, window, limit, used, subject, requested }` —
`subject` names the key refused (a caller id for caller caps) and `requested` the
delta (for a dollar limit, the hold).

## Per-caller caps and `require_auth` (gh#241)

Stamp `caller` on the auth context to meter (and cap) the individual caller
beside the subject's tier quota — rows fold under both keys, and the caller's
limits reserve atomically alongside the subject's:

```rust
let req = InferenceRequest {
    auth: Some(AuthContext {
        subject_id: team_uuid,
        tier: Some("free".into()),
        caller: Some(CallerCaps {
            id: caller_uuid,
            limits: vec![QuotaLimit { unit: MeterUnit::CostUsdMillis, window: Window::Day, limit: 500 }], // $0.50/day for this caller
        }),
    }),
    .. // capability, payload, etc.
};
```

Dollar limits (subject-side in tier config, or per-caller) hold the dearest
candidate's worst case before dispatch and settle at actuals; they **refuse to
engage** unless the store holds atomically (`enforces_hard_caps() == true` —
checked at build by `Gateway::try_new_with_store`, per request with
`InvalidConfig` otherwise). Verify your store with the conformance suite:
`gateway::store_conformance::{usage_accounting, hard_caps, holds_expire}`
(feature `conformance`).

`ConstraintsConfig.require_auth = true` refuses auth-less requests
(`InvalidRequest`) on every path — identity required, not a cap. Unpriced
candidates are skipped under a dollar cap (`UnpricedUnderCostCap`); when nothing
priced remains the call ends `AllGated` with `HumanAction::DeclarePricing`.

## BYOK with `caller_only` (gh#240)

Per-request caller credentials ride `InferenceRequest.credentials`
(`{ "<router_id>": "<api_key>" }`); `credential_policy: CallerOnly` presents only
caller keys (fail-closed `AllGated`/`ProvideCredential` when none resolves),
while the default `OperatorFallback` uses the router's own key when no entry
matches. Rows record `credential_source` — never the key.

## Tool calling

Offer tools on a chat request; read `tool_calls` off the response; feed results back
as a follow-up turn.

```rust
use gateway::types::request::{ToolDefinition, Message};

// Offer a tool:
let payload = Payload::Chat {
    messages,
    system: None, max_tokens: Some(512), temperature: None,
    tools: vec![ToolDefinition {
        name: "get_weather".into(),
        description: Some("Current weather for a city".into()),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": { "city": { "type": "string" } },
            "required": ["city"]
        }),
    }],
};

// Handle the model's calls:
let resp = gateway.execute(&req).await?;
for call in &resp.tool_calls {                 // ToolCall { id, name, arguments (JSON string) }
    let result = run_tool(&call.name, &call.arguments);
    // Append a tool-result message and call execute again with the extended history:
    // Message::tool_result(call.id.clone(), result)
}
```

Tool wire differences (OpenAI vs Anthropic vs Gemini) are handled inside the
adapters — you always read/write the same `ToolDefinition` / `ToolCall` shapes.

## Ask a decision (System One)

`Capability::Decision` sends one shared `state` plus 1–64 named, typed questions and
returns **probabilities**, not text — TypeSafe's System One API
(`POST {base}/v1/systemone`), served by Ollama (≥ 0.35, local models only),
OpenRouter, TypeSafe and self-hosted llama.cpp / SGLang / Laya servers; Cloudflare Workers AI
serves `clef` / `clef-flash` on its own route. The facade
(`FacadeBuilder::new(config).build().await`) auto-registers the `ollama`,
`openrouter` (chat **and** decision), and the decision-only `typesafe`, `cloudflare`,
`llamacpp`, `sglang` and `laya` routers when they are in config; with a bare `Gateway`,
register `OllamaAdapter` yourself,
`gateway::adapters::systemone::SystemOneAdapter::from_config_with_id("openrouter", &cfg)`
for a `/v1/systemone` host (same call with `"typesafe"`, `"llamacpp"`, `"sglang"`, `"laya"`), and
`gateway::adapters::cloudflare::CloudflareAdapter::from_config(&cfg)` for Cloudflare.
Config validation rejects an empty router `url`, so give each one:
`http://localhost:11434` (Ollama), `https://openrouter.ai/api` (serves both
OpenRouter's chat and `/v1/systemone`), `https://api.typesafe.ai`, and the two below.

```rust
use gateway::types::config::{ChainEntry, FallbackChainConfig, FallbackTrigger, ModelConfig};
use gateway::types::decision::{DecisionAnswer, DecisionQuestion, DecisionQuestions};
use serde_json::json;

// A local decision model first, a hosted one as fallback. Seed the REAL
// context_window: the gate counts state + every question + the provider's
// per-question prompt framing against it.
let nimble = ModelConfig {
    id: "nimble".into(), api_model_id: Some("nimble".into()), provider: "ollama".into(),
    capabilities: vec![Capability::Decision], context_window: 32_768, // illustrative — use the real one
    max_output_tokens: 1,
    pricing: None, family: None, catalog: None,
};
let jev = ModelConfig {
    id: "jev".into(), api_model_id: Some("typesafe/jev-1.13".into()), provider: "openrouter".into(),
    capabilities: vec![Capability::Decision], context_window: 65_536, max_output_tokens: 1,
    pricing: None, family: None, catalog: None,
};
let chain = FallbackChainConfig {
    id: "decide".into(),
    capability: Capability::Decision,
    models: vec![
        ChainEntry { model: "nimble".into(), router: Some("ollama".into()),     api_model_id: None, priority: 1 },
        ChainEntry { model: "jev".into(),    router: Some("openrouter".into()), api_model_id: None, priority: 2 },
    ],
    fallback_triggers: vec![FallbackTrigger::ProviderError, FallbackTrigger::Timeout],
};

let req = InferenceRequest {
    capability: Capability::Decision,
    model: None, router: None, chain: Some("decide".into()),
    payload: Payload::Decision {
        state: json!("Order #123 arrived broken; customer wants their money back."),
        questions: DecisionQuestions::from([
            ("refund".to_string(), DecisionQuestion::Noul {
                instructions: json!("Is the customer asking for a refund?"),
                criteria: None,
            }),
        ]),
        images: vec![],      // bare base64, vision decision models only
        keep_alive: None,    // Ollama only
    },
    budget: None, auth: None, panel: None, consensus: None,
    allow_fallback: true, credentials: Default::default(),
    credential_policy: Default::default(), routing: None,
};

let resp = gateway.execute(&req).await?;
if let Some(DecisionAnswer::Noul { noul }) = resp.decisions.as_ref().and_then(|d| d.get("refund")) {
    println!("P(refund) = {noul:.2}");   // a probability of true, not a bool
}
```

- **`confidence`** (on `choice` / `score` answers) is how concentrated the
  probabilities are — **not** whether the answer is right. It is uncalibrated; never
  show it as accuracy or gate on it as if it were.
- **`score`** is the probability-weighted mean of the zero-based level indices
  (`0..=levels-1`), not normalized to 0–1.
- A structurally malformed call (0 or > 64 questions, < 2 `choice`/`score` criteria,
  blank state / names / instructions / option keys) fails up front with
  `GatewayError::InvalidRequest` — no candidate is tried, nothing is retried.
- `execute_stream` refuses `Decision` (`Unsupported`); use `execute`. Panels work.
- Only `ollama` has a default decision model (`nimble`); every other router
  (`openrouter`, `typesafe`, `cloudflare`, `llamacpp`, `sglang`, `laya`) needs one pinned via
  the model's `api_model_id`, else `InvalidRequest`.
- `images` are always bare base64 from you; the adapter encodes them per host —
  verbatim for Ollama, `data:<sniffed mime>;base64,…` for every other host (except `laya`,
  which refuses any image before sending). An image that is not PNG / JPEG / WebP / GIF
  is an `InputRejected` before anything is sent (falls back whatever the triggers).

### Cloudflare Workers AI (`clef`, `clef-flash`)

```rust
use gateway::types::config::{ModelConfig, ModelPricing, RouterConfig};

let builder = GatewayBuilder::new()
    .add_router("cloudflare", RouterConfig {
        adapter: None, // adapter kind (defaults to the router id)
        // The account id is part of every path; the adapter appends /run/@cf/cloudflare/<model>.
        url: "https://api.cloudflare.com/client/v4/accounts/<account_id>/ai".into(),
        api_key_env: Some("CLOUDFLARE_API_TOKEN".into()), // a Workers AI token (Read + Edit)
        api_key: None,
        enabled: true,
        timeout_ms: Some(30_000),
        headers: Default::default(),
    })
    .add_model(ModelConfig {
        id: "clef-flash".into(),
        api_model_id: Some("clef-flash".into()),   // or "clef", or "@cf/cloudflare/clef-flash"
        provider: "cloudflare".into(),
        capabilities: vec![Capability::Decision],
        // REQUIRED to be the real window: Workers AI truncates long state SILENTLY,
        // so the window gate is what keeps a request within it.
        context_window: 65_536,
        max_output_tokens: 1,
        // Input-only pricing: $0.09/M (clef-flash), $0.24/M (clef).
        pricing: Some(ModelPricing { input_per_1k: 0.00009, output_per_1k: 0.0, per_request: None }),
        family: None, catalog: None,
    });
```

Host limits the gateway does not check for you: ≤ 4 images, PNG / JPEG / WebP only;
`choice` 2–255 options, `score` 2–10 levels. A 2xx whose envelope says
`success: false` (or carries no `result`) is a `ProviderError`.

### Self-hosted llama.cpp (`llama-server`)

Needs llama.cpp release b11364+ (nimble) / b11371+ (clef) — Homebrew's formula is too
old — and a GGUF that carries `<arch>.decision.type` + a `systemone` template (else
every call is 501 `This model is not a decision model`). Ollama's `nimble` blob does
**not**; use `ggml-org/Bespoke-Nimble-9B-v3-GGUF`:

```sh
llama-server -m Bespoke-Nimble-9B-v3-Q4_K_M.gguf --alias nimble-v3 --port 8091 -c 8192
```

```rust
let builder = builder
    .add_router("llamacpp", RouterConfig {
        adapter: None, // adapter kind (defaults to the router id)
        url: "http://localhost:8091".into(), // the adapter appends /v1/systemone
        api_key_env: None,                   // keyless unless you started it with --api-key
        api_key: None,
        enabled: true,
        timeout_ms: Some(60_000),
        headers: Default::default(),
    })
    .add_model(ModelConfig {
        id: "nimble-v3".into(), api_model_id: Some("nimble-v3".into()), provider: "llamacpp".into(),
        capabilities: vec![Capability::Decision],
        context_window: 8_192,               // match the server's -c
        max_output_tokens: 1,
        pricing: None, family: None, catalog: None,
    });
```

The response `model` is the server alias and `usage.output_tokens` is always 0. Images
(≤ 8) need a vision model + `--mmproj` (else 501). An `sglang` router is configured
the same way; on SGLang v0.5.21 images are **silently dropped** (images need main,
#42183), and a model name containing `:` is read as a LoRA adapter (400) — use a
colon-free name. vLLM has no `/v1/systemone` and is not supported.

A local `laya-coreml-serve` is configured the same way under the `laya` id:
`url: "http://127.0.0.1:8000"`, `api_model_id: Some("english".into())`, and
`context_window: 512` (1024 for `multilingual` / `typed-decisions`). Keep `LAYA_HOST=127.0.0.1`
(the default `0.0.0.0` has no auth unless `LAYA_API_KEY` is set). Laya ignores images
and silently cuts over-long questions, so the gateway refuses a `laya` decision with
images, or with a question estimated over the checkpoint's head budget (192 tokens
`english`, 256 `multilingual` / `typed-decisions`; a conservative estimate, so about
300 instruction chars fit on `english`), before sending. A 200 with `usage.truncated:
true` or collapsed `usage.options` is refused too. All of these are
`GatewayError::InputRejected`: the chain falls back even with empty `fallback_triggers`,
and they are never retried or counted by the breaker. A misspelled `api_model_id` (Laya
would auto-route it) fails with a `ProviderError`; valid names are `english`, `multilingual`, `typed-decisions`, their aliases, the `convaiinnovations/laya-*` ids, or the server's `LAYA_EXTRA_MODELS` keys (`/health` `loaded` shows only resident checkpoints, not valid names).
Details: `docs/llms/local.md`.

Full reference: `docs/features/inference/capabilities-and-adapters.md#decision-system-one`.
