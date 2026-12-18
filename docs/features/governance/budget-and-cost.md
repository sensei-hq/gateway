---
title: Budget & Cost
doctype: feature
module: governance
status: implemented
source: crates/gateway/src/engine/mod.rs, crates/kernel/src/types/cost.rs
---

# Feature: Budget & Cost Metering

- **Status:** Reference (reflects code as of 2026-07-17)
- **Crate:** `gateway`
- **Primary sources:** `src/budget.rs`, `src/types/cost.rs`, `src/types/config.rs`, `src/types/request.rs`
- **Live wiring:** `src/selection.rs`, `src/types/error.rs`, `src/engine/mod.rs`

---

## 1. How cost metering works today

Cost metering in the gateway is **per-token dollar metering**. Every priced model
carries a `ModelPricing` giving a USD price per 1,000 input tokens and per 1,000
output tokens. From those two rates the gateway computes two kinds of figures:

- **A pre-flight estimate** (`CostEstimate`) — computed *before* a request is sent,
  from the input-token count and the model's *maximum* output-token allowance. This
  is what the request-scoped budget cap is checked against.
- **An actual cost** (`Cost`) — computed *after* a response returns, from the real
  `TokenUsage` (`input_tokens` / `output_tokens`) reported by the provider.

Both use the same linear formula: `tokens / 1000 * price_per_1k`, summed over input
and output, plus the flat `per_request` fee when the model declares one. On top of
per-request metering, a store-backed gateway enforces per-subject and per-caller
quota — requests, tokens and dollars over rolling day/week/month windows, with dollar
limits **held before dispatch** (see the subscription-quota feature doc). There is no
tiering of the per-token rates themselves. (A standalone `Budget` struct with
daily/monthly limits exists in `cost.rs` but is not consulted by the request path;
see §7.)

The currency string is hard-coded to `"USD"` everywhere a cost or estimate is
constructed.

---

## 2. `ModelPricing`

Defined in `src/types/config.rs`. Attached to a model via `ModelConfig.pricing:
Option<ModelPricing>`.

```rust
pub struct ModelPricing {
    pub input_per_1k: f64,              // USD per 1,000 input tokens
    pub output_per_1k: f64,             // USD per 1,000 output tokens
    pub per_request: Option<f64>,       // USD flat fee per request (optional)
    pub cached_input_per_1k: Option<f64>, // USD per 1,000 CACHED input tokens (optional)
    pub cache_write_per_1k: Option<f64>,  // USD per 1,000 cache-WRITE tokens (optional, gh#241)
}
```

- `input_per_1k` / `output_per_1k` are the per-1,000-token rates used by every cost
  calculation.
- `per_request` is an optional flat per-request fee, added by both the budget
  estimate and `actual_cost` (`Cost::from_usage_with_fee_and_cached`).
- `cached_input_per_1k` (gh#203) prices the cached-read portion of `TokenUsage`
  (see §4). When `None`, cached reads bill at the full input rate.
- `cache_write_per_1k` (gh#241) prices cache **writes** (`TokenUsage.cache_write_tokens`)
  when set — some providers bill writes at a premium. When `None`, cache writes bill at
  the full input rate.
- A model with `pricing: None` is **unpriced — unknown, never free**: estimation yields
  no estimate, its cost reports as `None` with basis `Unpriced` (never $0), a
  request-scoped budget or a dollar cap skips it at selection (see §5), and an explicit
  zero price (`input_per_1k: 0.0, output_per_1k: 0.0`, plus any `per_request` fee) is how
  an operator declares a genuinely free local model.

### 2.1 Every value must be finite and non-negative (SP-ROUTE-1.1)

`ModelPricing::validate()` rejects `NaN`, `±inf` and any negative value on
`input_per_1k`/`output_per_1k` and on each optional rate (`per_request`,
`cached_input_per_1k`, `cache_write_per_1k`) when set. The reason is comparison, not arithmetic: a `NaN` estimate makes
the routing comparator intransitive and Rust's `sort_by` **panics** on that,
and a negative rate produces a negative estimate, which `sort: price` puts
**first** — the cheapest slot won by a figure that is not a cost. (The free test
in the default strategy is `cost <= 0.0`, not `== 0.0`, so a negative estimate
outranks even a genuinely free candidate.)

Enforced at three sites, all calling that one function:

- **`Deserialize`** — a config **file** with a bad price fails to load, with an
  error naming the field and the value (`input_per_1k must not be negative, got
  -0.001`). This is the only breaking change of the slice.
- **`collect_validation_errors`** — `GatewayBuilder::build` / `Gateway::try_new`
  / `try_update_config` report `model '<id>' has unusable pricing: <reason>`.
- **`Facade::build`** — the production path **drops** the model and logs at
  `warn`; its signature is unchanged and construction still succeeds. A chain
  entry naming a dropped model then skips as `ModelNotFound`. It drops rather
  than setting `pricing = None` precisely because of the bullet above: `None`
  means free, and free sorts first.

**Two deliberate non-rejections**, so neither reads as an oversight: an explicit
`0.0` stays valid (it is a real price, distinct from `None`, and the two tie
under `sort: price`), and a large finite magnitude such as `1e300` stays valid
(any cap would be an invented threshold, and a prohibitive price is a legitimate
way to park a model at the back of a chain). A `1e300` rate can still overflow
inside `estimate_cost` — that non-finite *result* is fenced by the routing
strategies, which is a different guard from this one.

---

## 3. `estimate_cost`, `filter_by_budget`, `AffordableModel` / `BudgetFilterResult`

These live in `src/budget.rs` as the module's public cost-metering primitives.

### `estimate_cost`

```rust
pub fn estimate_cost(
    pricing: &ModelPricing,
    model_id: &str,
    input_tokens: u32,
    max_output_tokens: u32,
) -> CostEstimate
```

The formula (verbatim from the source):

```text
input_cost  = input_tokens      as f64 * pricing.input_per_1k  / 1000.0
output_cost = max_output_tokens  as f64 * pricing.output_per_1k / 1000.0
estimated   = input_cost + output_cost
```

The returned `CostEstimate` is:

| field       | value                        |
| ----------- | ---------------------------- |
| `estimated` | `input_cost + output_cost`   |
| `minimum`   | `input_cost` (zero output)   |
| `maximum`   | `estimated` (full output)    |
| `currency`  | `"USD"`                      |
| `model`     | `model_id`                   |

Notes:
- The estimate is a **worst-case** figure: it assumes the model emits its full
  `max_output_tokens`. `minimum` is the input-only floor (no output generated);
  `maximum` equals `estimated` because the estimate already assumes maximum output.
- `pricing.per_request` **is** included in the live selection estimate (§5); the
  un-wired `budget.rs` copy in this section still excludes it.
- Worked example (from the module tests, Haiku at `input_per_1k = 0.0008`,
  `output_per_1k = 0.004`, `1000` input / `500` max output tokens):
  `0.0008 + 0.002 = 0.0028` USD.

### `filter_by_budget`

```rust
pub fn filter_by_budget(
    models: &[(String, CostEstimate)],
    budget: f64,
) -> BudgetFilterResult
```

Partitions each `(model, estimate)` pair by comparing `estimate.estimated` against
`budget`:

- **affordable** when `estimate.estimated <= budget` (inclusive — a model priced
  exactly at the budget is affordable).
- **over_budget** otherwise.

Every entry is wrapped in an `AffordableModel` with `within_budget` set accordingly,
then pushed into the matching bucket. An empty input yields two empty buckets.

### `AffordableModel` / `BudgetFilterResult`

```rust
pub struct AffordableModel {
    pub model: String,
    pub cost_estimate: CostEstimate,
    pub within_budget: bool,
}

pub struct BudgetFilterResult {
    pub affordable: Vec<AffordableModel>,
    pub over_budget: Vec<AffordableModel>,
}
```

`within_budget` is `true` for every entry in `affordable` and `false` for every
entry in `over_budget`.

> **Caveat — this module is currently un-wired.** `estimate_cost`, `filter_by_budget`,
> `AffordableModel`, and `BudgetFilterResult` are `pub` (the crate exposes `pub mod
> budget`) but have **no callers inside the crate** outside `budget.rs`'s own tests.
> The live request path enforces the budget through `BudgetGate` in `selection.rs`'s
> gate list (see §5), whose estimate includes the `per_request` fee; the `budget.rs`
> copy above still excludes it. Both copies share the same token arithmetic.

---

## 4. `CostEstimate`, `Cost`, `TokenUsage`

All three are defined in `src/types/cost.rs` and are `Serialize`/`Deserialize`.

### `TokenUsage`

```rust
pub struct TokenUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub total_tokens: u32,
    pub cached_read_tokens: u32,   // input served from the prompt cache (subset of input)
    pub cache_write_tokens: u32,   // input written into the prompt cache (NOT in input)
    pub reasoning_tokens: u32,     // thinking/reasoning tokens, where reported
}
```

The raw token counts reported by a provider. Derives `Default` (all zero). Carried on
`InferenceResponse.usage` and `StreamChunk.usage`. The breakdown fields (gh#203) are
populated where the provider reports them — OpenAI (`prompt_tokens_details.cached_tokens`,
`completion_tokens_details.reasoning_tokens`), Anthropic (`cache_read_input_tokens` /
`cache_creation_input_tokens`), Gemini (`cachedContentTokenCount` / `thoughtsTokenCount`) —
and `0` where it reports nothing (Bedrock's Converse usage shape has no such counts).
`input_tokens` **includes** cached reads on every adapter (Anthropic reports them
separately, so the adapter folds them in); cache writes sit outside `input_tokens`;
reasoning rides inside `output_tokens` where the provider counts it there. Old wire
JSON without the breakdown fields still deserializes (each defaults to `0`).

### `Cost`

```rust
pub struct Cost {
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub total_tokens: u32,
    pub input_cost: f64,
    pub output_cost: f64,
    pub total_cost: f64,
    pub currency: String,
}
```

The **actual** post-response cost. Constructors:

- `Cost::zero()` — all counts and costs `0`, `currency = "USD"`.
- `Cost::from_usage(usage: &TokenUsage, input_per_1k, output_per_1k)` (and
  `from_usage_with_fee`, which adds the flat `per_request` fee):

  ```text
  input_cost  = (usage.input_tokens  as f64 / 1000.0) * input_per_1k
  output_cost = (usage.output_tokens as f64 / 1000.0) * output_per_1k
  total_cost  = input_cost + output_cost
  ```

  Unlike `estimate_cost`, this uses the **actual** `output_tokens`, not a maximum.
  `currency` is `"USD"`.

- `Cost::from_usage_with_cached(usage, input_per_1k, output_per_1k, cached_per_1k)`
  (and `from_usage_with_fee_and_cached`, which adds the fee) — gh#203. Cached reads
  are priced at the cached rate instead of the full input rate:

  ```text
  input_cost = ((input − cached_read) / 1000) * input_per_1k
             + (cached_read / 1000) * cached_per_1k   (saturating sub)
  ```

  A `None` cached rate bills cached reads at the full input rate (the old formula).
  Cache writes (gh#241) bill at `pricing.cache_write_per_1k` when set, else at the full
  input rate, inside the input cost either way.
  The engine passes `pricing.cached_input_per_1k` here for `actual_cost` on both
  the unary and streaming paths.

- `Cost::from_pricing(&usage, &pricing)` (gh#241) — the one costing formula: the
  arithmetic above fed the pricing's own fields (cached reads at
  `cached_input_per_1k` else the input rate, cache writes at `cache_write_per_1k` else
  the input rate, plus `per_request`). The engine prices every served call through it.
- `Cost::flat(fee)` — a cost that is the flat fee alone (`total_cost = fee`, no usage).
  This is how a zero-token-rate model with a `per_request` fee reports a cost with no
  usage at all.
- `request_fee()` — reads the flat part back out of any `Cost`
  (`total_cost − input_cost − output_cost`, rounded to the nano-dollar, never negative).

Carried on `InferenceResponse.actual_cost: Option<Cost>`.

### `CostEstimate`

```rust
pub struct CostEstimate {
    pub estimated: f64,
    pub minimum: f64,
    pub maximum: f64,
    pub currency: String,
    pub model: String,
}
```

The pre-flight estimate produced by `estimate_cost` (§3). Carried on
`InferenceResponse.estimated_cost: Option<CostEstimate>` and on
`SelectedModel.cost_estimate`.

### `CostBasis` and `Attribution` (gh#241)

Every terminal call is classified by **how its cost is known**, and carries that
classification plus the exact amount caps were charged with, on the response, the
stream events, the exhaustion errors and the ledger row alike:

```rust
pub enum CostBasis {
    Priced,     // priced from reported usage (or a flat fee); cost is Some
    Unpriced,   // no pricing configured; cost is None, never reported as zero
    Unmetered,  // token-priced, served, adapter reported no usage
    Presumed,   // failed after dispatch (timeout, mid-stream fault, abandoned)
    Unbilled,   // failed before generation; charged 0
}
```

`Attribution` is the one call's itemized bill — `call_id` (the ledger row's id, the
idempotency key for a debit), `router`, `model`, `api_model_id`, `usage`, `cost`,
`cost_basis`, `cost_estimated`, `charged_usd_micros`, `credential_source`. `cost` is
`None` whenever the cost is unknown (`Unpriced`/`Unmetered`, and `Presumed` without
reported usage); `charged_usd_micros` is what caps were actually charged, which for
`Unmetered`/`Presumed` is the serving candidate's **presumption** (at most the amount
held), and for `Unbilled` is `0`.

The costing rule, by what the adapter reported and how the model is priced:

| Situation | Basis | `cost` | Charged to caps |
|---|---|---|---|
| Usage reported, model priced | `Priced` | priced usage (+ fee) | the cost |
| Zero token rates (± `per_request`), usage or not | `Priced` | the fee alone (`Cost::flat`) | the fee |
| Token-priced, served, no usage reported | `Unmetered` | `None` | the candidate's presumption |
| No pricing configured | `Unpriced` | `None` | skipped under a dollar cap; row `cost_usd: 0.0` |
| Timeout / mid-stream fault / abandoned call | `Presumed` | `None` or a lower bound from reported usage | the presumption |
| Rejected before generation (4xx, 401, 429, no adapter) | `Unbilled` | `None` | `0` |
| Answered with usage, then rejected (`InputRejected` with usage) | `Priced` | priced from that usage | the cost (the walk still falls back) |

There is no silent degradation: an unpriced model is never quietly free, and an
unmetered call is never charged $0 against a dollar cap.

---

## 5. Request-scoped `budget` cap and the `BudgetExceeded` fallback trigger

### The `budget` field

`InferenceRequest` (in `src/types/request.rs`) carries the per-request cap:

```rust
pub struct InferenceRequest {
    // ...
    pub budget: Option<f64>,   // USD ceiling for this request; skipped in JSON when None
}
```

Flow of the value (`src/engine/mod.rs`): the engine estimates input tokens from the
payload (`estimate_input_tokens`) and builds a `SelectionCriteria` carrying
`budget: request.budget` and `input_tokens`. Model selection then does the check.

### Enforcement at selection time

In `src/selection.rs`, `ModelSelectionService` estimates each candidate's cost with
its own private `estimate_cost` method (identical formula to §3, using
`model_config.max_output_tokens` and `criteria.input_tokens.unwrap_or(0)`), then:

```rust
if let (Some(budget), Some(est)) = (criteria.budget, &cost_estimate)
    && est.estimated > budget
{
    // candidate is dropped as a SkippedCandidate:
    //   reason: "over budget (estimated {:.4}, budget {:.4})"
}
```

Consequences:
- A candidate is rejected only when `est.estimated > budget` (strictly over —
  exactly-at-budget passes, matching `filter_by_budget`'s inclusive `<=`).
- A candidate with no `pricing` produces no estimate (`None`): under a request-scoped
  budget `BudgetGate` **skips** it (`SkipReason::UnpricedModel`), and under a dollar cap
  it is withheld (`SkipReason::UnpricedUnderCostCap`, gh#241). With no budget at all it is admitted — unknown price is not a reason to refuse a call nobody capped.
- When `request.budget` is `None`, no candidate is ever skipped for cost.
- Over-budget candidates surface as `SkippedCandidate { reason: "over budget …" }` in
  the `SelectionResult.skipped` diagnostics — they are **filtered out**, not surfaced
  as an error.

### The `BudgetExceeded` fallback trigger

Two related definitions exist:

- `FallbackTrigger::BudgetExceeded` (in `src/types/config.rs`, serialized as
  `"budget_exceeded"`) — a variant a `FallbackChainConfig.fallback_triggers` list may
  include.
- `GatewayError::BudgetExceeded { estimated: f64, remaining: f64 }` (in
  `src/types/error.rs`) — an error variant. `GatewayError::should_trigger_fallback`
  maps it to a fallback **only** when the chain's triggers contain
  `FallbackTrigger::BudgetExceeded`. It is **not** `is_retryable`.

> **Surprise — the `BudgetExceeded` error is defined and plumbed but never raised.**
> Across the whole repository, `GatewayError::BudgetExceeded { .. }` is constructed
> only inside unit tests (`error.rs`). No production code path emits it: the live
> selection path handles an over-budget candidate by **skipping** it (§ above), not by
> returning `BudgetExceeded`. So the "budget exceeded ⇒ fallback" routing exists and is
> unit-tested, but is presently dormant — the actual budget cap is enforced purely by
> candidate filtering during selection.

---

## 6. End-to-end summary

1. Caller sets `InferenceRequest.budget = Some(x)` (USD).
2. Engine estimates input tokens and passes `budget` + `input_tokens` into
   `SelectionCriteria`.
3. For each candidate, selection estimates `estimated = input_cost + output_cost`
   (worst-case, full max output). Priced candidates with `estimated > budget` are
   skipped; unpriced candidates pass as free.
4. On response, the actual `Cost` is computed from real `TokenUsage` via
   `Cost::from_usage` and returned on `InferenceResponse.actual_cost`; the pre-flight
   `CostEstimate` is returned on `estimated_cost`.

---

## 7. Implementation notes & caveats

- **Duplicated `estimate_cost`.** `budget.rs::estimate_cost` (free function, §3) and
  `selection.rs::estimate_cost` (private method, §5) share the token arithmetic but
  differ on the fee: the live selection copy includes `per_request` (in both `estimated`
  and `minimum`), the `budget.rs` copy excludes it. The engine enforces through
  `BudgetGate` over the selection copy; the `budget.rs` module (and its
  `filter_by_budget` / `AffordableModel` / `BudgetFilterResult`) currently has no
  in-crate callers.
- **`ModelPricing.per_request` is charged everywhere.** The live estimate, `actual_cost`
  (via `Cost::from_pricing`), dollar holds and the flat-priced `Cost::flat` path all add
  the fee; it prices media/TTS/image models whose responses carry no usage.
- **`maximum` carries no extra information.** In every `CostEstimate` produced today,
  `maximum == estimated`, because the estimate already assumes full output.
- **`Budget` struct is not request-scoped state.** `cost.rs` defines
  `Budget { daily_limit: f64, monthly_limit: f64, alert_threshold: f32 }`
  (defaults `5.0` / `50.0` / `0.8`), but it is not read by the request path, the
  selection path, or the `budget.rs` functions. It is a standalone config-shaped type,
  distinct from the request-scoped `budget: Option<f64>` cap.
- **`BudgetExceeded` is dormant.** See §5 — defined and wired for fallback routing, but
  never constructed outside tests.

---

## 8. Future work (NOT YET IMPLEMENTED)

> Superseded: the subscription/quota metering sketched here has **shipped** — see the
> subscription-quota feature doc for tier quotas, per-caller caps (`CallerCaps`),
> `require_auth`, dollar holds and the hard-cap contract that run alongside the
> per-request budget cap above. The standalone `Budget` struct in §7 remains unwired;
> it is not the quota mechanism.

## Scenarios

```gherkin
Feature: Budget & cost
  Scenario: An over-budget candidate is skipped at selection
    Given a request budget below a model's estimated cost
    Then that model is a SkippedCandidate
  Scenario: Actual cost is computed from usage and pricing
    Given a successful call with token usage and model pricing
    Then actual_cost = usage × pricing is attached to the response
```
