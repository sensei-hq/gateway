---
title: Fallback Chains
doctype: feature
module: routing
status: implemented
source: crates/gateway/src/engine/mod.rs, crates/kernel/src/types/config.rs
---

# Feature: Fallback Chains

- **Crate:** `gateway`
- **Primary source:**
  - `crates/kernel/src/types/config.rs` — `FallbackChainConfig`, `ChainEntry`, `FallbackTrigger`
  - `crates/kernel/src/types/error.rs` — `GatewayError::should_trigger_fallback`
  - `crates/gateway/src/engine/mod.rs` — `Gateway::execute` (the candidate walk)
  - `crates/gateway/src/selection.rs` — candidate resolution / ordering
  - `crates/kernel/src/types/trace.rs` — `Attempt`

---

## 1. What a fallback chain is

A **fallback chain** is an ordered list of `(model, router)` candidates for a
single capability, plus a set of error conditions that are allowed to advance
from one candidate to the next. When a request runs, the engine walks the
candidates in priority order; if a candidate fails with an error that the
chain's `fallback_triggers` name, the engine *falls through* to the next
candidate. If it fails with any other error, the walk stops.

> Since SP-ROUTE-1, priority order is the **default** order, not the only one. A
> caller can override it per request via `InferenceRequest.routing`
> (`sort` / `only` / `ignore` / `order`), and entries that share a `priority`
> are load-balanced rather than kept in authoring order. See
> [provider routing preferences](provider-preferences.md).

Use a chain when you want a request to degrade gracefully across providers or
models — e.g. try a cheap local model first, fall back to a hosted model on
timeout or provider outage — without the caller having to retry or re-route by
hand. A caller opts into a chain either by pinning it by name
(`InferenceRequest.chain`) or by leaving model/router/chain unset and letting
capability-based resolution pick one (see §4).

> A chain is **not** a retry policy. Each candidate is attempted **once**; a
> trigger moves to the *next* candidate, it does not re-run the same one. Retry
> semantics (`GatewayError::is_retryable`) are a separate concept — see §6.

---

## 2. Configuration types

### `FallbackChainConfig`

The chain itself. Keyed by its `id` inside `GatewayConfig.chains`.

```rust
pub struct FallbackChainConfig {
    pub id: String,
    pub capability: Capability,
    pub models: Vec<ChainEntry>,
    pub fallback_triggers: Vec<FallbackTrigger>,
}
```

| Field               | Type                    | Meaning |
| ------------------- | ----------------------- | ------- |
| `id`                | `String`                | Chain identifier. Also the tie-breaker for capability-based selection (lowest id wins — see §4). |
| `capability`        | `Capability`            | The capability this chain serves. Capability-based resolution matches on this. |
| `models`            | `Vec<ChainEntry>`       | The candidate entries. Walked in ascending `priority` order, **not** slice order. |
| `fallback_triggers` | `Vec<FallbackTrigger>`  | Which failure conditions are allowed to advance to the next candidate. An **empty** vec means *no* error triggers fallback (the walk stops on the first failing candidate), with one exception: `InputRejected` always advances (see §3). |

### `ChainEntry`

One candidate within a chain.

```rust
pub struct ChainEntry {
    pub model: String,
    pub router: Option<String>,
    pub api_model_id: Option<String>,
    pub priority: u8,
}
```

| Field          | Type              | Meaning |
| -------------- | ----------------- | ------- |
| `model`        | `String`          | Registry id of the model (key into `GatewayConfig.models`). Note: singular `model`, not `models`. |
| `router`       | `Option<String>`  | Router to run this model on. When `None`, resolution falls back to the model's own `provider` (`selection.rs::resolve_chain`). |
| `api_model_id` | `Option<String>`  | Override for the provider-facing model id. When `None`, resolution uses `ModelConfig.api_model_id`, and if that is also `None`, the registry `model` id itself. |
| `priority`     | `u8`              | Sort key. Entries are sorted ascending by `priority` before the walk; lower numbers are tried first. **Entries that TIE on `priority` form a load-balanced pool** whose internal order is drawn per request — see [provider routing preferences](provider-preferences.md#8-determinism). |

> **Note (field ownership).** `id`, `capability`, `models`, and
> `fallback_triggers` live on `FallbackChainConfig`; `router`, `api_model_id`,
> and `priority` live on `ChainEntry`. `ChainEntry` has a singular `model`
> field, not a `models` collection, and has no `capability`/`fallback_triggers`
> of its own — those are chain-wide.

### `FallbackTrigger`

Serialized `snake_case` (e.g. `"rate_limit"`).

```rust
pub enum FallbackTrigger {
    RateLimit,
    Timeout,
    ProviderError,
    ModelUnavailable,
    BudgetExceeded,
}
```

| Variant            | Falls through when the candidate returns… |
| ------------------ | ----------------------------------------- |
| `RateLimit`        | `GatewayError::RateLimit` — the provider rate-limited the request (optionally with `retry_after_ms`). |
| `Timeout`          | `GatewayError::Timeout` — the request exceeded the adapter's time budget. |
| `ProviderError`    | `GatewayError::ProviderError` — a provider-side failure (message + optional HTTP `status`). |
| `ModelUnavailable` | `GatewayError::ModelUnavailable` — the model is not available on that adapter. |
| `BudgetExceeded`   | `GatewayError::BudgetExceeded` — the estimate exceeded the remaining budget. |

Each variant enables fallback for exactly one `GatewayError` variant. A trigger
only has effect if the matching error is actually returned *and* the trigger is
present in the chain's `fallback_triggers`.

---

## 3. The fallback decision

The whole trigger/no-trigger decision lives in one method
(`types/error.rs`):

```rust
pub fn should_trigger_fallback(&self, triggers: &[FallbackTrigger]) -> bool {
    // SP-DEC-3 D5: an input the candidate cannot serve falls back whatever the trigger set.
    if matches!(self, GatewayError::InputRejected { .. }) {
        return true;
    }

    if triggers.is_empty() {
        return false;
    }
    match self {
        GatewayError::RateLimit { .. }        => triggers.contains(&FallbackTrigger::RateLimit),
        GatewayError::Timeout { .. }          => triggers.contains(&FallbackTrigger::Timeout),
        GatewayError::ProviderError { .. }    => triggers.contains(&FallbackTrigger::ProviderError),
        GatewayError::ModelUnavailable { .. } => triggers.contains(&FallbackTrigger::ModelUnavailable),
        GatewayError::BudgetExceeded { .. }   => triggers.contains(&FallbackTrigger::BudgetExceeded),
        // Auth and AllAttemptsFailed never trigger fallback
        GatewayError::Authentication { .. }
        | GatewayError::AllAttemptsFailed { .. }
        | GatewayError::NoCandidates { .. }
        | GatewayError::NotConfigured
        | GatewayError::Network(_)
        | GatewayError::Serialization(_) => false,
        // Handled by the early return above (D5); unreachable here.
        GatewayError::InputRejected { .. } => true,
    }
}
```

Which errors can vs. cannot advance the walk:

| `GatewayError` variant  | Fallback? | Rationale |
| ----------------------- | --------- | --------- |
| `RateLimit`             | if listed | Transient provider condition; another provider may succeed. |
| `Timeout`               | if listed | Transient; another candidate may be faster/healthier. |
| `ProviderError`         | if listed | Provider-side failure; another candidate may work. |
| `InputRejected`         | **always** | This candidate cannot serve this request's *input* (an image sent to a host that ignores images, a state or question over the window) while the endpoint itself is healthy. Advances the walk whatever `fallback_triggers` holds (even empty), is never retryable, and is never recorded as an endpoint failure, so it does not count toward the circuit breaker. |
| `ModelUnavailable`      | if listed | This model/adapter can't serve it; try the next. |
| `BudgetExceeded`        | if listed | A cheaper candidate later in the chain may fit the budget. |
| `Authentication`        | **never** | A bad/missing credential will not be fixed by another candidate; failing over would mask the misconfiguration. |
| `TokenExpired`          | **never** | A 401 on a bearer credential (gh#36): a refresh signal for the consumer, not a candidate fault — failing over would hide the expiring token. Never locks out either. |
| `Network(_)`            | **never** | Local/transport failure, not attributable to the candidate. |
| `Serialization(_)`      | **never** | Bug in the request/response shape; retrying elsewhere won't help. |
| `NoCandidates`          | **never** | Raised before the walk; not an in-walk failure. |
| `NotConfigured`         | **never** | Raised before the walk. |
| `AllAttemptsFailed`     | **never** | This *is* the terminal error the walk produces. |
| `InvalidRequest`        | **never** | Raised before the walk: the request is malformed for every candidate (e.g. a decision call with no questions). Not retryable either. |
| `Unsupported`           | **always** | The adapter cannot perform the sub-operation (e.g. streaming, or a structured-output dialect it does not take); the next candidate may support it (gh#103). Advances whatever `fallback_triggers` holds; not a provider fault. |
| `StructuredOutputInvalid` | **never** | The provider answered and billed, but the reply does not satisfy the request's `response_format` (gh#239). Falling back would spend again without recording the first reply's charge in the call's single ledger row, so the rejection is terminal whatever the triggers say; a caller retry sets `routing.ignore` from the error's adapter/model. Never retryable. |
| `QuotaExceeded`         | **never** | A per-subject hard stop, not a provider fault. |
| `ModelNotReady`         | **never** | A still-provisioning model, not a provider fault. |
| `AllGated`              | **never** | Raised before the walk: every candidate was gated (cooldown, breaker, lockout, budget, window). |
| `InvalidConfig`         | **never** | A configuration error; no candidate can fix it. |
| `WorkflowAborted`       | **never** | A whole-workflow outcome (gh#241 S18): a consensus/purpose run stopped mid-flight, naming the source failure and every leg already paid for. Not a candidate fault to elect fallback on; its retryability delegates to the source. |

Two guards to keep in mind:

- **Empty `triggers` ⇒ `false` for everything except `InputRejected`, which
  always advances (D5).** A chain with no `fallback_triggers` (or a
  direct/capability path that resolved no chain — see §4) treats every other
  failure as fatal and stops on the first failing candidate.
- **`InputRejected` is neutral to exhaustion (D5).** It is not a gate and not an
  endpoint fault: a chain whose other candidates were gated pauses on *those*
  gates (`AllGated`); a chain with only rejections ends
  `AllAttemptsFailed { retryable: false }`; a rejection beside a hard failure
  stays retryable. It is never recorded by the circuit breaker, lockout,
  cooldown or performance recorders, and its stream error code is
  `"input_rejected"`.
- **`Authentication` is scoped to its router, not a chain-wide stop (gh#196).**
  `should_trigger_fallback` still returns false for auth (asserted by
  `auth_error_never_triggers_fallback` in `error.rs`), but the walk classifies
  first: a terminal limit (401 / credits) dead-routers its own router —
  same-router candidates are skipped un-attempted — and walks on to candidates
  on other routers with their own credentials, on both the unary walk
  (`StepOutcome::DeadRouter`) and the streaming pre-first-byte walk
  (`execute_stream`). A chain entirely on the dead router exhausts as gated
  with a rotate-the-credential remedy (see `execute_stops_on_auth_error` and
  the streaming gh#196 tests in `engine/tests.rs`).

---

## 4. How the engine walks candidates

`Gateway::execute` (`engine/mod.rs`) is the orchestrator. In order:

1. **Guard.** Clone the config; if `routers`, `models`, and `chains` are all
   empty, return `GatewayError::NotConfigured`.
2. **Resolve candidates.** Build `SelectionCriteria` from the request and call
   `ModelSelectionService::select_all`. Resolution is 3-tier
   (`selection.rs::resolve_candidates`):
   - **Tier 1 — direct:** `router` set, or `model` set with no `chain`. Yields
     at most one candidate and **no chain** (`chain: None`).
   - **Tier 2 — named chain:** `chain` set → look up that chain.
   - **Tier 3 — capability:** nothing pinned → pick the chain whose
     `capability` matches, breaking ties by **lowest `id`** (deterministic;
     `HashMap` order is not stable — see the `#80` note in `resolve_by_capability`).
   Within a chain each entry is validated (router exists + enabled, the request's
   own `only`/`ignore` preferences, model supports the capability, cooldown,
   circuit breaker, model lockout, budget, context window), then the surviving
   candidates are ordered by a `RoutingStrategy` resolved **per request**. The
   default is ascending `priority`, load-balanced within any equal-priority
   group; `InferenceRequest.routing` can replace that ordering (`sort`) or
   re-rank it (`order`) — see
   [provider routing preferences](provider-preferences.md). Failing candidates go
   to `skipped`, not to `all_candidates`. So the engine only ever walks
   pre-validated candidates.
3. **No candidates ⇒** `GatewayError::NoCandidates { capability, skipped }` —
   `skipped` being the per-candidate `"router:model — reason"` diagnostics, so a
   filter (or a typo'd `only`) that rejected everything says so rather than
   rendering as a bare "no candidates available".
4. **Triggers.** `fallback_triggers` are read from the resolved chain, or an
   **empty slice** when there is no chain (tier 1 direct, or an unresolved
   chain). Direct requests therefore never fall through.
5. **Walk.** For each candidate, in order, with a 1-based `sequence`:

   ```text
   ┌─ get adapter for candidate.router
   │   └─ not registered  → record Failed attempt (fallback_triggered = false),
   │                        then ALWAYS continue to next candidate
   ├─ execute(candidate.router_config, request)
   │   ├─ Ok(resp)  → circuit_breaker.record_success
   │   │              record Success attempt, attach all attempts to resp,
   │   │              set resp.model = candidate.model, return Ok
   │   └─ Err(e)    → circuit_breaker.record_failure
   │                  should_fallback = e.should_trigger_fallback(triggers)
   │                  record Failed attempt (fallback_triggered = should_fallback)
   │                  if should_fallback { continue } else { break }
   └─
   ```

6. **Exhausted / broken.** After the loop, join every attempt's error into one
   string and return
   `GatewayError::AllAttemptsFailed { attempts: <count>, errors }`.

### Model injection during the walk

Every candidate is sent its own resolved `api_model_id`, so chain/registry
selection drives the provider model
(`chain_selection_injects_resolved_api_model_id` covers this). A request that
walks a chain cannot also carry `request.model`: with no `router`, the pair is
refused as `InvalidRequest` before the walk starts
(`a_chain_request_cannot_pin_a_different_model`).

### Fall-through vs. break — summary

- **Fall through (continue):** adapter execution returned an error *and*
  `should_trigger_fallback(triggers)` was `true`.
- **Break (stop):** adapter execution returned an error and
  `should_trigger_fallback` was `false` (non-trigger error, or empty triggers; `InputRejected` is the one
  error that never breaks on either count).
  The remaining candidates are **not** tried; the walk falls out to
  `AllAttemptsFailed`.
- **Special case — unregistered adapter:** if no adapter is registered for
  `candidate.router`, the engine records a Failed attempt and **always
  `continue`s** to the next candidate. This path does *not* consult
  `should_trigger_fallback`, and the recorded attempt has
  `fallback_triggered = false` even though the walk advanced. See §6.

---

## 5. Interaction with attempt tracing

Every step of the walk pushes an `Attempt` (`types/trace.rs`) onto a local
`Vec<Attempt>`:

```rust
pub struct Attempt {
    pub sequence: u8,            // 1-based position in the walk
    pub adapter: String,        // candidate.router
    pub model: String,          // candidate.model (registry id)
    pub api_model_id: String,   // resolved provider-facing id
    pub status: AttemptStatus,  // Success | Failed
    pub duration_ms: u64,       // measured with Instant per candidate
    pub tokens: Option<TokenUsage>,
    pub cost: Option<f64>,
    pub error: Option<String>,          // err.to_string() on failure
    pub fallback_triggered: bool,       // = should_trigger_fallback result
}
```

Behavior worth knowing:

- **One `Attempt` per candidate touched**, including candidates whose adapter was
  missing (status `Failed`, error `"no adapter registered for router '…'"`).
- **`fallback_triggered`** records whether *that* failure was a trigger. On a
  successful attempt it is `false`; on the missing-adapter path it is `false`
  even though the walk continued (see the caveat in §6).
- **On success**, the accumulated attempts are attached to
  `response.attempts` and returned to the caller (`execute_records_attempts`),
  so a winning-after-fallback response carries the full failed-then-succeeded
  history. `response.model` is set to the *winning* candidate's registry
  `model` id.
- **On total failure**, the structured `Vec<Attempt>` is **not** returned. Only
  its error strings survive, flattened into `AllAttemptsFailed.errors` as
  `"[adapter:model] <error>; …"`. Callers that need the structured trace on the
  failure path do not get it from `execute` today.
- The engine also feeds the circuit breaker per attempt
  (`record_success` / `record_failure` keyed on `"router:model"`), which
  influences whether a candidate is even offered on the *next* request (open
  breakers are filtered out during selection as `skipped`).

---

## 6. Notes, caveats, and surprises

- **`is_retryable` ≠ `should_trigger_fallback`.** They diverge on two variants:
  - `Network(_)` **is** retryable but **never** triggers fallback.
  - `BudgetExceeded` is **not** retryable but **can** trigger fallback (if
    `BudgetExceeded` is in the trigger set).
  So "retryable" and "fails over to the next candidate" are genuinely different
  predicates; do not assume one implies the other.
- **Unregistered adapters bypass the trigger check.** A missing adapter always
  advances the walk regardless of `fallback_triggers`, and its `Attempt` is
  recorded with `fallback_triggered = false`. This is an intentional skip, but
  it means `fallback_triggered = false` does **not** guarantee the walk stopped
  at that step — read `status` and position together.
- **Direct (tier-1) requests never fall over.** Tier-1 resolution returns
  `chain: None`, so the engine uses an empty trigger slice and one candidate;
  any failure yields `AllAttemptsFailed` with a single attempt.
- **Terminal error is always `AllAttemptsFailed`,** even when the underlying
  cause was a single non-trigger error (e.g. auth). The *reason* is preserved
  only inside the `errors` string, not as a typed variant.
- **`FallbackTrigger` serializes `snake_case`;** config authors write
  `"rate_limit"`, `"provider_error"`, `"model_unavailable"`,
  `"budget_exceeded"`, `"timeout"`.

## Scenarios

```gherkin
Feature: Fallback chains
  Scenario: A triggerable error falls over
    Given a chain [modelA, modelB] with fallback_triggers including rate_limit
    And modelA returns a rate_limit error
    Then the walk continues and modelB serves the request
  Scenario: A non-triggerable error stops the walk
    Given modelA returns an Authentication error (not in triggers)
    Then the walk breaks and the error is returned (modelB is not tried)
  Scenario: Success carries the attempts trail
    Given modelA fails (triggerable) and modelB succeeds
    Then the response.attempts records both the failed and the successful attempt
```
