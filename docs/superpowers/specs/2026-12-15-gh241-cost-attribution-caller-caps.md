# Spec: per-request cost attribution and caller budget caps (gateway #241)

Target: `sensei-hq/gateway` at `e374e4b` (workspace v0.16.0), landing under `## Unreleased` and shipping as 0.17.0 (breaking, pre-1.0 minor). Checkout: `/Users/Jerry/Developer/gateway-239-241`.

Revision 2, after review. Nothing was built or run to write this spec. Every file and line cited was read in source at that commit, and every count comes from `rg --no-ignore -g '!target'` at that commit. Claims that only a build can confirm are marked "unverified". Findings that were wrong, or accepted in a different form, are in the appendix.

## 1. Problem and scope

### 1.1 What the issue needs

1. Every model call returns one itemized attribution value (model, provider, tokens, cost), on success and on failure, unary and streaming, for every adapter. This includes local and in-process adapters, where the cost is zero but still recorded.
2. Optional per-caller, per-window budget caps enforced in the gateway before spend, with a typed refusal.
3. Attribution on failed and rejected calls, so the consumer's wallet can keep them free to the user.

### 1.2 What already exists and is reused

- `InferenceResponse.{model, usage, estimated_cost, actual_cost, attempts}` and one ledger row (`InferenceCall`) per terminal call.
- Operator `ModelPricing` and `CostEstimate { estimated, minimum, maximum }`, computed at selection for every priced candidate. `maximum` is assigned `estimated` (`crates/gateway/src/selection.rs:383-391`), so the two are one figure today.
- `AuthContext`, `QuotaLimit { unit, window, limit }`, and `GatewayStore::{reserve, commit, release}`.
- `GatewayError::QuotaExceeded`, which is a hard stop: never a fallback trigger, never retryable.
- The fail-closed check when limits are configured without a store.
- `SkipReason::UnpricedModel` and the `BudgetGate` precedent: an unpriced candidate is skipped, not refused (`crates/gateway/src/gates/budget.rs:50`).
- The orchestrator's micro-dollar ledger arithmetic (`ceil_micro`, `cost_micro_usd`), money clamp (`MoneyRates`), and per-task run scope (`orchestrator::metering::current_run`).
- The store conformance convention of `crates/orchestrator-testkit`: functions over the trait object that panic naming the failed clause.

### 1.3 Gaps this spec closes (all verified in source)

| # | Gap | Where |
|---|---|---|
| G0 | A request with both `chain` and `model` is selected, priced and recorded at the chain candidate while `request.model` is sent to the provider. On a direct call the registry id is sent instead of the resolved `api_model_id`. A dollar cap and an attribution built on the candidate are both wrong for such a request. | `crates/gateway/src/selection.rs:448`; `crates/gateway/src/engine/execute.rs:428-432`; `crates/gateway/src/engine/stream.rs:210-214`; `docs/features/routing/routing-and-selection.md:331-336` |
| G1 | No single attribution value. The ledger row id is not on the response. | `crates/kernel/src/types/request.rs:824-907` |
| G2 | On the unary path, cost is absent whenever usage is missing, even for a model priced at zero or by flat fee. The row then records `cost_usd: 0.0`. Affects local adapters, TTS, image, video, STT, Gemini embeddings. | `crates/gateway/src/engine/execute.rs:535-548,591` |
| G2s | On the streaming success path a usage-less stream is priced from default zero tokens, so `Done.cost` and the row's `cost_usd` equal the model's `per_request` fee (0.0 when there is none). | `crates/gateway/src/engine/stream.rs:506,548-562` |
| G3 | `StreamEvent::Done` carries only a scalar `cost` (0.0 for an unpriced model, the fee alone for a usage-less priced one). `StreamEvent::Error` carries nothing, even on a mid-stream death the engine has just costed. | `crates/gateway/src/engine/stream.rs:433-501,548-632` |
| G4 | Unary exhaustion that aggregates to `AllGated` discards the attempts. No error names the failed ledger row. | `crates/gateway/src/engine/execute.rs:376-381` |
| G5 | A dollar cap has a pre-call delta of 0, so it engages only after recorded spend crosses the line. Concurrent calls all pass. | `crates/gateway/src/engine/util.rs:99-105` |
| G6 | Dollar usage is rounded per call to whole milli-USD. A loop of calls under $0.0005 never moves a dollar cap. | `crates/gateway/src/store.rs:279,341`; `crates/gateway/src/engine/mod.rs:1293` |
| G7 | Unpriced calls, and usage-less unary calls, accrue $0 against a dollar cap. | same sites as G2 |
| G8 | The reservation is committed even when the row write failed or timed out, so spend vanishes on store faults. A row that lands after the 2 s write budget is not tied to its hold. | `crates/gateway/src/engine/mod.rs:880-886`; `crates/gateway/src/engine/stream.rs:826-861` |
| G8b | The default `reserve` holds nothing and the default `commit`/`release` are no-ops. Every invariant about holds is therefore false for a store that does not override `reserve`. Only `InMemoryStore` does. | `crates/gateway/src/store.rs:164-228,285` |
| G9 | Limits are per tier label and keyed on one `subject_id`, documented as the team or tenant. There is no per-caller amount and no per-caller key. | `crates/gateway/src/engine/mod.rs:1046-1063`; `crates/kernel/src/types/request.rs:466-472` |
| G10 | `Gateway::execute_consensus_addressed` drops the caller's `auth`: every leg is built with `auth: None`. A consensus also swallows per-leg errors: an all-refused debate becomes a retryable `ProviderError`, and a refusal at the synthesizer or judge drops the responses of legs already paid. | `crates/gateway/src/engine/consensus.rs:66-73,83,96,152-170`; `crates/gateway/src/consensus.rs:62-98`; `crates/gateway/src/engine/panel.rs:34-44` |
| G11 | The orchestrator sends `auth: None` on every gateway call. Builders: `support.rs:710` (`build_request`), `support.rs:774` (`build_chat_request_with_correlation`), `dispatch.rs:2853` (selector `complete`), `dispatch.rs:2981` (selector `choose`). All four reach the gateway through the only two call sites, `dispatch.rs:1302` (`execute`) and `dispatch.rs:1467` (`execute_stream`). | `crates/orchestrator/src/executor/{support,dispatch}.rs` |
| G12 | An anonymous request skips all caps, with no way for an operator to forbid it. | `crates/gateway/src/engine/mod.rs:1042-1044` |
| G13 | `QuotaExceeded` cannot explain a refusal made while `used < limit`, and cannot say which metering key refused. | `crates/kernel/src/types/error.rs:84-92` |
| G14 | Reported usage under-counts what providers bill. Anthropic cache writes are unpriced. Gemini thinking tokens sit outside `output_tokens` and are unpriced. The Anthropic stream ignores `message_start`, so streamed input tokens are 0. A host that answers 200 and is then rejected by the adapter has its usage discarded. | `crates/kernel/src/types/cost.rs:90-92,110-128`; `crates/cloud-providers/src/anthropic/convert.rs:456-470,622`; `crates/cloud-providers/src/gemini.rs:580-594`; `crates/cloud-providers/src/systemone/mod.rs:438-490` |
| G15 | The orchestrator's streamed agent turn rebuilds its response from `Done.cost`, so an unpriced model's unknown cost is metered as $0 where the unary path refuses `Uncosted`. The stream error mapping has no slot for attribution. | `crates/orchestrator/src/executor/dispatch.rs:1549-1551,1590-1602,635-652` |
| G16 | A call abandoned after dispatch (a dropped stream, a cancelled `execute` future) records no row. | `crates/gateway/src/engine/{execute,stream}.rs` (no drop handling) |

### 1.4 In scope

- The model that is priced is the model that is sent.
- One `Attribution` type on four surfaces: the unary response, `StreamEvent::Done`, `StreamEvent::Error`, and the exhaustion errors.
- One costing rule in the engine, with a typed `CostBasis`, and one charged amount per call written by the engine.
- Usage completeness in the adapters named in G14.
- Micro-USD usage accounting.
- A pre-call cost hold for dollar caps, on stores that enforce hard caps. A dollar cap on any other store is refused.
- Hold lifetime: a hold is ended by the row that names it, by `release`, or by expiry.
- Abandoned calls settle as rows.
- Per-caller caps with their own metering key, beside the tenant subject.
- An operator switch `require_auth`.
- Caller propagation through consensus, purpose workflows and the orchestrator.
- A store conformance suite.
- Token counts from llama.cpp chat.

### 1.5 Explicitly out of scope

- A void, credit or "billable" flag API. "Free to the user" is the consumer's wallet decision, made from the attribution it receives (see Q1).
- More than two metering keys per call. A call is metered against the subject (tenant) and at most one caller.
- Hour or calendar windows, and reset instants on the error.
- Per-unit media pricing (per image, per second, per character). Only the flat `per_request` fee is supported.
- Per-attempt attribution beyond `Attempt.{tokens, cost}`. Non-terminal attempts get no `call_id`, no `CostBasis` and no row. Their charge is folded into the terminal row (§2.9).
- A provider that bills a request it answered with an error. This is not observable and is recorded `Unbilled`.
- A workflow-level reservation covering all legs of a consensus (Q16).
- `ExecutionTrace` and observer parity on the streaming path.
- Structured fields on `WireError`.
- The dormant `GatewayError::BudgetExceeded`, kernel `Budget`, and `gateway::budget::*`.
- The `ModelNotReady`-after-attempts path, which records no row (unchanged; its hold is released).
- A pre-call hold for `OutputTokens` (stays soft).
- Hard enforcement of `Requests` and token limits on stores that do not enforce hard caps (unchanged, soft, documented).
- Changing `InferenceCall.error_type`, which keeps the error's message text (see I1).
- Credential propagation through consensus legs and the streaming bearer-slot difference. These belong to #240. The `inherit_caller` helper in S18 is the single place #240 extends.
- Any price table. The library ships no provider prices. The one catalog edit in S14 declares the demo local model's explicit zero.

## 2. Public API changes

House convention is followed: no `#[non_exhaustive]` on these types, new serde fields are `#[serde(default, skip_serializing_if = ...)]`, and `GatewayStore` gains no new required methods. Additive fields on literal-constructed structs and variants are compile breaks. This is the repo's established practice (`finish_reason`, `routing`, `resume_after`, `run_id`). Each break is listed in `docs/llms/upgrading.md` with its one-line fix.

### 2.1 `crates/kernel/src/types/cost.rs`

`Cost` gains no field.

```rust
impl Cost {
    /// A cost that is the flat fee alone (zero tokens). `Cost::flat(0.0)` equals `Cost::zero()`.
    pub fn flat(request_fee: f64) -> Self;
    /// The flat per-request part: `total_cost - input_cost - output_cost`, rounded to the
    /// nano-dollar so float noise reads as 0.0, never negative.
    pub fn request_fee(&self) -> f64;
    /// The one costing formula: usage priced by an operator's `ModelPricing`.
    /// `input_cost` covers fresh input, cached reads (at `cached_input_per_1k`, else the input
    /// rate) and cache writes (at `cache_write_per_1k` once S3d lands, else the input rate).
    /// `output_cost` covers `output_tokens`, which includes thinking on every adapter.
    pub fn from_pricing(usage: &TokenUsage, pricing: &ModelPricing) -> Self;
}

/// How far a call's reported cost can be trusted, and what a cap was charged for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostBasis {
    /// Computed from operator pricing and the usage the provider reported, or a flat fee.
    /// As exact as the reported usage. `cost` is `Some`.
    Priced,
    /// The model has no pricing configured. Cost is unknown and is never reported as zero.
    Unpriced,
    /// Token-priced model, call served, adapter reported no usage. Cost is unknown;
    /// caps are charged the serving candidate's presumption (§2.9).
    Unmetered,
    /// The attempt failed after dispatch and whether the provider billed is unknowable
    /// (a timeout, a fault after a stream started, an abandoned call). Caps are charged the
    /// candidate's presumption. `cost`, when present, prices the usage that was reported
    /// before the failure and is a lower bound.
    Presumed,
    /// The attempt failed before any generation could be billed, and reported no usage.
    /// Nothing is charged and no cost is reported.
    Unbilled,
}

/// One call's itemized attribution: the response-side projection of its ledger row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attribution {
    /// Equals `InferenceCall::id` of the row recorded for this call. Generated once per call,
    /// whether or not a store is attached. Use it as the idempotency key for a debit.
    pub call_id: uuid::Uuid,
    /// The router that served the call: the configured endpoint that was called and that
    /// bills. This is the issue's "provider". It is the chain entry's router when the entry
    /// overrides the model's default (`Attempt::adapter` and `InferenceCall::adapter` carry
    /// the same value).
    pub router: String,
    /// Config model id.
    pub model: String,
    /// The model id that was dispatched to the provider.
    pub api_model_id: String,
    /// `None` means the adapter reported none. It is never fabricated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    pub cost_basis: CostBasis,
    /// The selection-time estimate in USD (`CostEstimate::estimated`). `None` for an unpriced model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_estimated: Option<f64>,
    /// What this call charged against dollar caps, in micro-USD, rounded up. Includes earlier
    /// attempts of the same call that were charged. Computed once by the engine; equals
    /// `InferenceCall::charged_usd_micros` of the row.
    pub charged_usd_micros: u64,
}

/// Round a micro-dollar figure up to an integer, ignoring float noise below a nano-dollar:
/// `((micro * 1000.0).round() / 1000.0).ceil()`. NaN, infinity and negative input return
/// `u64::MAX`: a figure that cannot be trusted never reads as free.
pub fn ceil_micros(micro_usd: f64) -> u64;

/// `ceil_micros(usd * 1e6)`.
pub fn usd_to_micros_ceil(usd: f64) -> u64;
```

- `ceil_micros` takes micro-dollars, the unit of the orchestrator's existing `ceil_micro` (`crates/orchestrator/src/executor/content.rs:74-76`), which becomes `kernel::types::cost::ceil_micros(micro)` with no unit conversion. Its four callers (`content.rs:56`, `dispatch.rs:260,267,288`) pass micro-dollar floats and are untouched.
- Behaviour change of `ceil_micro`: NaN gave 0 (`NaN as u64`) and a negative gave 0; both give `u64::MAX` now. No caller can pass either with validated prices. `cost_micro_usd` (`content.rs:49-59`) keeps returning `None` for a non-USD, non-finite or negative total.
- Charged micros are always summed with `saturating_add`, because the sentinel is `u64::MAX`.
- The `TokenUsage` doc changes: `reasoning_tokens` is a subset of `output_tokens` on every adapter (S3a), and `cache_write_tokens` is priced (S3c).
- The existing `Cost::from_usage*` constructors stay and share one body with `from_pricing`. Their one arithmetic change is that cache writes are priced at the input rate.

### 2.2 `crates/kernel/src/types/config.rs`

```rust
impl ModelPricing {
    /// True when no token-denominated rate is non-zero (`input_per_1k`, `output_per_1k`,
    /// `cached_input_per_1k` when set, `cache_write_per_1k` when set). The cost is then the
    /// flat `per_request` fee and needs no usage.
    pub fn is_flat(&self) -> bool;
}

pub struct ModelPricing {
    // ...existing fields unchanged...
    /// USD per 1,000 tokens written into the provider's prompt cache. `None` prices cache
    /// writes at `input_per_1k`. Finite and `>= 0` when set. (S3d, separable.)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_per_1k: Option<f64>,
}

pub struct ConstraintsConfig {
    #[serde(default)]
    pub tiers: HashMap<String, TierConstraints>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<TierConstraints>,
    /// When true, a request without `auth` is refused before selection
    /// (`GatewayError::InvalidRequest`). It requires an identity, not a cap: an identified
    /// caller whose tier resolves to no limits is still served unmetered. Default false.
    #[serde(default)]
    pub require_auth: bool,
}
```

- `cache_write_per_1k` is a compile break for `ModelPricing { .. }` literals: 41 in-repo across 12 files. It is its own slice so the sweep is one commit. `ModelPricingRaw` and `validate` gain the field.
- `require_auth` is a compile break for full `ConstraintsConfig { .. }` literals: `crates/gateway/src/engine/tests.rs` ×10 (lines 751, 794, 812, 836, 866, 906, 929, 959, 1062, 6900), `crates/gateway/src/config.rs:325`, `crates/kernel/src/types/config.rs:935`. `ConstraintsConfig` derives `Default`, so the fix is `..Default::default()`.
- Old config files load unchanged.

### 2.3 `crates/kernel/src/types/request.rs`

```rust
/// A per-caller cap: limits metered against the caller's own key, beside the subject's.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallerCap {
    /// The caller (user) the limits are metered against. Opaque id, never a token.
    pub id: Uuid,
    /// Enforced in addition to the subject's tier limits. Every limit must pass.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<QuotaLimit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthContext {
    /// Subject (team/tenant) the call is metered and tier-quota-checked against. Unchanged.
    pub subject_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    /// The individual caller and their own limits. Tier limits are still checked against
    /// `subject_id`, so a caller cap can only add restrictions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<CallerCap>,
}

impl AuthContext {
    pub fn new(subject_id: Uuid) -> Self;                     // no tier, no caller
    pub fn with_tier(self, tier: impl Into<String>) -> Self;
    pub fn with_caller(self, id: Uuid, limits: Vec<QuotaLimit>) -> Self;
}
```

- `caller` is a compile break for `AuthContext { subject_id, tier }` literals: `crates/gateway/src/engine/tests.rs:731,6926,8550`, `crates/kernel/src/types/request.rs:2355`, and three docs (`docs/features/governance/subscription-quota.md:77`, `docs/design/subscription-quota-auth.md:133`, `docs/llms/recipes.md:194`). The fix is `AuthContext::new(id).with_tier(..)`.
- `Default` is deliberately not derived, because a nil subject is a footgun.
- Wire JSON for an `AuthContext` without a caller is byte-identical.

```rust
pub struct InferenceResponse {
    // ...existing fields unchanged...
    /// `Some` on every `Ok` returned by `Gateway::execute`. `None` only on values built outside
    /// the engine or deserialized from JSON written before this field existed. Boxed for the
    /// same stack-size reason as `routing` (see the note on that field).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<Box<Attribution>>,
}
```

- This is a compile break for full `InferenceResponse { .. }` literals. There are 9:
  - `crates/gateway/src/dispatch.rs:25` (`empty_response`; the eight `from_*_response` builders end `..empty_response()` and do not break)
  - `crates/gateway/src/consensus.rs:107` (test)
  - `crates/kernel/src/types/request.rs:1294, 1361, 1809, 1840, 1943, 2075` (tests)
  - `crates/orchestrator/src/executor/dispatch.rs:1605` (production, `drain_stream`)
- Engine-produced JSON gains an `"attribution"` key. Old JSON still deserializes.
- `actual_cost` keeps its meaning and equals `attribution.cost` on every engine-produced response, streamed agent turns included (S8).

```rust
pub enum StreamEvent {
    // Chunk, ProviderSwitch: unchanged.
    Done {
        model: String,                      // equals attribution.model
        routing: Option<crate::types::trace::RoutingDecision>,
        attribution: Box<Attribution>,
    },
    Error {
        code: String,
        message: String,
        resume_after: Option<chrono::DateTime<chrono::Utc>>,
        /// `Some` when the terminal error follows at least one attempt: the attribution of
        /// the failed call. `None` when no attempt was made.
        attribution: Option<Box<Attribution>>,
    },
}
```

- `Done.tokens` and `Done.cost` are removed. They are zeros when unknown, which is the ambiguity G3 and G15 describe, and `Done` is already a compile break in this release. Read `attribution.usage` and `attribution.cost`.
- Both variants break constructors and patterns without `..`. In-repo `StreamEvent::Done {` sites: `crates/gateway/src/engine/stream.rs` ×1, `crates/gateway/src/engine/tests.rs` ×20, `crates/kernel/src/types/request.rs` ×2, `crates/orchestrator/src/executor/dispatch.rs` ×1.
- `attribution` is boxed to match the `InferenceResponse.routing` precedent (`request.rs:895-900`): these values ride deep nested futures. Whether an unboxed field would also trip `clippy::large_enum_variant` is unverified and is not the stated reason.

### 2.4 `crates/kernel/src/types/error.rs`

```rust
QuotaExceeded {
    /// The metering key that refused: the subject, or the caller.
    subject: Uuid,
    unit: MeterUnit,
    window: Window,
    limit: u64,
    used: u64,
    /// What this call asked to hold, in `unit`. A refusal with `used < limit` means
    /// `used + requested > limit`. `requested > limit` can never be admitted.
    requested: u64,
},
InputRejected {
    adapter: String,
    message: String,
    /// Usage the host reported for a response the adapter then rejected. `None` when the
    /// rejection happened before any response.
    usage: Option<TokenUsage>,
},
AllAttemptsFailed {
    attempts: usize,
    errors: String,
    attempts_detail: Vec<Attempt>,
    retryable: bool,
    attribution: Option<Box<Attribution>>,
},
AllGated {
    resume_after: Option<DateTime<Utc>>,
    skipped: Vec<String>,
    human_action: Option<HumanAction>,
    /// The attempts the walk made before every candidate turned out gated. Empty when
    /// selection admitted nothing.
    attempts_detail: Vec<Attempt>,
    attribution: Option<Box<Attribution>>,
},
/// A multi-leg workflow (consensus, purpose) stopped after at least one leg was served.
/// `source` is the error that stopped it. `served` holds the attributions of the legs that
/// were served and charged before it. Never built with an empty `served`: a workflow that
/// fails before any leg is served returns the source error itself.
WorkflowAborted {
    source: Box<GatewayError>,
    served: Vec<Attribution>,
},

pub enum HumanAction {
    // ...existing variants...
    /// Every remaining candidate has no pricing and the caller is dollar-capped. Declare
    /// pricing for the model (an explicit zero for a free one).
    DeclarePricing,
}

impl GatewayError {
    /// The failed call's attribution, when an attempt was made and a failed call was built.
    /// `None` means no attempt was made and no ledger row exists for this error.
    /// For `WorkflowAborted`, the source's.
    pub fn attribution(&self) -> Option<&Attribution>;
    /// Attributions of legs served before a workflow stopped. Empty for every other variant.
    pub fn served_attributions(&self) -> &[Attribution];
}
```

- The `QuotaExceeded` `Display` does not print `subject`. It has two forms:
  - `requested <= limit`: `quota exceeded: {used} of {limit} {unit:?} used in this {window:?}; this call needs {requested}`
  - `requested > limit`: `quota cannot admit this call: it needs {requested} {unit:?} and the {window:?} limit is {limit}`
- `QuotaExceeded` constructors: `crates/gateway/src/store.rs:192` and `:401`. Field-exhaustive patterns: `crates/gateway/src/engine/tests.rs:772` and `:6933`. Any consumer `reserve` override that constructs it also breaks.
- `InputRejected` constructors that need `usage: None`: 29 lines name its fields across `crates/cloud-providers/src/systemone/{mod,laya}.rs`, `crates/cloud-providers/tests/{systemone_mock,cloudflare_mock}.rs`, `crates/decision-bench/src/run.rs`, `crates/gateway/src/{facade.rs,engine/{tests,decision_tests,util}.rs}`, `crates/kernel/src/types/error.rs`, `crates/orchestrator/src/executor/support.rs`.
- `WorkflowAborted`: `is_retryable`, `error_code`, `stream_error_code` and the wire code delegate to `source`; `should_trigger_fallback` is false. It needs a row in `docs/features/routing/fallback-chains.md` (§8).
- The other `is_retryable`, `should_trigger_fallback`, `error_code` and `stream_error_code` arms already match with `{ .. }`.

### 2.5 `crates/gateway/src/store.rs`

```rust
pub struct InferenceCall {
    // ...existing fields unchanged...
    /// How `cost_usd` was arrived at. `None` on rows written before this field existed or
    /// built by a consumer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_basis: Option<CostBasis>,
    /// What this row charges against dollar caps, in micro-USD. Written by the engine.
    /// `None` on older rows and consumer-built rows; `charged_micros()` then derives it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charged_usd_micros: Option<u64>,
    /// The caller the call is also metered against (`AuthContext::caller`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_id: Option<Uuid>,
    /// The reservations this row settles. Inserting the row ends each hold it names.
    /// A store need not persist this column.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reservations: Vec<Uuid>,
}

impl InferenceCall {
    /// `charged_usd_micros`, else `usd_to_micros_ceil(cost_usd)` for a row that predates it.
    pub fn charged_micros(&self) -> u64;
}

pub struct UsageTotals {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    /// Renamed from `cost_usd_millis`. The saturating sum of each row's `charged_micros()`.
    pub cost_usd_micros: u64,
}

pub trait GatewayStore {
    // ...existing methods unchanged...
    /// True when this store implements the hard-cap contract below. DEFAULT: false.
    fn enforces_hard_caps(&self) -> bool { false }
}

impl InMemoryStore {
    /// Stop counting a hold that nothing ended once it is this old (and never later than
    /// the end of its window). Default: no TTL, a hold counts until its window passes.
    pub fn with_hold_ttl(self, ttl: std::time::Duration) -> Self;
}
```

- `InferenceCall` row literals break (in-repo: engine ×5, `engine/tests.rs` ×3, `store.rs` ×3). Consumers that build their own rows add `cost_basis: None, charged_usd_micros: None, caller_id: None, reservations: Vec::new()`.
- The `UsageTotals` rename is a deliberate hard break. An implementor that silently kept per-call milli rounding would keep G6 open. Only `crates/gateway/src/catalog/tiers.rs:860` names the field outside `store.rs`, `engine/mod.rs:1293`, `engine/util.rs:88` and tests.
- Stores sum one integer. No implementor re-derives the costing rule. In SQL: `sum(coalesce(charged_usd_micros, ceil(cost_usd * 1e6)))`. The fallback applies only to rows written before 0.17.
- `MeterUnit::CostUsdMillis` and the config spelling `cost_usd_millis` are unchanged. Limits and holds stay in milli-USD; recorded usage converts with `cost_usd_micros.div_ceil(1000)` at comparison time.
- `GatewayStore` has no signature changes.

**The hard-cap contract.** A store returns `true` from `enforces_hard_caps` only if all of these hold:

1. `reserve` is an atomic check-and-hold. Concurrent reserves for one key cannot jointly pass a limit.
2. `reserve` and `get_usage_since` count a row for key `k` when `k` equals the row's `subject_id` or its `caller_id`.
3. A hold counts as used until one of: a row naming it in `reservations` is inserted; `commit` or `release` is called for it; it reaches `held_at + window` for the limit being checked; it reaches the store's configured hold TTL.
4. Inserting a row that names a hold ends that hold in the same atomic step, so the hold and the row are never both counted. A later `commit` for it is a no-op.
5. `commit` and `release` are idempotent.
6. A refusal is `QuotaExceeded` carrying the key it was called with as `subject`, and the delta as `requested`.

The engine refuses a `CostUsdMillis` limit and any caller limit on a store that returns `false` (§4). `Requests` and token limits on the subject keep working on such a store exactly as today (soft). The "TTL + sweep" seam comment (`store.rs:146-151`) is replaced by clauses 3 and 4.

### 2.6 `crates/gateway/src/store_conformance.rs` (new, behind cargo feature `conformance`)

This follows the `orchestrator-testkit` convention: each function takes the trait object and panics naming the clause that failed.

```rust
/// Usage accounting: sub-milli rows accumulate, `charged_usd_micros` is what is summed,
/// rows without it charge `ceil(cost_usd)`, subjects, callers and windows are isolated.
/// For every store.
pub async fn usage_accounting(store: &dyn GatewayStore);
/// The hard-cap contract, clauses 1, 2, 4, 5, 6. For stores whose `enforces_hard_caps` is true.
pub async fn hard_caps(store: std::sync::Arc<dyn GatewayStore>);
/// Clause 3: an un-ended hold counts, stops counting for a `Day` limit once older than a
/// day while still counting for a `Month` limit, and stops counting past `ttl` when the
/// store was built with one. `backdate` moves the holds of a key into the past; the
/// consumer implements it against its own hold storage (an UPDATE on a holds table).
pub async fn holds_expire<F, Fut>(store: std::sync::Arc<dyn GatewayStore>,
    ttl: Option<std::time::Duration>, backdate: F)
where F: Fn(Uuid, chrono::Duration) -> Fut, Fut: std::future::Future<Output = ()>;
```

It is a feature, not a new crate, for three reasons. The module needs `GatewayStore` from this crate. `crates/orchestrator/Cargo.toml:15` (`test-support`) is the precedent for a dev-only feature. A fifteenth crate would trip `docs_sync::readme_covers_all_crates` and the literal "Fourteen crates" assertion on `site/src/lib/data.ts`. With the feature off the module is not compiled, so it is neither in production builds nor inside the `cargo llvm-cov -p sensei-gateway --fail-under-lines 80` gate. `InMemoryStore::backdate_holds` is `#[cfg(any(test, feature = "conformance"))]`.

### 2.7 Orchestrator (`crates/orchestrator/src/executor/mod.rs`)

```rust
/// Who a run's model calls are metered against. One `Executor` drives many runs, so the
/// caller is resolved per run, at dispatch.
#[async_trait::async_trait]
pub trait CallerResolver: Send + Sync {
    /// The caller for `run`. `Ok(None)` dispatches without identity (refused by the
    /// gateway under `require_auth`). `Err` fails the node; nothing is dispatched.
    async fn caller(&self, run: RunId) -> Result<Option<AuthContext>, OrchestratorError>;
}

impl Executor {
    pub fn with_caller_resolver(mut self, resolver: Arc<dyn CallerResolver>) -> Self;
}
```

- There is no `with_caller`. `Scheduler` owns a single `Executor` by value and drives arbitrary runs through it (`crates/orchestrator/src/scheduler.rs`, `submit_with_budget` and `tick`), so a per-executor caller would charge every run to one subject.
- It is a resolver and not a `RunStarted` field for three reasons. `orchestrator-core` depends on nothing else in the workspace, so journaling `AuthContext` would need mirror types for `QuotaLimit`, `MeterUnit` and `Window`. Limits frozen at submit would outlive a cap the operator lowered during a paused run. The journal format stays untouched.
- It is independent of `Executor::with_issuer` / `RunStarted.issuer` (`executor/mod.rs:1391`). The issuer is a `Principal { id: String, role }` that decides who may answer a human gate. The caller is a metering identity (`Uuid` subject, tier, caller cap). A consumer's resolver may derive one from the other.

### 2.8 Local providers (`crates/local-providers/src/adapters/llama_cpp/mod.rs`)

```rust
/// Like `generate_with_finish`, plus the token counts of this generation.
pub fn generate_with_usage(&self, messages: &[Message], system: Option<&str>,
    max_tokens: Option<u32>, temperature: Option<f32>)
    -> Result<(String, FinishReason, TokenUsage), GatewayError>;
```

`generate_with_finish` stays and delegates, so there is no break.

### 2.9 Crate-private shape (named so slices agree)

New file `crates/gateway/src/engine/attribution.rs`:

```rust
pub(super) enum Billing { NotBilled, Unknown }
pub(super) enum Outcome { Served, Failed(Billing) }
/// `Unknown` for `Timeout`, for `Network(e)` when `!e.is_connect()`, and (passed directly by
/// the caller) for a fault after a stream was acquired and for an abandoned call.
/// `NotBilled` for everything else, including the no-adapter path.
pub(super) fn billing_of(err: &GatewayError) -> Billing;
/// (cost, basis, charged micros) for one attempt. `presumption` is the candidate's own
/// hold figure in USD (below); `None` for an unpriced candidate.
pub(super) fn cost_of(pricing: Option<&ModelPricing>, usage: Option<&TokenUsage>,
    outcome: Outcome, presumption: Option<f64>) -> (Option<Cost>, CostBasis, u64);
pub(super) fn attribute(call_id: Uuid, candidate: &SelectedModel, dispatched_model: &str,
    usage: Option<&TokenUsage>, outcome: Outcome, presumption: Option<f64>,
    prior_charged_micros: u64) -> Attribution;
pub(super) struct RowFacts<'a> { pub request: &'a InferenceRequest, pub status: CallStatus,
    pub error_type: Option<String>, pub duration_ms: u64, pub fallback_sequence: u8,
    pub reservations: &'a [Reservation] }
pub(super) fn ledger_row(a: &Attribution, facts: RowFacts<'_>) -> InferenceCall;
pub(super) fn attach(err: GatewayError, attempts: Vec<Attempt>, a: Option<Box<Attribution>>)
    -> GatewayError;
```

`ledger_row` is the only place the engine builds an `InferenceCall`. It replaces the 5 literals in `execute.rs` (2) and `stream.rs` (3). The row is a projection of the attribution, so the two cannot drift.

The costing rule, evaluated in this order:

| # | Outcome | Pricing | Usage | Cost | Basis | Charged micros |
|---|---|---|---|---|---|---|
| 1 | `Failed(NotBilled)` | any | None | `None` | `Unbilled` | 0 |
| 2 | any | None | any | `None` | `Unpriced` | 0 |
| 3 | `Served`, or `Failed(NotBilled)` (served then rejected) | Some | Some | `Cost::from_pricing(..)` | `Priced` | `ceil(cost)` |
| 4 | `Served` | Some, `is_flat()` | None | `Cost::flat(per_request.unwrap_or(0.0))` | `Priced` | `ceil(fee)` |
| 5 | `Served` | Some, not flat | None | `None` | `Unmetered` | `ceil(presumption)` |
| 6 | `Failed(Unknown)` | Some | any | `Cost::from_pricing(..)` when usage was reported, else `None` | `Presumed` | `max(ceil(presumption), ceil(cost))` |

A call's `charged_usd_micros` is the saturating sum of this figure over every attempt of the walk, not only the terminal one. A chain `[A times out, B serves]` charges A's presumption plus B's cost on the one terminal row.

`crates/gateway/src/engine/util.rs`:

```rust
/// One candidate's hold figure in USD: the pessimistic input estimate at the dearer of the
/// input and cache-write rates, plus the output allowance (`max_tokens`, else the model's
/// `max_output_tokens`) at the output rate, plus the fee. `None` for an unpriced candidate.
pub(crate) fn hold_usd(c: &SelectedModel, input_tokens_pessimistic: u32,
    max_output_tokens: Option<u32>) -> Option<f64>;
/// The call's dollar hold in milli-USD: the largest `hold_usd` over the attemptable
/// candidates, `usd_to_micros_ceil(max).div_ceil(1000)`.
pub(crate) fn hold_cost_millis(attemptable: &[SelectedModel], input_tokens_pessimistic: u32,
    max_output_tokens: Option<u32>) -> u64;
```

The hold is an estimate-based bound, not a proof. It uses the same pessimistic estimator as the context-window gate (`estimate_input_tokens_pessimistic`, which counts tool calls) because agent histories are tool-call-heavy. The cost estimator (`estimate_input_tokens`) omits tool calls and would under-hold them.

Other crate surface in `crates/gateway`:

- `SkipReason::UnpricedUnderCostCap` (public enum, new variant): terminal, `GateStatus::Terminal(HumanAction::DeclarePricing)`, rendered "model has no pricing; a dollar-capped caller cannot be served by it".
- `Gateway::execute_consensus_for(&self, spec, input: &str, origin: &InferenceRequest)` and `purpose::execute_purpose_for(gateway, purpose, input: &str, origin: &InferenceRequest)`: identity-carrying entry points. They read only `auth`, `session_id` and `project_id` from `origin`.
- `crate::consensus::inherit_caller(leg: &mut InferenceRequest, origin: &InferenceRequest)`: `pub(crate)`, the one copy site.

## 3. Behaviour per adapter and provider

The engine rule in §2.9 decides from what the adapter returned and how the operator priced the model. The library infers nothing from the provider name or plane and ships no price. Four adapter changes make reported usage complete (S3); no adapter contains costing logic.

| Adapter group | Usage reported | Zero token rates (± `per_request`) | Token-priced | Unpriced |
|---|---|---|---|---|
| Anthropic chat | Unary: always (`anthropic/mod.rs:214`). Stream: output on `message_delta`; input and cache counts from `message_start` after S3b. | `Priced` | `Priced` | `Unpriced`, cost `None` |
| Gemini chat | When the provider returns `usageMetadata` (`gemini.rs:580,777`). Output includes thinking after S3a. | `Priced` | `Priced` when reported, else `Unmetered` | `Unpriced` |
| OpenAI-compatible chat and embed (openai, ollama, huggingface, together, grok chat, …); Bedrock chat and embed | When the provider returns it. Streams need the terminal usage chunk. | `Priced` | `Priced` when reported, else `Unmetered` | `Unpriced` |
| Decision: SystemOne/Laya, Cloudflare (`cloudflare.rs:53`), Ollama decision (`ollama.rs:112`). All go through `systemone::decide`. | When the host returns it (`systemone/mod.rs:514`). After S3e a response the adapter rejects keeps its usage. | `Priced` | `Priced` when reported, else `Unmetered` | `Unpriced` |
| OpenAI STT, Grok STT, Gemini embeddings, Bedrock embed with empty input | never | `Priced`, cost = fee | `Unmetered` | `Unpriced` |
| TTS, image, video (OpenAI, Grok TTS, fal, replicate, runway, luma, recraft, together image, flux, stability, kling, kokoro): the response type has no usage field | never | `Priced`, cost = fee. This is the supported way to price them. | `Unmetered` | `Unpriced` |
| Local and in-process: llama.cpp chat and stream, embedded-llama chat and embed, ort embed | none today; llama.cpp chat reports counts after S21 | `Priced`, cost 0.0. This is "cost is 0 but recorded". | `Unmetered`, or `Priced` once usage is reported | `Unpriced` |
| Rerank | No production rerank adapter exists; the only non-test `RerankModel` is `NoopAdapter`. | as below | as below | as below |
| Noop | never | `Priced` | `Unmetered` | `Unpriced` |
| fastembed embed | Deferred: `fastembed = []` is an inert feature that does not compile and has no CI leg (`local-providers/Cargo.toml:14-20`). Nothing can verify a row for it. | n/a | n/a | n/a |

There is no silent degradation:

- **`Unpriced`.** `cost: None`; the row has `cost_usd: 0.0` with `cost_basis: unpriced`. Under a dollar cap an unpriced candidate is skipped with `SkipReason::UnpricedUnderCostCap`, exactly as `BudgetGate` skips it under a per-request `budget`. When nothing priced remains the call ends in `AllGated { human_action: DeclarePricing }` naming each model. The outcome is the same whether or not a sibling candidate is healthy.
- **`Unmetered`.** The call is served with `cost: None`. Caps are charged the serving candidate's presumption, which is at most the amount held. It never counts as free.
- **`Presumed`.** A timeout, a fault after a stream started, or an abandoned call. Caps are charged the candidate's presumption. `cost` is `None`, or a lower bound from the usage that was reported. The consumer's wallet can still keep it free.
- **`Unbilled`.** A failure that preceded generation: no adapter, a connect error, a 4xx, a 429, an authentication failure, an input rejection with no response. Charged 0.
- **Served then rejected.** A host that answered with usage and was then rejected by the adapter (`InputRejected { usage: Some }`) is `Priced` from that usage. The walk still falls back.
- **Operator guidance (docs only).** A free local model declares `pricing: { input_per_1k: 0.0, output_per_1k: 0.0 }`. A per-call-billed media model declares zero token rates plus `per_request`. `pricing: None` means unknown, never free (`crates/kernel/src/types/config.rs:90-93`).

Streamed behaviour that changes: a token-priced model with a `per_request` fee whose stream reports no usage was costed at the fee alone. It is now `Unmetered` with `cost: None`, the row's `cost_usd` is 0.0, and the cap is charged the presumption.

## 4. Error model

| Condition | Result | Attempt made | Row | Attribution | Retryable / falls back |
|---|---|---|---|---|---|
| Request has both `chain` and `model` (and no `router`) | `Err(InvalidRequest)` before selection, at both entry points | no | none | `None` | no / no |
| `require_auth` set, request has no `auth` | `Err(InvalidRequest)` before selection, at `execute`, `execute_stream`, `execute_panel`, consensus and purpose | no | none | `None` | no / no |
| Effective limits non-empty, no store attached | `Err(InvalidConfig)` (existing) | no | none | `None` | no / no |
| A `CostUsdMillis` limit or a caller limit is effective and `store.enforces_hard_caps()` is false | `Err(InvalidConfig)` naming the remedy. Also refused at `try_new_with_store` for tier limits. | no | none | `None` | no / no |
| A `CostUsdMillis` limit is effective and a candidate has no pricing | That candidate is skipped (`UnpricedUnderCostCap`). If none remain: `Err(AllGated { human_action: Some(DeclarePricing), resume_after: None, .. })` | no | none | `None` | no / n/a |
| `store.reserve` refuses | `Err(QuotaExceeded { subject, unit, window, limit, used, requested })` | no | none | `None` | no / never |
| `store.reserve` returns any other error | propagated; the call fails closed (existing `?`). A hold already taken for the other key is released. | no | none | `None` | per error |
| Per-request `budget` excludes every candidate | `Err(AllGated { human_action: RaiseBudget, .. })` (unchanged) | no | none | `None` | unchanged |
| Walk exhausted after at least one attempt | `Err(AllAttemptsFailed { .., attribution: Some })` or `Err(AllGated { attempts_detail, attribution: Some, .. })` | yes | failed row | last attempted candidate; `Unbilled`, `Presumed`, or `Priced` (served then rejected) | unchanged |
| Walk whose only attempt found no adapter registered | as above | yes (no provider was contacted) | failed row | `Unbilled` | unchanged |
| Stream setup exhausted | `StreamEvent::Error { attribution: Some, .. }` | yes | failed row | same | n/a |
| Stream walk ends on a dead-router skip (`stream.rs:795-818`) | `StreamEvent::Error { attribution: None, .. }` | no row is built at this site | none; holds released | `None` | n/a |
| Stream dies mid-flight | `StreamEvent::Error { attribution: Some, .. }`, `Presumed` | yes | failed row | same | no fallback (bytes already sent) |
| Call abandoned after dispatch | nothing is returned (the caller is gone) | yes | failed row, `error_type: "abandoned"`, `Presumed` | on the row only | n/a |
| Workflow leg fails after another leg was served | `Err(WorkflowAborted { source, served })` | yes | one row per leg | `served` for the paid legs, `source.attribution()` for the failed one | as `source` |
| Served | `Ok` / `StreamEvent::Done` | yes | success row | serving candidate | n/a |

- A streaming cap refusal is an `Err` from `execute_stream` itself, before any stream exists.
- `QuotaExceeded` stays a hard stop. It never walks the chain and is never retried by the gateway.
- Attribution on an error is `Some` exactly when a failed call was built. That is not the same as "a provider was contacted": the no-adapter path builds a failed call with no provider contact (`execute.rs:486-513`, `stream.rs:236-242`).
- In a consensus a `QuotaExceeded` or `InvalidRequest` from any leg aborts the whole consensus. It is not a per-slot failure and is never folded into "every debater failed". A panel called directly (`execute_panel`) keeps its contract: each slot's result, including a typed `QuotaExceeded`, is returned in that slot.
- In the orchestrator `QuotaExceeded` classifies as `GatewayDisposition::Fail` (existing fall-through in `classify_gateway_error`). An `AllGated` with `DeclarePricing` and no deadline classifies as the existing human-on-the-loop pause.

## 5. Security and integrity invariants

| ID | Invariant | Structural enforcement | Pinned by |
|---|---|---|---|
| I0 | The model that is priced, held and attributed is the model that is sent. | The dispatched id is always `candidate.api_model_id`. `chain` plus `model` with no `router` is refused (with a `router` the request is direct and the candidate is that pair). `Attribution.api_model_id` is built from the dispatched value. | `a_chain_request_cannot_pin_a_different_model`; `the_attribution_names_the_model_the_adapter_received` |
| I1 | `Attribution` carries only config ids, counts and prices, and this spec adds no path for request content or credentials into errors, rows or logs. | No new `InferenceRequest` field. New row fields are ids, an enum and an integer. The hold `warn!` names only ids. The existing `error_type` message passthrough is unchanged and out of scope. | `a_credential_never_reaches_the_attribution_the_error_or_the_row` |
| I2 | Unknown cost is never reported as zero. | `cost_of` is the only producer. `cost` is `Some` only when provider-reported usage or a flat fee was priced. | the `cost_of` table tests; `an_unpriced_response_is_attributed_with_no_cost_and_says_why` |
| I3 | Row and attribution cannot disagree. | `ledger_row(&Attribution, ..)` is the only row constructor in the engine. | `the_attribution_names_the_recorded_row` |
| I4 | A dollar cap is checked before any provider call, against the call's hold. | `reserve` runs before the walk at both entry points with a non-zero dollar delta. A dollar limit on a store that does not hold is refused, so there is no soft dollar path. | `a_dollar_cap_refuses_a_call_whose_hold_does_not_fit`; `a_dollar_limit_on_a_soft_store_is_refused` |
| I5 | Concurrent calls cannot jointly overshoot a dollar cap. | The hold is inside the store's atomic `reserve`; dollar caps exist only on stores that hold. | `concurrent_calls_cannot_jointly_overshoot_a_dollar_cap` and its soft-store control; `store_conformance::hard_caps` |
| I6 | A cap never meters what it cannot price. | Unpriced candidates are skipped for a dollar-capped call. `Unmetered` and `Presumed` charge the presumption. | `a_dollar_capped_call_skips_an_unpriced_candidate`; `an_unmetered_call_is_charged_its_presumption_against_a_dollar_cap` |
| I7 | Small calls cannot hide below the rounding unit. | Micro-USD, rounded up per row. The `UsageTotals` rename forces every implementor to revisit the aggregate. | `sub_milli_calls_accumulate_instead_of_rounding_to_zero`; `store_conformance::usage_accounting` |
| I8 | A lost row, a store fault, a timeout or an abandoned call never frees dollar capacity early. | A hold is ended only by the row that names it, by `commit` after an accepted row, or by `release` when no row was built. Outcome-unknown failures and abandoned calls write a `Presumed` row. | `a_call_whose_row_cannot_be_written_keeps_its_hold`; `a_row_that_lands_after_its_write_budget_is_counted_once`; `a_loop_of_timed_out_calls_trips_a_dollar_cap`; `a_stream_dropped_mid_flight_is_recorded_and_charged` |
| I9 | A caller cap can only tighten. | Tier limits are reserved against `subject_id` and caller limits against `caller.id`. Both must pass. | `a_caller_cap_does_not_loosen_the_tenant_quota` |
| I10 | Limits without a store fail closed, including per-request caller limits. | The existing no-store branch, now reached by `auth.caller.limits` too. | `caller_limits_without_a_store_fail_closed` |
| I11 | An operator can make anonymous spend impossible. | `require_auth` is checked once at the top of every entry point, before selection and before any workflow leg. | `an_anonymous_call_is_refused_when_identity_is_required`; `an_anonymous_panel_is_refused_as_a_whole`; `an_anonymous_consensus_is_refused_when_identity_is_required` |
| I12 | Fan-out and agent loops cannot shed the caller or hide a refusal. | Workflow legs are built through `inherit_caller`. A leg's hard stop aborts the workflow. The orchestrator resolves the caller per run at its only two gateway call sites. | `every_leg_of_a_consensus_is_charged_to_its_caller`; `a_capped_consensus_fails_as_a_whole_not_per_slot`; `two_runs_on_one_scheduler_are_charged_to_their_own_callers` |
| I13 | A non-finite or negative figure never reads as free. | `ceil_micros` saturates to `u64::MAX`; sums saturate. | `an_untrustworthy_figure_saturates_instead_of_reading_as_free` |

Known bounds, documented and not closed here:

- The hold is sized from estimates. One call's actual can exceed its hold by the estimate error and by earlier charged attempts of the same call. The next reservation sees the recorded charge.
- Cache writes are priced at the input rate unless the operator sets `cache_write_per_1k`. A provider that bills a write premium is under-counted by that premium until then.
- A provider that bills a request it answered with an error is recorded `Unbilled`.
- `OutputTokens` has no pre-call hold.
- `Requests` and token limits on a store that does not enforce hard caps overshoot by roughly the in-flight count and lose a request when its row write fails. Unchanged.
- A process crash leaves the holds of in-flight calls counted until the store's hold TTL, or the end of their window when no TTL is configured. A TTL shorter than a call's real duration frees that call's hold before its row lands.
- A consensus holds one model ceiling per debater concurrently, because legs set no `max_tokens`. A cap must fit that or the consensus aborts.
- A call dropped while its terminal row write is in flight keeps its hold until the row lands or the hold expires.

## 6. Library versus consumer boundary

| Concern | Library (gateway) | Consumer (torii, smith-platform) |
|---|---|---|
| Prices | Reads `ModelPricing`; ships none. | Declares pricing, including explicit zero for free local models, `per_request` for media, and `cache_write_per_1k` where the provider bills a premium. |
| Attribution | Builds it for every terminal call and returns it on all four surfaces, and on the row. | Debits its wallet from `attribution.cost`, keyed by `call_id`. Decides what is free to the user (failed, content-filtered, verification-rejected, `Presumed`). |
| Identity and amounts | Enforces the limits it is handed, against the keys it is handed. | Authenticates the caller, resolves the tenant and tier, computes the caller's limits, and builds `AuthContext`. |
| Wallet balance | None. | Owns the wallet ledger. Gateway caps are a runaway-spend guard, not the balance. |
| Persistence | `GatewayStore` trait, `InMemoryStore` reference implementation, the hard-cap contract, `store_conformance`. | Implements the store: persists `cost_basis`, `charged_usd_micros`, `caller_id`; sums `charged_usd_micros`; implements the hard-cap contract and returns `true` from `enforces_hard_caps` before using dollar or caller caps; configures its hold TTL. |
| Streams | Settles at actual on the terminal event. Writes a `Presumed` row when the stream is dropped. | May drain a stream after a client disconnect to settle at actual instead of the presumption. |
| Agent loops | `CallerResolver`; `require_auth`; bounds each turn's hold by the caller's cap. | Implements the resolver against its own run records. Sets `require_auth`. |

Consumer re-pin checklist (goes into `docs/llms/upgrading.md`):

- A request without a `router` may no longer set both `chain` and `model`. Use `routing.only.models` to restrict a chain.
- A direct request now sends the model's `api_model_id`, not the registry id.
- Add `attribution: None` to `InferenceResponse` literals.
- `StreamEvent::Done` lost `tokens` and `cost` and gained `attribution`. `StreamEvent::Error` gained `attribution`.
- Add `attribution` (or `..`) to `AllAttemptsFailed` patterns and constructors, and `attempts_detail` and `attribution` to `AllGated`.
- Add `subject` and `requested` to `QuotaExceeded` constructors and patterns, and `usage: None` to `InputRejected` constructors.
- Handle `GatewayError::WorkflowAborted` and `HumanAction::DeclarePricing` in exhaustive matches.
- Replace `AuthContext { .. }` literals with `AuthContext::new(..)`.
- Add `cost_basis`, `charged_usd_micros`, `caller_id` and `reservations` to self-built `InferenceCall` rows.
- Rename `UsageTotals.cost_usd_millis` to `cost_usd_micros` and change the aggregate to the sum of `charged_usd_micros`.
- Add nullable columns `cost_basis`, `charged_usd_micros`, `caller_id`.
- To use dollar caps or caller caps: implement the hard-cap contract, return `true` from `enforces_hard_caps`, and run `gateway::store_conformance` (feature `conformance`) against the store. Until then a gateway with dollar limits refuses to build.
- Add `cache_write_per_1k: None` to `ModelPricing` literals (S3d).
- Read the behaviour-change notes in the changelog.

## 7. Ordered slices

Rules for every slice:

- **Red commit first.** Write the listed tests and watch them fail. The red commit includes whatever public types, fields and function stubs the tests need to compile, with bodies that return the old or a wrong value, or `unimplemented!()` behind the failing assertion. The red commit must pass `make lint`, because the tracked hook (`.githooks/pre-commit`) runs `cargo clippy --workspace --all-targets -- -D warnings` and that compiles tests. Never use `--no-verify`. A private stub that only tests call trips `dead_code`; wire it at its call site in the red commit. The commit message lists the tests that fail.
- **Green commit second**, separate. Before it, run `make lint`, `cargo test --workspace --locked`, `cargo test -p sensei-gateway --features local --locked`, `cargo test -p sensei-gateway --no-default-features --locked`, and `cargo test -p sensei-gateway --test docs_sync --test docs_sync_capabilities`.
- Add one bullet to `docs/CHANGELOG.md` under `## Unreleased`.
- When the slice breaks a public literal or pattern, add the item to the new `docs/llms/upgrading.md` section.
- Slices that add a field to a public struct or variant must grep every literal site again, for example `rg -n "StreamEvent::Done \{" --no-ignore -g '!target'`. Confirm the output is not truncated, and include feature-gated code that CI only clippy-checks. The counts in this spec are from `e374e4b`.
- Update `docs/CHECKPOINT.md` per repo convention after each commit.

Test homes unless stated otherwise:

- Kernel tests are inline `mod tests` in the touched file.
- Engine tests go in `crates/gateway/src/engine/tests.rs`, reusing `priced_gateway_config`, `priced_chat_request`, `UsageAdapter`, `constrained_gateway`, `authed` and `register_noop`.
- Store tests are inline in `crates/gateway/src/store.rs`.

Test doubles. Reuse what exists in `engine/tests.rs` before adding anything:

- `CountingOkAdapter` (line 6853): configurable id, shared hit counter, and it already returns `usage: None`. Use it wherever a call counter or a usage-less adapter is needed.
- `RecordingAdapter` (line 405): records the model id it received.
- `SoftOnlyStore` (line 998): a store that overrides nothing. The negative control for every hard-cap test.
- `RecordingStore` (line 7926): asserts on persisted fields.
- `StalledStore` (line 9306): stalls `insert_inference_call`. Its other methods are `unimplemented!()` today; extend it to delegate `reserve`, `commit`, `release`, `get_usage_since` and `enforces_hard_caps` to an inner `InMemoryStore` so it can serve a capped call.
- New, because nothing existing returns `Err` from the row write: `FailingInsertStore`, which delegates everything to an inner `InMemoryStore` and returns `Err` from `insert_inference_call`.
- New: `GatedAdapter`, a chat adapter that counts entries and then waits on a `tokio::sync::Notify` before answering, for the concurrency and cancellation tests.

### S1. The model priced is the model sent

- **Tests (engine)**
  - `a_chain_request_cannot_pin_a_different_model`: request with `chain: cheap, model: "dear-id"`; `InvalidRequest` from `execute` and `execute_stream`; `CountingOkAdapter` sees 0 calls.
  - `a_router_beside_a_chain_and_a_model_is_served_as_a_direct_pair`: the same pair with a `router` is served on both entry points and the adapter receives the direct candidate's `api_model_id`.
  - `a_direct_request_sends_the_resolved_api_model_id`: model `noop` with `api_model_id: "noop-v2"`, direct request; `RecordingAdapter` saw `noop-v2`.
  - `chain_selection_injects_resolved_api_model_id` (existing, line ~440) stays green.
- **Files**
  - `crates/gateway/src/engine/util.rs`: `validate_model_pin(&InferenceRequest)`, called beside `validate_routing` at both entry points.
  - `crates/gateway/src/engine/execute.rs:428-432`, `crates/gateway/src/engine/stream.rs:210-214`: the dispatched model is `candidate.api_model_id`. Remove `pinned_model`.
  - `docs/features/routing/routing-and-selection.md:308-336`: rewrite "Injection at execute time" and delete the caveat.
- **Acceptance**
  - No code path sends a model id the selected candidate does not own.

### S2. Cost helpers

- **Tests (cost.rs)**
  - `a_flat_cost_is_the_fee_alone`
  - `the_request_fee_is_what_is_left_after_tokens_and_ignores_float_noise`
  - `from_pricing_matches_the_existing_constructor` (same numbers as `from_usage_with_fee_and_cached` for usage without cache writes)
- **Tests (config.rs)**
  - `pricing_is_flat_only_when_every_token_rate_is_zero` (a non-zero `cached_input_per_1k` is not flat)
- **Files**
  - `crates/kernel/src/types/cost.rs`, `crates/kernel/src/types/config.rs`
- **Acceptance**
  - No field is added to `Cost`. No behaviour change.

### S3. Reported usage is complete

Four independent sub-slices, each red then green.

**S3a. Gemini output includes thinking**

- **Tests (`gemini.rs`)**: `thinking_tokens_are_part_of_output`: fixture with `candidatesTokenCount: 100, thoughtsTokenCount: 40` gives `output_tokens == 140`, `reasoning_tokens == 40`. The fixture also pins `totalTokenCount == prompt + candidates + thoughts`, which confirms the wire shape.
- **Files**: `crates/cloud-providers/src/gemini.rs:580-594`; the `TokenUsage` doc in `cost.rs`.

**S3b. The Anthropic stream reports its input**

- **Tests (`anthropic/convert.rs`)**: `a_streamed_message_reports_input_and_cache_tokens_from_message_start`: SSE fixture with `message_start` carrying `usage { input_tokens, cache_creation_input_tokens, cache_read_input_tokens }` and a `message_delta` with `output_tokens`; the terminal chunk's usage has all of them, normalised like `usage_from_anthropic`.
- **Files**: `crates/cloud-providers/src/anthropic/convert.rs` (stream state keeps the `message_start` usage and merges it into the `message_delta` chunk).

**S3c. Cache writes are priced**

- **Tests (cost.rs)**: `cache_writes_are_billed_at_the_input_rate`. Update any existing test that pins "writes unbilled" (`rg -n cache_write crates/kernel/src/types/cost.rs`).
- **Tests (engine)**: `a_cacheable_prompt_is_charged_for_what_it_wrote` (adapter reporting `cache_write_tokens: 10_000`; `actual_cost.input_cost` includes them).
- **Files**: `crates/kernel/src/types/cost.rs` (the shared formula body).

**S3d. Operator rate for cache writes (separable; does not gate later slices)**

- **Tests (config.rs)**: `a_cache_write_rate_round_trips_and_is_validated`; `an_old_pricing_without_it_still_loads`.
- **Tests (cost.rs)**: `cache_writes_use_their_own_rate_when_configured`.
- **Files**: `crates/kernel/src/types/config.rs` (`ModelPricing`, `ModelPricingRaw`, `validate`, `is_flat`); the 41 `ModelPricing { .. }` literals.

**S3e. A rejected response keeps its usage**

- **Tests (`crates/cloud-providers/tests/systemone_mock.rs`)**: `a_truncated_response_is_rejected_with_its_usage`; `a_collapsed_options_response_is_rejected_with_its_usage`.
- **Tests (error.rs)**: `an_input_rejection_without_a_response_has_no_usage`.
- **Files**: `crates/kernel/src/types/error.rs`; `crates/cloud-providers/src/systemone/mod.rs:438-490`; every `InputRejected { .. }` constructor (`usage: None`).
- **Acceptance**: the engine does not read the field yet; S5 and S6b do.

### S4. Attribution vocabulary

- **Tests (cost.rs)**
  - `cost_basis_serialises_snake_case`
  - `an_attribution_round_trips_and_omits_absent_parts`
  - `micro_rounding_charges_any_real_fraction_and_ignores_float_noise` (`ceil_micros(21000.000000000004) == 21_000`; `ceil_micros(0.4) == 1`; `ceil_micros(0.0) == 0`; `usd_to_micros_ceil(0.021) == 21_000`)
  - `an_untrustworthy_figure_saturates_instead_of_reading_as_free` (NaN, infinity, negative give `u64::MAX`)
- **Tests (`crates/orchestrator/src/executor/content.rs`, `cost_tests`)**
  - The existing `a_cost_is_rounded_up_to_whole_micro_dollars_but_not_by_float_noise` and `an_untrustworthy_cost_is_none` stay green unchanged. They are the regression pin for the journaled integers.
  - New `ceil_micro_saturates_on_nan_and_negative` (0 today, `u64::MAX` after).
- **Tests (elsewhere)**
  - Add `use gateway::types::cost::{Attribution, CostBasis};` to `crates/gateway/tests/reexport_paths.rs`.
- **Files**
  - `crates/kernel/src/types/cost.rs`; `crates/orchestrator/src/executor/content.rs` (`ceil_micro` delegates to `ceil_micros`).
- **Acceptance**
  - Types are reachable at `gateway::types::cost::*`. The only behaviour change is the NaN and negative case of `ceil_micro`.

### S5. One costing rule in the engine

- **Tests (inline in `attribution.rs`, one per rule row)**
  - `a_failure_before_billing_without_usage_is_unbilled_even_when_priced`
  - `unpriced_is_unpriced_whatever_the_usage`
  - `reported_usage_is_priced_from_usage`
  - `a_served_then_rejected_response_is_priced_from_its_usage`
  - `served_flat_priced_without_usage_costs_the_fee`
  - `served_token_priced_without_usage_is_unmetered_and_charged_its_presumption`
  - `an_outcome_unknown_failure_is_presumed_and_charged_its_presumption`
  - `a_presumed_failure_with_reported_usage_keeps_the_cost_as_a_lower_bound`
  - `timeouts_and_non_connect_transport_errors_are_outcome_unknown` (`billing_of`; a 429, a 401 and a 4xx `ProviderError` are `NotBilled`)
- **Tests (engine)**
  - `a_zero_priced_model_that_reports_no_usage_costs_zero_not_none` (`actual_cost == Some`, total 0.0)
  - `a_per_request_priced_call_reports_its_fee_without_usage` (image payload, test `ImageModel` adapter, `per_request: 0.04`)
  - `a_token_priced_call_without_usage_reports_no_actual_cost`
- **Files**
  - New `crates/gateway/src/engine/attribution.rs` with `Billing`, `Outcome`, `billing_of`, `cost_of`; `crates/gateway/src/engine/mod.rs` (`mod attribution;`)
  - `crates/gateway/src/engine/util.rs`: `hold_usd`
  - `crates/gateway/src/engine/execute.rs:531-548`; the two cost computations in `crates/gateway/src/engine/stream.rs` (mid-stream death, success)
- **Acceptance**
  - The three inline cost computations are gone.
  - `actual_cost` and `Attempt.cost` are `Some` for flat-priced usage-less calls, and `Attempt.{tokens, cost}` are filled for a served-then-rejected attempt.
  - Existing priced-chat tests are unchanged.

### S6a. `InferenceResponse.attribution` exists (no behaviour)

- **Tests (kernel)**
  - `a_response_written_before_attribution_still_deserialises`
  - `a_response_without_attribution_serialises_as_before`
- **Files**
  - `crates/kernel/src/types/request.rs` (field, and the 6 test literals)
  - `crates/gateway/src/dispatch.rs:25` (`empty_response`), `crates/gateway/src/consensus.rs:107`, `crates/orchestrator/src/executor/dispatch.rs:1605`: all `attribution: None`
- **Acceptance**
  - The workspace compiles; no engine code sets the field.

### S6b. Unary responses carry attribution; rows carry the basis and the charge

- **Tests (engine)**
  - `every_served_response_carries_its_attribution` (router, model, api_model_id, usage, `cost == actual_cost`, `Priced`, `charged_usd_micros == ceil(cost)`)
  - `the_attribution_names_the_router_that_served_not_the_models_default`: a model with `provider: "x"` served through a chain entry with `router: "y"`; `attribution.router == "y"` and `row.adapter == "y"`
  - `the_attribution_names_the_model_the_adapter_received` (`RecordingAdapter`)
  - `the_attribution_names_the_recorded_row` (`call_id == row.id`, `row.cost_basis`, `row.cost_usd == total`, `row.charged_usd_micros == Some(attribution.charged_usd_micros)`)
  - `a_store_less_gateway_still_attributes_the_call` (two calls give two distinct non-nil ids)
  - `an_unpriced_response_is_attributed_with_no_cost_and_says_why`
  - `a_fallback_response_attributes_the_candidate_that_served`
  - `a_rejected_attempt_before_a_fallback_reports_its_tokens_and_cost`: a decision adapter returns `InputRejected { usage: Some }`, the next candidate serves; `attempts[0].tokens` and `.cost` are `Some`, and the row's `charged_usd_micros` is the sum of both attempts
  - `a_credential_never_reaches_the_attribution_the_error_or_the_row`: a sentinel string in `request.credentials`; one served call and one failed call; the sentinel is absent from the attribution JSON, the error's `Display` and `Debug`, and the recorded row's JSON
- **Files**
  - `crates/gateway/src/store.rs` (`cost_basis`, `charged_usd_micros`, `charged_micros()`)
  - `crates/gateway/src/engine/attribution.rs` (`attribute`, `RowFacts`, `ledger_row`); `crates/gateway/src/engine/execute.rs` (one `call_id` per call; a `prior_charged_micros` accumulator in the walk; success row via `ledger_row`)
  - `InferenceCall` literals in tests
- **Acceptance**
  - Every `Ok` from `execute`, including each panel slot, has `attribution: Some`.
  - A local zero-priced call returns `cost.total_cost == 0.0` with `cost_basis: priced`.

### S7. Exhaustion errors carry the failed call's attribution

- **Tests (engine)**
  - `an_exhausted_call_returns_the_attribution_of_its_failed_row` (`AllAttemptsFailed`; `Unbilled`; `cost: None`; `call_id` equals the `CallStatus::Failed` row id)
  - `an_all_gated_exhaustion_after_attempts_keeps_its_attempts_and_attribution` (all-429 chain; `attempts_detail.len()` equals the attempts made)
  - `a_walk_that_finds_no_adapter_is_attributed_as_unbilled` (single candidate, no adapter registered: `attribution()` is `Some`, `Unbilled`, a failed row exists)
  - `an_error_raised_before_any_attempt_has_no_attribution` (`QuotaExceeded` and `NoCandidates`: `attribution()` is `None` and the store has no row)
  - `a_call_that_times_out_is_presumed_and_charged` (`timeout_ms` with `SlowAdapter`, line 1834; basis `Presumed`; `charged_usd_micros` equals the candidate's presumption)
- **Tests (error.rs)**
  - `attribution_is_none_for_variants_that_carry_none`
- **Files**
  - `crates/kernel/src/types/error.rs`
  - `crates/gateway/src/engine/execute.rs`: failed row via `ledger_row`; candidate found by the existing router-and-model lookup; `attach` on the returned error
  - `crates/gateway/src/engine/exhaustion.rs` (constructor gets `attempts_detail: Vec::new(), attribution: None`)
  - All `AllGated { .. }` and `AllAttemptsFailed { .. }` literals in `crates/gateway`, `crates/decision-bench`, `crates/orchestrator`, `crates/kernel`
- **Acceptance**
  - `err.attribution().is_some()` if and only if a failed row was built.

### S8. `StreamEvent::Done` carries attribution

- **Tests (engine)**
  - `a_finished_stream_carries_the_same_attribution_as_its_row`
  - `a_stream_without_reported_usage_is_unmetered_not_free` (`attribution.cost == None`, `Unmetered`, `usage == None`, row `input_tokens == None`)
  - `a_fee_priced_stream_without_usage_no_longer_costs_just_the_fee` (token-priced model with `per_request: 0.01`, no usage: row `cost_usd == 0.0`, basis `Unmetered`, `charged_usd_micros` equals the presumption; today it records 0.01)
  - `a_store_less_stream_still_attributes_the_call` (the `Done` half)
- **Tests (orchestrator, `crates/orchestrator/src/executor/tests/` beside the streamed budget tests)**
  - `a_streamed_turn_on_an_unpriced_model_is_refused_uncosted_like_a_unary_one` (run money cap; today the streamed turn is metered as $0)
  - `a_streamed_turn_without_usage_is_refused_unmetered_like_a_unary_one`
  - `a_streamed_turn_carries_its_attribution_and_itemized_cost` (`response.attribution` is `Some`; `actual_cost` equals `attribution.cost`, with a real input and output split)
- **Files**
  - `crates/kernel/src/types/request.rs` (variant and the inline test near line 2264)
  - `crates/gateway/src/engine/stream.rs` (attribution built whether or not a store is attached; success row via `ledger_row`)
  - `crates/orchestrator/src/executor/dispatch.rs:1530-1620`: `drain_stream` assembles from the attribution only: `usage = attribution.usage`, `actual_cost = attribution.cost`, `attribution: Some(..)`. Delete `usage_is_default` (lines 618-625) and the hand-built `Cost` at 1593.
  - All `StreamEvent::Done` literals
- **Acceptance**
  - A streamed call exposes router, api model id and itemized cost.
  - No code reads a zero as "unknown".

### S9. `StreamEvent::Error` carries attribution

- **Tests (engine)**
  - `a_stream_that_dies_mid_flight_is_presumed_and_charged` (no usage: `Presumed`, `cost: None`, charged the presumption)
  - `a_stream_that_dies_after_reporting_usage_keeps_that_cost_as_a_lower_bound` (`Presumed`, `cost == Some`, `row.cost_usd == cost.total_cost`)
  - `a_stream_that_never_starts_reports_an_unbilled_attempt`
  - `a_store_less_stream_still_attributes_the_call` (the `Error` half)
- **Tests (orchestrator)**
  - `a_failed_streamed_turn_surfaces_its_attribution` (`dispatch_metered_stream` returns an error whose `attribution()` is `Some`)
- **Files**
  - `crates/kernel/src/types/request.rs`
  - `crates/gateway/src/engine/stream.rs`: both failed rows via `ledger_row`. There are 6 `StreamEvent::Error` constructors (lines 496, 770, 777, 785, 806, 813). The two post-loop sites (806, 813) have no candidate in scope and build no row, so they take `attribution: None`.
  - `crates/orchestrator/src/executor/dispatch.rs`: `stream_error_to_gateway(code, message, resume_after, attribution, attempts)`. With an attribution it returns `AllGated { attribution, .. }` for `all_gated`, else `AllAttemptsFailed { attempts, errors: message, attempts_detail: vec![], retryable: true, attribution }`. `retryable: true` preserves today's classification, because the `ProviderError` it replaces is retryable. Without an attribution the mapping is unchanged.
  - All `StreamEvent::Error` literals
- **Acceptance**
  - No `InferenceCall {` literal remains under `crates/gateway/src/engine/` outside tests. Verify with `rg`.
  - Before the green commit, grep the orchestrator tests for the old reason text (`provider error from adapter 'stream'`) and update any assertion on it. The journaled failure reason of a streamed turn now reads `all N attempts failed: …`.

### S10. Micro-dollar usage accounting

- **Tests (store.rs)**
  - `sub_milli_calls_accumulate_instead_of_rounding_to_zero` (1,000 rows at $0.0000004 give `cost_usd_micros == 1000`)
  - `usage_sums_the_charged_amount_not_the_cost` (an `Unmetered` row with `charged_usd_micros: Some(5_000)` and `cost_usd: 0.0` contributes 5,000)
  - `a_row_recorded_before_the_charged_column_is_charged_at_its_cost`
  - `charged_sums_saturate` (a `u64::MAX` row plus another stays `u64::MAX`)
- **Tests (engine)**
  - `a_loop_of_sub_milli_calls_trips_a_dollar_cap` (1 milli/day cap, calls at $0.0004: refused within four calls; today it never is)
- **Files**
  - `crates/gateway/src/store.rs` (`UsageTotals`, `fold_usage_since`, `get_usage_by_model_since`)
  - `crates/gateway/src/engine/util.rs` (`usage_value`); `crates/gateway/src/engine/mod.rs` (`commit_quota`)
  - `crates/gateway/src/catalog/tiers.rs:860`
- **Acceptance**
  - No `cost_usd_millis` identifier remains in `crates/` (the config spelling of `MeterUnit::CostUsdMillis` is a serde string, not an identifier).

### S11. `QuotaExceeded` says who refused and what was asked

- **Tests**
  - `a_quota_refusal_reports_the_key_and_what_the_call_asked_for` (engine)
  - `quota_exceeded_display_names_the_request` (error.rs)
  - `a_request_larger_than_the_limit_says_it_can_never_fit` (error.rs; the second `Display` form; the subject id is not printed)
- **Files**
  - `crates/kernel/src/types/error.rs`
  - `crates/gateway/src/store.rs:192` and `:401`
  - `crates/gateway/src/engine/tests.rs:772` and `:6933`
- **Acceptance**
  - `subject` and `requested` are populated on every refusal.

### S12. Dollar caps need a store that holds

- **Tests (engine)**
  - `a_dollar_limit_on_a_soft_store_is_refused` (`SoftOnlyStore`; `InvalidConfig` from `execute` and `execute_stream`; 0 adapter calls)
  - `a_requests_limit_on_a_soft_store_still_works` (existing soft behaviour stays)
- **Tests (config.rs / engine `mod.rs`)**
  - `try_new_with_store_refuses_a_dollar_tier_on_a_soft_store`
  - `try_new_with_store_accepts_a_dollar_tier_on_a_holding_store`
- **Files**
  - `crates/gateway/src/store.rs`: `enforces_hard_caps` (default false; `InMemoryStore` true); trait docs carry the hard-cap contract
  - `crates/gateway/src/config.rs`: `validate_quota_store_pair` takes the store's answer
  - `crates/gateway/src/engine/mod.rs`: `effective_limits(config, request)` (pure; subject limits now, caller limits in S16) and `preflight_limits`, which holds the no-store branch and the new one
- **Acceptance**
  - No path reaches `reserve` with a `CostUsdMillis` limit on a store that does not hold.

### S13. A hold is ended by the row that names it

- **Tests (store.rs)**
  - `a_hold_that_is_never_ended_still_counts`
  - `inserting_a_row_ends_the_holds_it_names` (no `commit` call; usage equals the row's charge exactly once)
  - `committing_after_the_row_landed_changes_nothing`
  - `an_abandoned_hold_stops_counting_once_it_ages_out_of_its_window` (backdate 25 hours: free against a `Day` limit, still held against a `Month` limit)
  - `a_hold_past_the_configured_ttl_stops_counting` (`with_hold_ttl`)
- **Tests (engine)**
  - `a_call_whose_row_cannot_be_written_keeps_its_hold` (`FailingInsertStore`: the next call at the limit is refused)
  - `a_streamed_row_that_misses_its_write_budget_keeps_its_hold` (`StalledStore`, `#[tokio::test(start_paused = true)]`)
  - `a_row_that_lands_after_its_write_budget_is_counted_once` (the stalled insert completes later against the inner store; usage equals one charge, and the hold is gone)
  - `a_walk_that_ends_on_a_dead_router_skip_releases_its_hold`
- **Files**
  - `crates/gateway/src/store.rs`: `HeldReservation.held_at`; a hold's delta counts for a limit only while `now < held_at + min(ttl, window)`; expired holds are pruned inside `reserve`; `insert_inference_call` removes the holds named in `call.reservations` under the same locks (calls, then holds); `with_hold_ttl`; `#[cfg(any(test, feature = "conformance"))] pub fn backdate_holds(&self, key: Uuid, by: chrono::Duration)`
  - `crates/gateway/src/engine/attribution.rs`: `ledger_row` sets `reservations`
  - `crates/gateway/src/engine/mod.rs`: `record_call` returns `bool`
  - `crates/gateway/src/engine/stream.rs`: `record_call_bounded` returns `bool`; the post-loop terminal sites (lines 795-818) call `release_quota`. They end the reservation by neither path today. That path looks unreachable by reading (a failing candidate with no eligible successor takes the in-loop exhaustion branch), but nothing proves it.
  - `crates/gateway/src/engine/execute.rs`: carry the flag through `StepOutcome::Done`
- **Settlement rule (both entry points)**
  - Row accepted (`Ok`): `commit`.
  - Row built but the write failed or timed out: leave the hold and emit a `warn!` naming the reservation ids and the `call_id`. The hold ends when the row lands or the hold expires.
  - No row built: `release`.
- **Acceptance**
  - No path commits a reservation whose row was not accepted, and no terminal path leaves a reservation neither committed, released nor deliberately left.

### S14. A dollar cap holds before dispatch

- **Tests (util.rs)**
  - `the_hold_is_the_dearest_attemptable_candidate`
  - `only_the_primary_is_held_when_fallback_is_off`
  - `the_hold_counts_tool_calls_in_the_history` (a tool-call-heavy history: `hold_usd` with the pessimistic estimate exceeds the figure from `estimate_input_tokens`)
  - `the_hold_prices_max_tokens_when_set_and_the_model_ceiling_when_not`
- **Tests (engine)**
  - `a_dollar_cap_refuses_a_call_whose_hold_does_not_fit` (`requested` equals the hold; `CountingOkAdapter` sees 0 calls)
  - `concurrent_calls_cannot_jointly_overshoot_a_dollar_cap`: 20 spawned calls, a cap that fits 5 holds, `GatedAdapter`. The test waits until `entered + refused == 20`, asserts `entered == 5` and `refused == 15` while all five are still in flight, then releases the gate. Holds overlap by construction.
  - `a_soft_store_would_overshoot_the_same_load`: the same body against the default (soft) `reserve` with a requests limit of 5 asserts `entered > 5`. This is the negative control that proves the test discriminates. It uses requests because a dollar limit on a soft store is refused.
  - `a_committed_call_frees_the_unused_part_of_its_hold`
  - `a_dollar_capped_call_skips_an_unpriced_candidate` (chain `[unpriced B, priced A]`: served by A; B appears in the skip list; the result is the same with B cooling)
  - `a_dollar_capped_call_with_nothing_priced_is_gated_with_a_remedy` (`AllGated`, `human_action == Some(DeclarePricing)`, the skip text names the model; 0 adapter calls)
  - `an_unpriced_chain_is_still_served_under_a_requests_only_cap`
  - `a_free_model_holds_nothing_against_a_dollar_cap`
  - `a_streamed_call_is_held_against_a_dollar_cap_before_its_first_chunk`
  - `an_unmetered_call_is_charged_its_presumption_against_a_dollar_cap`
  - `a_loop_of_timed_out_calls_trips_a_dollar_cap`; `a_rate_limited_call_charges_nothing`
- **Tests (catalog)**
  - `the_demo_local_model_is_free_not_unpriced` (`llama3.1-local` has an explicit zero price)
- **Files**
  - `crates/gateway/src/engine/util.rs`: `call_estimate(unit, input_tokens, hold_cost_millis)`; `hold_cost_millis`
  - `crates/gateway/src/engine/mod.rs`: `reserve_quota(config, request, input_tokens, attemptable)`; the hold is computed only when an effective limit is `CostUsdMillis`; a crate-private `withhold_unpriced(&mut SelectionResult)` that moves unpriced candidates into `skipped` when a dollar limit is effective
  - `crates/gateway/src/engine/execute.rs`, `crates/gateway/src/engine/stream.rs`: resolve `effective_limits` and run `preflight_limits` before selection; call `withhold_unpriced` right after `select_all` and before the empty check; pass `all_candidates` when `allow_fallback`, else the first candidate
  - `crates/gateway/src/skip_reason.rs` (`UnpricedUnderCostCap`); `crates/kernel/src/types/error.rs` (`HumanAction::DeclarePricing`)
  - `crates/gateway/src/catalog/presets.rs:220-232`: `llama3.1-local` gets `Some(ModelPricing { input_per_1k: 0.0, output_per_1k: 0.0, .. })`. `groq-llama-free` and `claude-code` stay unpriced: a free-tier allowance and a subscription are not a zero price.
- **Acceptance**
  - A dollar-capped subject cannot start a call whose hold does not fit.
  - The skip is done in the engine, not by a new `SelectionCriteria` field: that struct has 42 literal sites and no `Default`. The routing `decision` is left as selection produced it; the withheld candidates appear in `skipped`.
  - The docs note the behaviour change for existing `cost_usd_millis` limits.

### S15. Abandoned calls settle as rows

- **Tests (engine)**
  - `a_stream_dropped_mid_flight_is_recorded_and_charged`: read one chunk, drop the stream, yield until the store has a `Failed` row with `error_type == "abandoned"` and basis `Presumed`; the hold is gone and the next reservation sees the charge
  - `a_cancelled_unary_call_is_recorded_and_charged` (`GatedAdapter`; spawn `execute`, wait for entry, abort the task)
  - `a_consumer_that_stops_polling_at_done_is_not_recorded_twice` (one row, `Success`)
  - `a_loop_of_dropped_streams_trips_a_dollar_cap`
- **Files**
  - `crates/gateway/src/engine/attribution.rs`: `AbandonGuard`, created right after `reserve_quota` at both entry points. It owns the store handle, the reservations, the `call_id`, the row facts of the candidate currently dispatched (`dispatching(..)` / `idle()`), and the prior charge.
  - `Drop` while armed and a candidate is dispatched: `tokio::runtime::Handle::try_current()`, then spawn a task that builds the failed row (`Outcome::Failed(Billing::Unknown)`, usage seen so far), inserts it within `METERING_WRITE_BUDGET`, and commits.
  - `Drop` while armed and no candidate was dispatched: spawn `release`.
  - No runtime handle: do nothing; the hold expires.
  - Every terminal path calls `disarm()` once it has decided the outcome and built its row, before awaiting the row write. A drop during that write therefore never writes a second row.
  - `crates/gateway/src/engine/execute.rs`, `crates/gateway/src/engine/stream.rs`
- **Acceptance**
  - A caller cannot spend past a dollar cap by cancelling.

### S16. Per-caller caps with their own key

- **Tests (request.rs)**
  - Extend the existing `auth_context_roundtrip_and_optional_tier` (line 2353): an `AuthContext` without a caller serialises exactly as before; one with a caller round-trips its id and limits.
- **Tests (store.rs)**
  - `usage_is_counted_for_the_subject_and_for_the_caller` (a row with `subject_id: t, caller_id: u` counts for key `t` and for key `u`)
- **Tests (engine)**
  - `a_caller_cap_is_enforced_without_any_tier`
  - `two_callers_in_one_tenant_have_independent_caps`
  - `a_caller_cap_does_not_loosen_the_tenant_quota` (tenant 5 requests/day, two callers capped at 5 each: the sixth call across both is refused with `subject == tenant`)
  - `a_caller_refusal_names_the_caller_and_releases_the_tenant_hold`
  - `a_row_records_both_the_subject_and_the_caller`
  - `caller_limits_without_a_store_fail_closed`
  - `caller_limits_on_a_soft_store_are_refused`
- **Files**
  - `crates/kernel/src/types/request.rs`
  - `crates/gateway/src/store.rs`: `InferenceCall.caller_id`; `fold_usage_since` matches either id
  - `crates/gateway/src/engine/mod.rs`: `effective_limits` returns subject limits (tier quota plus per-capability) and caller limits; `reserve_quota` reserves the subject's set against `subject_id`, then the caller's set against `caller.id`, and releases the first if the second refuses or errors; settlement applies to both reservations; the early `Ok(None)` applies only when both sets are empty; `preflight_limits` requires `enforces_hard_caps` for any caller limit
  - `crates/gateway/src/engine/attribution.rs`: `ledger_row` sets `caller_id`
  - `AuthContext` literals in tests and in three docs
- **Acceptance**
  - A consumer can cap one user at its own amount while the tenant's tier quota still applies across all its users.

### S17. `require_auth`

- **Tests (engine)**
  - `an_anonymous_call_is_refused_when_identity_is_required` (`execute` and `execute_stream`; `InvalidRequest`; 0 adapter calls; `is_retryable() == false`)
  - `an_anonymous_panel_is_refused_as_a_whole` (`execute_panel` and `execute_panel_addressed` return `Err(InvalidRequest)`, not `Ok` with every slot failed)
  - `an_anonymous_call_is_served_when_identity_is_not_required`
  - `an_identified_call_with_no_limits_is_served_under_require_auth` (the flag requires identity, not a cap)
- **Tests (config.rs)**
  - `require_auth_defaults_off_and_old_configs_load`
- **Files**
  - `crates/kernel/src/types/config.rs`
  - `crates/gateway/src/engine/util.rs`: `validate_auth(&ConstraintsConfig, &InferenceRequest)`
  - `crates/gateway/src/engine/execute.rs`, `crates/gateway/src/engine/stream.rs`: call it beside `validate_routing`
  - `crates/gateway/src/engine/panel.rs`: call it at the top of `execute_panel`, before formation
  - `crates/gateway/src/config.rs:325` and the `ConstraintsConfig` literals listed in §2.2
- **Acceptance**
  - With the flag on, no code path reaches a provider without an `AuthContext`.

### S18. Workflows keep their caller and fail closed

- **Tests (engine)**
  - `every_leg_of_a_consensus_is_charged_to_its_caller` (every recorded row, debaters, synthesizer, and judge or quorum, has the caller's `subject_id`, `caller_id`, `session_id` and `project_id`)
  - `an_anonymous_consensus_is_refused_when_identity_is_required` (`execute_consensus` and `execute_consensus_addressed` without auth: `InvalidRequest`, `is_retryable() == false`, 0 adapter calls)
  - `a_consensus_whose_every_debater_is_refused_returns_the_refusal` (requests cap 0: the error is `QuotaExceeded` itself, `is_retryable() == false`, not `ProviderError("every debater failed")`)
  - `a_capped_consensus_fails_as_a_whole_not_per_slot` (cap fits two of three debaters: the error is `WorkflowAborted` whose source is `QuotaExceeded`, `served.len() == 2`, and no synthesizer call is made)
  - `a_refusal_at_the_judge_returns_every_paid_leg` (`served` holds the debaters' and the synthesizer's `call_id`s, each equal to a recorded row id)
  - `a_strict_distinctness_drop_is_still_a_slot_failure` (a slot dropped with `InvalidConfig` does not abort the consensus)
  - `a_capped_panel_reports_the_refusal_in_its_slot` (direct `execute_panel`: unchanged contract)
  - `an_anonymous_purpose_is_refused_when_identity_is_required`; `a_purpose_run_for_a_caller_charges_every_step_to_it`; `a_purpose_that_fails_at_step_two_returns_step_one_as_served`
- **Files**
  - `crates/gateway/src/consensus.rs`: `pub(crate) fn inherit_caller(leg, origin)` copies `auth`, `session_id` and `project_id`
  - `crates/gateway/src/engine/consensus.rs`: a private `execute_consensus_inner(spec, input, origin: Option<&InferenceRequest>)`. It runs `validate_auth` and `preflight_limits` once, before any leg. After the debate, a slot error that is `QuotaExceeded` or `InvalidRequest` aborts. Every abort after a served leg is wrapped by one helper `abort(source, served)`. The synthesizer and judge `?` sites go through it.
  - `execute_consensus` passes `None`; `execute_consensus_addressed` and the new `execute_consensus_for` pass `Some(origin)`
  - `crates/gateway/src/purpose.rs`: `execute_purpose_for`; `execute_purpose` delegates with no origin; a failure after a served step is wrapped the same way
  - `crates/kernel/src/types/error.rs` (`WorkflowAborted`, `served_attributions`); `crates/kernel/src/types/wire.rs` and `crates/gateway/src/engine/util.rs` (codes delegate to the source)
- **Acceptance**
  - `execute_consensus(spec, input)` and `execute_purpose(..)` remain identity-less by shape and are refused under `require_auth`. Their `_for` siblings are the identity-carrying entry points, so no public API always errors.
  - A slot's `InvalidConfig` is not propagated, because `execute_panel` uses that variant for a slot dropped under strict distinctness (`panel.rs`, the strict arm near line 92). Configuration faults that would hit every leg are caught by the pre-flight instead.

### S19. Orchestrator runs carry their caller

- **Tests (new `crates/orchestrator/src/executor/tests/caller_caps.rs`, registered like `money_budget.rs`)**
  - `every_gateway_call_a_run_makes_carries_its_caller` (unary and streamed dispatch, and the two selector builders)
  - `two_runs_on_one_scheduler_are_charged_to_their_own_callers` (one `Scheduler`, two runs, a resolver keyed by `RunId`: each run's rows carry its own `subject_id` and `caller_id`)
  - `a_run_paused_and_redriven_by_tick_keeps_its_caller`
  - `a_resolver_error_fails_the_node_and_dispatches_nothing`
  - `a_capped_callers_agent_loop_fails_closed_at_the_cap` (requests cap N, scripted tool-calling loop: exactly N provider calls, node failed with the `QuotaExceeded` text)
  - `a_dollar_capped_callers_streamed_agent_loop_stops_at_the_cap` (dollar cap, streamed turns: the loop stops by `QuotaExceeded` once the charges reach the cap)
  - `a_run_without_a_caller_is_refused_when_identity_is_required`
  - `a_turns_hold_is_bounded_by_the_callers_cap` (caller dollar cap smaller than one model ceiling, no `max_tokens`, no run budget: the dispatched request carries a `max_tokens` such that `requested <= limit`, and the first turn is served)
  - `the_cap_clamp_never_widens_a_callers_own_max_tokens`
- **Files**
  - `crates/orchestrator/src/executor/mod.rs`: `CallerResolver`, the field, `with_caller_resolver`
  - `crates/orchestrator/src/executor/dispatch.rs`, at the two call sites (lines 1302 and 1467): when a resolver is set and `request.auth` is `None`, resolve the caller for `crate::metering::current_run()` and dispatch a clone with `auth` stamped
  - **Bounding the hold.** When the stamped caller has a `CostUsdMillis` limit and the request has no `max_tokens`, set `max_tokens` to the output the smallest such limit affords: `MoneyRates::from_pricing(worst_case_pricing(chain))`, `affordable_output(limit_micros - reserved(est_input))`, capped by `min_max_output_tokens(chain)`. Never raise a value the request already has. When `worst_case_pricing` is `None`, or even `MIN_OUTPUT_TOKENS` is unaffordable, dispatch unclamped and let the gateway decide. This bounds one turn's hold. The gateway reservation remains the enforcement.
  - `dispatch_metered` keeps its copy inline (see the nesting note above `dispatch_metered_stream`); do not add a nested future layer there.
- **Acceptance**
  - The orchestrator has exactly two gateway call sites and both stamp. The four request builders are unchanged.

### S20. Store conformance suite

- **Tests (new `crates/gateway/tests/store_conformance.rs`, `required-features = ["conformance"]`)**
  - `the_in_memory_store_keeps_the_usage_contract`
  - `the_in_memory_store_keeps_the_hard_cap_contract`
  - `the_in_memory_store_expires_its_holds` (with and without a TTL, using `backdate_holds`)
  - `a_store_that_rounds_each_call_to_millis_fails_the_usage_contract` (`#[should_panic(expected = "sub-milli")]`, a wrapper store)
  - `a_store_that_holds_nothing_fails_the_hard_cap_contract` (`#[should_panic]`, a soft wrapper that claims `enforces_hard_caps`)
  - `a_store_that_ignores_the_caller_key_fails_the_hard_cap_contract`
- **Files**
  - New `crates/gateway/src/store_conformance.rs`; `crates/gateway/src/lib.rs` (`#[cfg(feature = "conformance")] pub mod store_conformance;`); `crates/gateway/Cargo.toml` (`conformance = []`, the `[[test]]` entry)
  - `.github/workflows/ci.yml`: a `--features conformance` leg in the `features` matrix, which enumerates features explicitly
- **Acceptance**
  - A consumer can run all three functions against its own store from its test suite.
  - The module is absent from default builds and from the coverage gate.

### S21. llama.cpp chat reports token counts

This slice is separable. It does not gate S1 to S20.

- **Tests (`llama_cpp/mod.rs`)**
  - `usage_counts_the_prompt_and_the_generated_tokens`: a pure helper `usage_from_counts(prompt: usize, generated: usize) -> TokenUsage`, no model needed
  - Extend the existing `#[ignore]` real-model test to assert `usage.input_tokens > 0 && usage.output_tokens > 0`
- **Files**
  - `crates/local-providers/src/adapters/llama_cpp/mod.rs`: `generate_with_usage`; `chat` sets `usage: Some`
  - `crates/local-providers/src/adapters/llama_cpp/streaming.rs`: the terminal chunk carries usage
  - `crates/local-providers/src/adapters/embedded_llama.rs`: chat uses `generate_with_usage`
- **Verification**
  - `cargo clippy -p sensei-local-providers --features llama-cpp --all-targets -- -D warnings`. CI does not run these tests.
- **Acceptance**
  - A llama.cpp chat response has `usage: Some`.
  - Local embed and the other local engines stay usage-less. That is correct and is handled by the rule.

### S22. Documentation sweep

See §8. This is a single docs commit after S20.

## 8. Docs, changelog and site

`docs/CHANGELOG.md`, under `## Unreleased`, gets a `### Breaking` block (the items in §2) and a `### Behaviour changes` block:

- A request without a `router` may not set both `chain` and `model`. A direct request sends the model's `api_model_id`.
- Dollar caps hold before dispatch, skip unpriced candidates, and are refused on a store that does not enforce hard caps.
- Flat-priced calls report a cost without usage.
- A usage-less streamed success records `None` tokens instead of `Some(0)`. A token-priced model with a `per_request` fee whose stream reports no usage records `cost_usd: 0.0` with `cost_basis: unmetered` instead of the fee.
- A mid-stream failure, a timeout and an abandoned call are `Presumed` and charged the candidate's presumption against dollar caps.
- Cache writes are priced. Gemini `output_tokens` includes thinking. Streamed Anthropic usage includes input tokens.
- Reservations are not committed when the row write fails. A row ends the holds it names.
- Consensus and purpose legs inherit the caller. A `QuotaExceeded` or `InvalidRequest` from a leg aborts the consensus. A failure after a served leg is `WorkflowAborted`.
- A streamed agent turn's failure reason is rendered as `all N attempts failed: …`.
- `ceil_micro` saturates on NaN and negative input.

`docs/llms/upgrading.md` gets a new top section, "0.16.x → 0.17.0 (#241 — attribution and caller caps)", containing the §6 re-pin checklist with before-and-after snippets.

Feature docs:

- `docs/features/routing/routing-and-selection.md`
  - Rewrite "Injection at execute time" (lines 308-336): the dispatched id is always the candidate's `api_model_id`; `chain` plus `model` is refused.
- `docs/features/routing/fallback-chains.md`
  - Add a row for `WorkflowAborted`. `docs_sync_capabilities::the_fallback_table_answers_for_every_gateway_error_variant` requires one row per `GatewayError` variant.
- `docs/features/governance/budget-and-cost.md`
  - Add `CostBasis`, `Attribution`, `Cost::request_fee()` and the costing table.
  - Fix the stale statements the sweep touches: lines 134 and 360 (`per_request` is included), line 311 (an unpriced model is skipped under a budget), line 31 (a per-account quota exists), line 179 (enforcement is `BudgetGate`).
  - Keep the accurate note that `BudgetExceeded` is never raised.
- `docs/features/governance/subscription-quota.md`
  - `CallerCap`, `require_auth` (identity, not a cap), the cost hold and how it is sized, the hard-cap contract, hold lifetime and TTL, micro-USD accounting, `subject` and `requested`.
  - Replace the "soft guard" wording for dollars at lines 108 and 163-165.
- `docs/features/governance/usage-metering.md` and `docs/features/governance/README.md`
  - The `cost_basis`, `charged_usd_micros` and `caller_id` columns.
- `docs/features/observability/persistence-store.md`
  - The new row fields, `UsageTotals.cost_usd_micros`, `enforces_hard_caps`, the hard-cap contract, `store_conformance`.
- `docs/features/observability/tracing-and-attempts.md`
  - Attribution on the response, `Done`, `Error` and the exhaustion errors. Per-attempt detail is limited to `Attempt.{tokens, cost}`.
- `docs/features/inference/capabilities-and-adapters.md` and `docs/features/inference/providers.md`
  - The §3 table. How to price media (`per_request`), free local models (explicit zero) and cache writes.
  - Keep every `` | `adapter` `` matrix row: `docs_sync_capabilities::both_capability_matrices_have_a_row_for_every_registering_adapter` checks them in this file and in `docs/features/README.md`.
- `docs/features/local/embedded-inference.md`
  - Zero pricing; llama.cpp usage.

Design docs:

- `docs/design/subscription-quota-auth.md`: mark D3 and the "no per-user sub-quotas" non-goal as superseded by #241. More than two metering keys remains a non-goal.
- `docs/design/quota-hard-limits-and-calendar-windows.md`: Part A now covers dollars; replace the TTL and sweep sketch with the hard-cap contract.

LLM docs and skills:

- `docs/llms/recipes.md`: a recipe for debiting a wallet from `attribution`, one for capping a user, one for implementing the hard-cap contract; fix the `AuthContext` literal at line 194.
- `docs/llms/quickstart.md`, `docs/llms/configuration.md`: `require_auth`, pricing guidance.
- `docs/llms/custom-adapters.md`: report usage or be `Unmetered`; report usage on a rejected response.
- `docs/llms/observability.md`.
- `docs/non-rust-surface.md:55-63`: add `attribution`, `attempts`, `finish_reason`; remove the non-existent `degraded` field.
- `docs/skills/using-gateway/SKILL.md:169-175`: single source, copied into the site at build time.

Other surfaces:

- `README.md`.
- `site/src/lib/data.ts:73-75,99-100` (budget and credentials cards: attribution on every call; per-caller caps held before spend).
- `docs/CHECKPOINT.md`.

Doc-sync tests that pin files this sweep edits:

- `crates/gateway/tests/docs_sync.rs` reads `docs/llms/quickstart.md`, `README.md` and `site/src/lib/data.ts`. It asserts the quickstart `tag = "v{workspace version}"`, the README crate map (14 names), the FastEmbed "DEFERRED" and "inert placeholder" wording, and the literal "Fourteen crates" in `data.ts`.
- `crates/gateway/tests/docs_sync_capabilities.rs` requires a row per `GatewayError` variant in `docs/features/routing/fallback-chains.md` and a `` | `<adapter>` `` row per registering module in both capability matrices.
- `crates/decision-bench/tests/readme.rs` and the `execution-graph.md` check in `crates/orchestrator-core/src/graph.rs` are not touched by this work but run in the same suites.
- The S22 gate is `cargo test -p sensei-gateway --test docs_sync --test docs_sync_capabilities`.
- No crate is added, so the crate count and README map stay as they are.
- At release, `make bump` rewrites the `tag = "v…"` pins in `README.md` only (`Makefile:162`). The quickstart tag must be edited by hand in the release commit, or `quickstart_dependency_matches_the_published_crate` fails. The last two releases needed a follow-up commit for exactly this (`d21f9a4`, `397df21`).

CI gates to satisfy:

- `cargo fmt --all --check`.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`, plus the per-feature matrix in `.github/workflows/ci.yml` (`local`, `--no-default-features`, `metrics`, `local-*`, the provider-crate legs, and the new `conformance` leg).
- `python3 scripts/docs-paths-check.py`. Every `crates/...` path cited in docs must exist, so cite `crates/gateway/src/engine/attribution.rs` and `crates/gateway/src/store_conformance.rs` only once they do.
- `RUSTDOCFLAGS=-D warnings cargo doc --workspace --no-deps`. Check the intra-doc links in the new doc comments.
- MSRV 1.91.1.
- `cargo audit`.
- `bun run check && bun run test && bun run build` in `site/`.
- Gateway line coverage at or above 80% (`make cov-check`).

## 9. Open questions and recommended defaults

Build with the defaults. None of these blocks a slice. Questions the review settled are recorded with their decision.

1. **Do failed and rejected calls count against a caller's cap?** Default: a cap counts what was charged.
   - A failure before billing counts one request and $0.
   - An outcome-unknown failure counts its presumption.
   - A content-filtered or verification-rejected call counts its real cost.
   - There is no void or credit API. "Free to the user" is decided in the consumer's wallet from the attribution.
2. **Unpriced candidate under a dollar cap.** Decided: skip the candidate, do not refuse the call. This matches `BudgetGate` and is deterministic per candidate.
3. **Should the hold be opt-in per limit?** Default: no knob. Every `cost_usd_millis` limit holds.
   - The catch is that an existing deployment with dollar limits will see refusals while `used < limit` when callers omit `max_tokens`. `requested` on the error shows the hold.
   - If a soft mode is wanted, add `QuotaLimit.enforcement` later.
4. **Infer "free" from `Plane::Local`, `CatalogMeta.free` or `cost_band`?** Decided: no. Operators declare an explicit zero price. See the appendix.
5. **Dropped streams and cancelled calls.** Decided: they write a `Presumed` row charged at the serving candidate's presumption. Alternative, if the drop guard proves troublesome: no guard, and the hold stays until it expires.
6. **Hold TTL default.** Default: none. A hold nothing ended counts until its window passes, which is the fail-closed choice. The operator sets a TTL on the store to bound what a crash or deploy strands. A TTL trades integrity for availability and should exceed the longest expected call.
7. **Which failures are "outcome unknown"?** Default: timeouts, non-connect transport errors, faults after a stream started, abandonment. A provider's own error response (any status) is `Unbilled`. Alternative: treat 5xx as unknown too; rejected because a provider outage would then drain a caller's cap.
8. **A dollar limit on a store that does not enforce hard caps.** Default: refuse, at build and per request. Alternative: allow with a `warn!` and a soft check. Rejected because the cap would then engage only after spend and fail open on store faults.
9. **Shorter or calendar windows.** Default: out. Rolling day, week and month are unchanged.
10. **Per-run caller.** Decided: `CallerResolver`, not a `RunStarted` field and not a per-executor value.
11. **Orchestrator reaction to `QuotaExceeded`.** Default: node failure (the existing classification). A human-on-the-loop pause with a "raise cap" action is a follow-up.
12. **`StreamEvent::Done.{tokens, cost}`.** Decided: removed. `model` stays.
13. **Per-unit media pricing.** Default: out. Use flat `per_request`. An image request with `n > 1` is charged one fee.
14. **Structured `WireError` fields for non-Rust consumers.** Default: out. `code: "quota_exceeded"` and the message (which now includes `requested`) remain.
15. **Granularity of limits.** Default: limits stay in milli-USD (config compatibility) and accounting is in micro-USD. Add `MeterUnit::CostUsdMicros` only if a consumer needs sub-milli limits.
16. **A workflow-level reservation for consensus.** Default: out. Legs reserve individually and a refusal aborts the workflow with the paid legs attributed. A single up-front reservation would avoid paying for legs of a consensus that cannot finish; it needs a hold that several rows settle.
17. **Clamp `max_tokens` in the engine to what a cap affords?** Default: no. The orchestrator bounds its own turns (S19). An engine-side clamp would silently shorten replies for every consumer.
18. **`require_auth`.** Kept, although the issue does not ask for it. An anonymous request that skips every cap (G12) is a bypass the operator cannot otherwise close. It requires an identity, not a cap, and the docs say so.
19. **`error_type` on rows.** Default: unchanged (the error's message). Routing it through the error code would drop information consumers read today. I1 is stated for what this work enforces.
20. **`cache_write_per_1k`.** Default: ship S3d in 0.17.0. If the 41-literal sweep is unwanted in this release, defer it; cache writes are still priced at the input rate by S3c.

## Appendix: Rejected findings

Findings not listed here were accepted and are reflected above. These were rejected, or accepted in a different form, after checking the code.

1. **"`make bump` rewrites the quickstart tag."** False. `Makefile:149-162` rewrites `crates/*/Cargo.toml`, `site/package.json` and the `tag = "v…"` pins in `README.md` only; `grep quickstart Makefile` finds nothing. Commits `d21f9a4` and `397df21` ("fix(docs): quickstart tag tracks v0.1x.0") are the manual follow-ups. The rest of that finding (the doc-sync tests exist and gate S22) is accepted; §8 says the quickstart tag is a hand edit.

2. **"Propagate a slot's `InvalidConfig` from the debate unchanged."** Rejected for `InvalidConfig` only. `execute_panel` itself assigns `Err(GatewayError::InvalidConfig("dropped under strict distinctness…"))` to a slot that collided under a strict panel (`crates/gateway/src/engine/panel.rs`, the strict arm near line 92). Propagating that variant would abort a consensus on a designed per-slot drop. `QuotaExceeded` and `InvalidRequest` are propagated. Configuration faults that would hit every leg (no store, a store that does not hold) are caught once by the pre-flight in S18.

3. **"Cost a model as zero and `Priced` when `CatalogMeta.free` or `cost_band: Free` says free."** Rejected.
   - `catalog::cost_band` derives `Free` from `pricing: None` (`crates/gateway/src/catalog/mod.rs:20-22`), so the rule would make every unpriced model free.
   - `FreeTier` describes an allowance (`monthly_tokens`, `credit_tokens`, `pool_key`), not a price; a call past the allowance is billed.
   - The library states the opposite rule in three places: the `ModelPricing` doc ("unpriced is never treated as free … only an explicit zero means free", `crates/kernel/src/types/config.rs:90-93`), `Gateway::worst_case_pricing` (`crates/gateway/src/engine/mod.rs:781-786`), and the orchestrator's `Refusal::Uncosted`.
   - The other half of the finding is accepted: unpriced candidates are skipped, not refused, and the demo local model gets an explicit zero (S14).

4. **"Keep an engine-side in-process hold ledger that is always added to `used`" (option a).** Not taken; option (b) of the same finding was, as `enforces_hard_caps`. An engine ledger would double-count against a store that already holds unless the engine also knew whether the store holds, which is option (b) anyway. It would also cover only one process.

5. **"Generate `call_id` before `reserve` and make it the reservation id; no trait signature changes."** Not possible as stated. `reserve` returns a `Reservation` whose id the store mints (`Uuid::new_v4()` in both the default and the `InMemoryStore` body), and with a caller key a call holds two reservations. The same goal is met by the row naming the reservations it settles (`InferenceCall.reservations`, hard-cap contract clause 4).

6. **"Otherwise `--no-verify` for the test commit only."** Rejected in favour of the stricter protocol another finding proposed: the red commit carries compiling stubs and passes `make lint`. The two findings conflict, and the hook exists to keep every commit lint-clean.

7. **"Journal the caller on `RunStarted` beside the budget."** The alternative offered in the same finding (a `CallerResolver`) was taken instead, for the reasons in §2.7.

8. **"Unboxed, `Done` would trip `clippy::large_enum_variant`" (the original spec's claim, which a finding asked to confirm with a build).** Not confirmed, because nothing was built. The claim is withdrawn. The `Box` stays for the stack-size reason the code already documents for `routing`.

9. **"A new crate trips `readme_covers_all_crates` and 'Fourteen crates'."** True but not applicable. The conformance suite is a cargo feature of `sensei-gateway`, so no crate is added.

10. **"Drop `require_auth`; it is not in the issue."** Kept, with the finding's conditions met: it is documented as requiring identity and not a cap, and consensus and purpose each gain an identity-carrying entry point in S18 so no public API always errors under it.

11. **"Route `RowFacts.error_type` through the error's code."** Not taken; the finding's other option was. I1 is narrowed to what this work enforces, and the existing message passthrough is listed as out of scope (§1.5, Q19).
