---
title: Subscription Quota
doctype: feature
module: governance
status: implemented
source: crates/gateway/src/engine/mod.rs, crates/kernel/src/types/config.rs
---

# Feature: Subscription / Quota Metering (AUTH)

- **Status:** Reference (reflects code as of gh#241)
- **Crate:** `gateway`
- **Primary sources:** `src/types/config.rs`, `src/types/request.rs`, `src/store.rs`, `src/types/error.rs`
- **Live wiring:** `src/engine/mod.rs` (`Gateway::reserve_quota`, `record_call`)
- **Design:** `docs/design/subscription-quota-auth.md`

---

## 1. What this adds

Alongside the per-token **dollar** metering ([budget-and-cost](budget-and-cost.md)),
the gateway enforces **subscription-style quotas** — "N requests/day", "M
tokens/week" per team — and records every call so burn-rate is queryable. Dollar
metering is untouched; quota runs beside it on integer counters.

Three moving parts, all opt-in and additive:

1. **Recording** — the engine persists each terminal call to a `GatewayStore`.
2. **Enforcement** — a pre-flight guard refuses an over-quota subject before any
   provider is contacted.
3. **Attribution** — recorded usage is tagged with the caller's subject + tier.

With no `auth` on the request, none of this engages and behaviour is exactly as
before (quota is per-subject; a subject-less request has nothing to charge) — unless
`require_auth` is set (§3): then an auth-less request is **refused** with
`InvalidRequest` on every path (unary, streamed, panel, consensus, purpose,
orchestrator dispatch), because identity is required even when no cap applies. With
quota limits configured but no store attached, the gateway **fails closed** —
construction refuses the pairing on the checked paths, and the first authed
request is refused on the unchecked one (gh#198) — instead of silently serving
unenforced.

## 2. Boundary — what the library does NOT do

The gateway is a library: it does **not** implement OAuth, validate tokens, or
resolve identity → tier. The consumer (with Kavach) authenticates the caller,
resolves their team + tier, and passes a small **auth context** per request. The
gateway applies the **operator-configured** limits for that tier and records usage.
(Same pattern as provider keys: the daemon injects `RouterConfig.api_key`; the
library never fetches a secret itself.)

## 3. Configuration (config-at-init) — `src/types/config.rs`

Constraints are provided at gateway initialization, alongside routers/models/chains,
via `GatewayConfig.constraints`. Empty ⇒ nothing is enforced.

```rust
pub struct ConstraintsConfig {
    pub tiers: HashMap<String, TierConstraints>, // keyed by tier label
    pub default: Option<TierConstraints>,        // used when tier absent/unknown
    pub require_auth: bool,                      // gh#241: refuse auth-less requests
}
pub struct TierConstraints {
    pub quota: Vec<QuotaLimit>,                            // apply to all modalities
    pub per_capability: HashMap<Capability, Vec<QuotaLimit>>, // modality overrides
}
pub struct QuotaLimit { pub unit: MeterUnit, pub window: Window, pub limit: u64 }

pub enum MeterUnit { Requests, InputTokens, OutputTokens, TotalTokens, CostUsdMillis }
pub enum Window    { Day, Week, Month }   // rolling: start = now − period
```

`constraints` is `#[serde(default)]`, so existing configs (and configs from
older consumers) deserialize unchanged. `require_auth` (gh#241) requires identity,
not a cap: with it set, a request carrying no `AuthContext` is refused
(`InvalidRequest`) before selection on every entry point — an identified call with
no limits still serves.

A windowed **dollar** cap is expressed as `QuotaLimit { unit: CostUsdMillis, .. }` —
integer milli-USD in config. At runtime the money is micro-USD: the pre-call hold is
computed in micros (the dearest attemptable candidate's worst case, §5), recorded
usage sums each row's `charged_usd_micros`, and the comparison scales the milli limit
to micros — sub-milli calls accumulate exactly instead of rounding away per call.

## 4. Auth context on the request — `src/types/request.rs`

```rust
pub struct AuthContext {
    pub subject_id: Uuid,       // team/tenant the call is metered against
    pub tier: Option<String>,   // selects the configured TierConstraints
    pub caller: Option<CallerCaps>, // gh#241 S16: per-caller key + own limits
}
// InferenceRequest.auth: Option<AuthContext>   (skipped on the wire when None)
```

Opaque ids only — no tokens. `None` ⇒ the call is recorded without a subject and no
quota is enforced. With `caller` set, the row also folds under `caller.id` and
`caller.limits` are reserved against that key alongside the subject's tier quota
(gh#241 S16); the caller's set never loosens the subject's.

## 5. Enforcement — `Gateway::reserve_quota` (`src/engine/mod.rs`)

In both `execute` and `execute_stream`, after candidate selection but **before the
candidate walk / any provider call**:

1. No `request.auth`, no matching tier constraints, or no limits ⇒ `None` (no
   enforcement; quota is per-subject, and a subject-less request has nothing to
   charge).
2. Resolve the tier: `constraints.tiers[tier]`, else `constraints.default`.
3. Effective limits = tier-wide `quota` ∪ `per_capability[request.capability]`.
4. Limits configured but no store ⇒ `GatewayError::InvalidConfig` (fail closed,
   gh#198 — a declared hard cap must never silently unenforce).
5. Otherwise `GatewayStore::reserve` atomically checks-and-holds this call's
   pre-call deltas against every limit (stores that override it) or reads usage
   and checks (the default soft path). Over ⇒
   `GatewayError::QuotaExceeded { unit, window, limit, used, subject, requested }` —
   `subject` is the key refused (a caller id for caller caps) and `requested` the
   delta refused, which for a dollar limit is the hold. A dollar limit (subject or
   caller) against a store that does not hold reservations is refused here with
   `InvalidConfig` instead of soft-checked (gh#241) — and at build time on the
   checked constructor (§7).
6. After dispatch, the held reservation is settled against the terminal row:
   `commit` once the row is recorded (the hold converts to recorded usage at
   actuals); `release` when no row is recorded (e.g. `ModelNotReady`). A row write
   failure does **not** commit — the hold is released and the call settles unheld,
   so a failed ledger write can never strand charged capacity. A row that names
   its holds (`InferenceCall.reservations`) ends them in the same atomic step.

`this_call_estimate` (the deltas): `Requests` → 1; `InputTokens`/`TotalTokens` →
the request's input-token estimate; `OutputTokens` → 0 pre-call (output caps engage
on recorded usage); `CostUsdMillis` → the **hold** when a dollar limit applies —
ceilinged micros of the dearest attemptable candidate's worst case (pessimistic
input estimate + the request's `max_tokens`, else each model's own ceiling, at that
candidate's rates, plus any `per_request` fee) — and 0 when no dollar limit applies.

`QuotaExceeded` is a **hard stop** — per-key, so no other candidate helps. It is
**not** a `FallbackTrigger` (see `should_trigger_fallback`), and in `execute_stream`
it is a setup error returned before any stream. `stream_error_code` maps it to
`"quota_exceeded"`.

## 6. Recording & usage — `src/store.rs`

The engine persists each terminal call (success, terminal failure, streaming
`Done`) to the optional store, attributed via `InferenceCall.subject_id` / `.tier`
(pulled from `request.auth`). Recording is **best-effort**: a store error is
`warn`-logged and never fails the caller's inference.

`GatewayStore::get_usage_since(subject_id, since) -> UsageTotals` aggregates a
subject's usage in a window:

```rust
pub struct UsageTotals {
    pub requests: u64, pub input_tokens: u64, pub output_tokens: u64,
    pub total_tokens: u64, pub cost_usd_micros: u64,
}
```

`InMemoryStore` implements it (test/dev); a real consumer backs it with
`SUM(...) WHERE (subject_id = $1 OR caller_id = $1) AND recorded_at >= $2` — a row
folds under its subject **and** its caller (gh#241). `cost_usd_micros` sums each
row's `charged_usd_micros`, falling back to `ceil(cost_usd × 1e6)` only for rows
written before the column existed. Existing `get_spend_since` /
`get_spend_by_model_since` remain for USD reporting.

## 7. Attaching a store

```rust
let gw = Gateway::new(config, adapters, cb).with_store(Arc::new(my_store));
// …or the checked constructor, which also refuses quota-without-store:
let gw = Gateway::try_new_with_store(config, adapters, cb, Some(Arc::new(my_store)))?;
```

Without `with_store`, the gateway records nothing. With quota limits configured
and no store it fails closed (construction refuses on the checked paths; the
first authed request is refused on the unchecked one). With no quota limits,
no-store stays legal and behaves exactly as before.

gh#241 pairing rule: a **dollar** limit on any tier, or **any** per-caller limit,
additionally requires a store that holds reservations atomically — the checked
constructor refuses the pairing at build and requests fail closed with
`InvalidConfig` until the store returns `true` from `enforces_hard_caps` (the
hard-cap contract, §8). `InMemoryStore::with_hold_ttl` bounds how long an un-ended
hold counts (default: until its window passes).

## 8. Notes / quirks

- **Hard limits via reserve/commit (gh#198; was D3 soft).** Enforcement reserves
  this call's capacity atomically, so concurrent requests for one subject cannot
  all pass and overshoot. Stores that override `reserve` hold the deltas; impls
  that don't keep the previous soft read-then-check (defaulted trait methods —
  non-breaking; override for hard behavior).
- **Hard-cap contract (gh#241).** A store returns `true` from `enforces_hard_caps`
  only if: `reserve` is atomic check-and-hold; `reserve`/`get_usage_since` count a
  row under both its `subject_id` and its `caller_id`; a hold counts until a row
  naming it lands, `commit`/`release` ends it, its window passes, or the store's
  hold TTL does; inserting such a row ends the hold in the same atomic step (never
  double-counted, later `commit` a no-op); `commit`/`release` are idempotent; a
  refusal is `QuotaExceeded` carrying the key and delta. `gateway::store_conformance`
  (feature `conformance`) checks all of it against a store.
- **Orphaned holds expire.** A crash between `reserve` and settlement strands the
  hold only until its window/TTL passes (contract clause 3) — never forever. The
  engine ends every reservation it settles on its terminal paths (including the
  drop guard for abandoned calls, charged at presumption); an orphan means a
  process crash, and in-process holds die with the process anyway.
- **Rolling windows.** `Day`/`Week`/`Month` are `now − {1, 7, 30} days`, not
  calendar-aligned. Billing that needs calendar resets is future work (design D2).
- **Dollar holds are pre-call; output tokens are not.** A `CostUsdMillis` cap holds
  the worst case before dispatch (§5), so concurrent calls cannot jointly overshoot
  it and the crossing call is the one refused. `OutputTokens` still has no pre-call
  estimate (delta 0) and engages on recorded usage.
- **Failed calls count as requests.** A terminal failure is recorded (status
  `Failed`), so it advances the `Requests` counter. Dollars depend on the outcome:
  failed-before-billing charges $0; outcome-unknown failures (timeout, mid-stream
  fault, abandoned) charge the candidate's presumption; rejected-but-billed calls
  charge their real cost. There is no void/credit — "free to the user" is the
  consumer wallet's decision from the attribution.
- **Non-breaking trait extension (gh#198).** `GatewayStore` gained
  `reserve`/`commit`/`release` with default bodies, so existing impls keep
  compiling and keep the soft behavior. Override `reserve` for a hard hold.
- **No PII in logs.** `subject_id` is an opaque `Uuid`; the engine never logs the
  auth context or subject. Consumer store impls own data-retention for attributed
  rows.
```

## Scenarios

```gherkin
Feature: Subscription quota
  Scenario: A request within tier limits passes the pre-flight
    Given an AuthContext whose tier has remaining quota in the window
    Then reserve_quota reserves and the request proceeds
  Scenario: An exhausted quota is terminal
    Given the tier's rolling-window quota is exhausted
    Then reserve_quota returns QuotaExceeded and the request does not fall over
  Scenario: Concurrent requests cannot overshoot a hard limit
    Given twenty concurrent requests against a 5/day limit
    Then exactly five pass and the recorded requests equal five
  Scenario: Quota limits without a store fail closed
    Given quota limits configured and no store attached
    Then the first authed request is refused with InvalidConfig
```
