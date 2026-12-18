---
title: Routing & Selection
doctype: feature
module: routing
status: implemented
source: crates/gateway/src/selection.rs
---

# Routing and Model Selection

This document describes how the `gateway` crate turns an inbound
`InferenceRequest` into a concrete provider call: how routers are configured,
how the `ModelSelectionService` picks candidate models, how the resolved
provider-facing model id is injected into the request, and the three ways a
request can be routed.

Sources:

- `crates/gateway/src/engine/mod.rs` — the `Gateway` orchestrator (`execute`).
- `crates/gateway/src/selection.rs` — `ModelSelectionService`, `SelectionCriteria`.
- `crates/kernel/src/types/config.rs` — `RouterConfig`, `ModelConfig`, `ChainEntry`, `FallbackChainConfig`, `GatewayConfig`.

---

## Overview: from request to provider

`Gateway::execute` drives the whole flow:

1. **Snapshot config.** The `GatewayConfig` is cloned out of an
   `Arc<RwLock<...>>`. If `routers`, `models`, **and** `chains` are all empty,
   it returns `GatewayError::NotConfigured`.

   **Check the request.** `engine::util::preflight` then runs every check that
   needs no candidate, in one fixed order, and returns the first failure as
   `GatewayError::InvalidRequest`: a malformed decision payload, a payload of
   the wrong kind for the capability, two orderings in `routing` (`order` and
   `ranking`), a `chain` beside a `model` with no `router`. The second matters
   for more than the message: left to the walk, a wrong payload failed inside
   every candidate's attempt and counted against each one's circuit breaker.
   `execute_stream` calls the same function at the same point, after it has
   settled that the capability can stream, so a request wrong in several ways
   reports the same fault on either entry point. `preflight` judges one call. A
   panel and a consensus do not check the request they are handed: every leg
   goes through `execute`, so a fault the legs share comes back once per leg
   (inside each slot of an `Ok` panel), and a panel overwrites `chain`, `model`
   and `router` before any leg is checked. Nothing refuses a workflow as a
   whole for a request fault today.
2. **Build `SelectionCriteria`.** The request's `capability`, `model`, `router`,
   `chain`, `budget`, and `routing` (as `preferences`) are copied across.
   `input_tokens` is filled from a rough `estimate_input_tokens` heuristic
   (≈ 1 token per 4 characters of payload text; STT is always `0`).
3. **Resolve candidates.** A `ModelSelectionService` is built over the config
   and the shared `CircuitBreakerManager`, and `select_all` produces an ordered
   `Vec<SelectedModel>`. If it is empty, `execute` returns
   `GatewayError::NoCandidates { capability, skipped }`, where `skipped` carries
   the same per-candidate `"router:model — reason"` diagnostics `AllGated` does
   (empty when selection had nothing to reject at all).
4. **Read fallback triggers.** If a chain was resolved, its
   `fallback_triggers` slice is used; otherwise the trigger set is empty. A
   direct, chain-less request has a single candidate, so there is nothing to
   fall back to; empty triggers stop the walk for every error except
   `InputRejected`, which always advances.
5. **Walk candidates in order.** For each candidate the engine looks up an
   adapter by `candidate.router`, injects the resolved model (see
   [api_model_id resolution](#api_model_id-vs-registry-model-id)), and calls
   `adapter.execute(&candidate.router_config, req)`. Every attempt is recorded
   as an `Attempt` in `response.attempts`.
   - **Success** records `record_success` on the circuit breaker, sets
     `response.model = Some(candidate.model)` (the **registry** id), and returns.
   - **Failure** records `record_failure`; the loop continues to the next
     candidate only if the error `should_trigger_fallback(fallback_triggers)`,
     otherwise it breaks immediately.
   - **No adapter registered** for `candidate.router` records a failed attempt
     and always continues to the next candidate, regardless of the trigger set.
6. **Exhaustion.** If no candidate succeeds, `execute` returns
   `GatewayError::AllAttemptsFailed { attempts, errors }`.

Selection decides *which* provider+model to call; the adapter decides *how* to
call it. The circuit-breaker endpoint key used throughout is
`"{router}:{model}"` built from the **registry** model id, not the provider id.

---

## Router config (`RouterConfig`)

A router is a named provider endpoint. Routers live in
`GatewayConfig.routers` keyed by router id.

```rust
pub struct RouterConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Literal API key — populated by the caller (e.g. daemon resolves it
    /// from Keychain). Takes precedence over `api_key_env` when both are set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}
```

| Field         | Type                      | Notes |
|---------------|---------------------------|-------|
| `adapter`     | `Option<String>`          | Adapter kind the facade builds; `None` (or absent from JSON) means the router id. |
| `url`         | `String`                  | Base endpoint. Required. |
| `api_key_env` | `Option<String>`          | Name of an env var holding the key. Omitted from JSON when `None`. |
| `api_key`     | `Option<String>`          | Literal key, injected by the caller (Keychain). **Takes precedence over `api_key_env`.** Omitted from JSON when `None`. |
| `enabled`     | `bool`                    | Defaults to `true` (via `default_true`) when absent from JSON. |
| `timeout_ms`  | `Option<u64>`             | Optional per-router timeout. Omitted when `None`. |
| `headers`     | `HashMap<String, String>` | Extra request headers. Defaults to empty. |

Only `enabled` is consulted by the selection service. `url`, `api_key`,
`api_key_env`, `timeout_ms`, and `headers` are carried through unread on
`SelectedModel.router_config` and consumed by the adapter at execute time.
`Gateway::refresh_router_keys` lets a caller re-resolve every router's `api_key`
in place (e.g. after a key is set or cleared) without a restart.

---

## Model selection flow

`ModelSelectionService::new(config, circuit_breaker)` borrows the config and
the breaker. Selection is driven by `SelectionCriteria`:

```rust
pub struct SelectionCriteria {
    pub capability: Capability,
    pub model: Option<String>,
    pub router: Option<String>,
    pub chain: Option<String>,
    pub budget: Option<f64>,
    pub input_tokens: Option<u32>,
    pub input_tokens_pessimistic: Option<u32>,
    /// Per-request routing preferences (SP-ROUTE-1). `None` ⇒ default routing.
    pub preferences: Option<RoutingPreferences>,
}
```

`preferences` is copied from `InferenceRequest.routing` at the two production
construction sites (`engine/execute.rs`, `engine/stream.rs`). It drives two
things: the `RoutingPolicyGate` (`only`/`ignore`) and the strategy resolved for
this request (`sort`, then the `order` re-rank). See
[provider routing preferences](provider-preferences.md).

The public entry points are `select` and `select_all`. Both call
`resolve_candidates`, then set `selected = all_candidates.first().cloned()`.
**The two methods are currently identical** (see
[Notes](#notes-and-surprises)); the engine calls `select_all`.

The result is a `SelectionResult`:

```rust
pub struct SelectionResult {
    pub selected: Option<SelectedModel>,
    pub all_candidates: Vec<SelectedModel>,
    pub skipped: Vec<SkippedCandidate>,
    pub chain: Option<FallbackChainConfig>,
    /// Why the candidates came out in this order (SP-ROUTE-1).
    pub decision: Option<RoutingDecision>,
}
```

`all_candidates` holds every model that passed validation (in try order);
`skipped` holds every rejected candidate with a human-readable `reason`;
`chain` is `Some` only when a chain drove resolution (tiers 2/3); `decision`
is `Some` on the chain and capability paths — the ones that actually run a
`RoutingStrategy` — and `None` on the direct and not-found paths, which order
nothing. The engine copies it onto `InferenceResponse::routing`.

### Three-tier resolution

`resolve_candidates` dispatches on which criteria were supplied:

```rust
// Tier 1: Direct — router given, OR a model given with no chain.
if criteria.router.is_some() || (criteria.model.is_some() && criteria.chain.is_none()) {
    return self.resolve_direct(criteria);
}
// Tier 2: Named chain.
if let Some(chain_name) = &criteria.chain {
    if let Some(chain) = self.config.chains.get(chain_name) {
        return self.resolve_chain(chain, criteria);
    }
    return /* empty result */;
}
// Tier 3: By capability.
self.resolve_by_capability(criteria)
```

Note the precedence: **`router` (or a chain-less `model`) wins over `chain`.**
A request that sets *both* `router` and `chain` is resolved as a direct pair,
not as a chain, and the chain is never read
(`a_router_beside_a_chain_and_a_model_is_served_as_a_direct_pair`). The direct
pair needs its `model`: with `router` and `chain` alone the pair has no model,
so the one candidate is skipped as `ModelNotFound`. A request that sets `chain`
and `model` and no `router` never reaches this dispatch: the engine refuses it
as `InvalidRequest` first (see
[Injection at execute time](#injection-at-execute-time)).

### Per-candidate validation pipeline

Each candidate passes the same ordered gauntlet; the first failing check
appends a `SkippedCandidate` and drops the candidate. Structural resolution
(router/model lookup) happens per path, then the shared admission pipeline runs
the registered `AdmissionGate`s in order:

1. **Router exists** in `config.routers` — else `"router not found"`. *(structural)*
2. **Router enabled** — else `"router disabled"`. *(structural)*
3. **Model exists** in `config.models` — else `"model not found"`. *(structural)*
4. **`RoutingPolicyGate`** — the request's own `only`/`ignore` preferences must
   not exclude this candidate, else `ExcludedByPolicy`.
5. **`CapabilityGate`** — the model supports `criteria.capability`.
6. **`ConnectionCooldownGate`** — the router is not in a transport-fault cooldown.
7. **`CircuitBreakerGate`** — the breaker for `"{router}:{model}"` is not open.
8. **`ModelLockoutGate`** — the model is not locked out for this reason class.
9. **`BudgetGate`** — the `CostEstimate` is within `criteria.budget`.
10. **`ContextWindowGate`** — the prompt fits the model's serving window.

**Gate order decides which reason a multiply-gated candidate reports**, because
`admit` returns the *first* skip. `RoutingPolicyGate` is deliberately first: the
caller's own instruction is the most specific explanation available, and
`ExcludedByPolicy` is `Structural`, so an excluded candidate never donates a
breaker deadline to `AllGated.resume_after`. `ContextWindowGate` is deliberately
last for the mirror reason — see the comments in `ModelSelectionService::new`,
which is the one place these are registered.

In `resolve_direct` (tier 1) the pipeline runs once and any failure returns an
empty result (with the skip recorded). In `resolve_chain` a failure `continue`s
to the next entry, so later entries can still be selected.

### Ordering the admitted candidates

Admitted candidates are then ordered by a `RoutingStrategy`, resolved **per
request** from `InferenceRequest.routing.sort`, and re-ranked by `routing.order`
if one was supplied. With no preferences the default is
`GroupedWeightedStrategy`, which is a no-op on any chain whose admitted
candidates have distinct priorities. Full rules, the determinism claim, and the
`min_samples` knob live in
[provider routing preferences](provider-preferences.md).

### Cost estimation

`estimate_cost` returns `None` for any model without `pricing`, which makes it
pass the budget check unconditionally (treated as free). When pricing exists:

```text
input_cost  = input_tokens        * pricing.input_per_1k  / 1000
output_cost = max_output_tokens   * pricing.output_per_1k / 1000
estimated   = input_cost + output_cost   // also the CostEstimate.maximum
minimum     = input_cost                 // output assumed unused
```

`input_tokens` comes from the criteria (the engine's heuristic estimate) and
`max_output_tokens` from the model config, i.e. the estimate assumes the full
output budget is spent.

Since SP-ROUTE-1.1 the inputs to that formula are validated rather than trusted:
every `ModelPricing` value must be finite and non-negative, so a config file
carrying a bad price fails to load and `Facade::build` drops a model carrying
one assembled in code. An explicit `0.0` and a large finite magnitude such as
`1e300` both stay valid — see [provider routing preferences §4](provider-preferences.md#pricing-is-validated-before-it-can-be-sorted).

### Chain resolution (`resolve_chain`)

Entries are cloned and walked in `ChainEntry.priority` order (ascending; the
strategy establishes it — see [Ordering the admitted
candidates](#ordering-the-admitted-candidates)):

- The model is looked up first; a missing model is skipped as
  `"model not found"` (its router is reported as the entry's `router` or
  `"unknown"`).
- The router is resolved as `entry.router` **else `model_config.provider`**
  (this is the single-provider fallback — see below).
- Validation steps 2–6 above then apply, each `continue`-ing on failure.
- Surviving entries become `SelectedModel`s carrying `priority = entry.priority`.

The returned `SelectionResult.chain` is `Some(chain.clone())`, so the engine can
read that chain's `fallback_triggers`.

### Capability resolution (`resolve_by_capability`, tier 3)

When neither a model, a router, nor a chain is pinned, tier 3 picks a chain by
capability:

```rust
self.config.chains.values()
    .filter(|c| c.capability == criteria.capability)
    .min_by(|a, b| a.id.cmp(&b.id))
```

Because `config.chains` is a `HashMap` with unstable iteration order, several
chains can share a capability; selecting the **lowest chain id** makes the
default deterministic (issue #80). Callers who need a specific chain should pin
it by name (tier 2). If no chain matches the capability, the result is empty and
the engine surfaces `NoCandidates`.

---

## `api_model_id` vs registry model id

There are two distinct model identifiers:

- **Registry id** — the key in `GatewayConfig.models` (equal to
  `ModelConfig.id`). Used internally for lookups, circuit-breaker endpoints,
  trace `Attempt.model`, and the returned `response.model`.
- **`api_model_id`** — the string the *provider* expects (e.g. a registry id of
  `claude-haiku` mapping to `claude-haiku-4-5-20251001`).

`SelectedModel.api_model_id` is resolved during selection:

- **Direct (tier 1):** `model_config.api_model_id` else the registry id.
  ```rust
  let api_model_id = model_config.api_model_id.clone()
      .unwrap_or_else(|| model_name.clone());
  ```
- **Chain (tiers 2/3):** the chain entry may override it:
  ```rust
  let api_model_id = entry.api_model_id.clone()
      .or_else(|| model_config.api_model_id.clone())
      .unwrap_or_else(|| model_name.clone());
  ```

### Injection at execute time

The model sent to the provider is **always** the selected candidate's resolved
`api_model_id`. `request.model` is never forwarded:

```rust
let model = Some(candidate.api_model_id.clone());
```

`execute` (`attempt_candidate`) and `execute_stream` both build the outbound
model this way, so the model that selection priced and the attempt records is
the model the provider is asked for.

- **Direct request.** `request.model` is the registry key the candidate was
  resolved *from* (step 3 above). A model whose registry id differs from its
  `api_model_id` is sent as its `api_model_id`
  (`a_direct_request_sends_the_resolved_api_model_id`,
  `a_direct_stream_sends_the_resolved_api_model_id`).
- **Chain / capability request.** The walk sends each candidate's own
  `api_model_id` (`chain_selection_injects_resolved_api_model_id`, where a chain
  entry with `api_model_id: None` resolves `noop` → `noop-v2` from the model
  config and the adapter observes `noop-v2`).
- **`chain` plus `model` with no `router` is refused.** Such a request walks
  the chain, which names its own candidates, so the model beside it could only
  be one that selection neither chose nor priced. `engine::util::preflight`
  returns `GatewayError::InvalidRequest` at both entry points, before selection
  and before any provider call
  (`a_chain_request_cannot_pin_a_different_model`). To narrow a chain to some
  of its models, use `routing.only.models`. With a `router` the same pair is a
  direct request (above): the candidate is the `router` + `model` pair, so the
  model priced is the model sent and nothing is refused.

`response.model` on success always reports the registry id (`candidate.model`).

---

## The three routing modes

### 1. Direct model + router

The caller sets both `request.router` and `request.model`. Resolution goes
through `resolve_direct`, validating exactly that one pair. This is the most
explicit mode and has a single candidate, so there is nothing to fall back to (no chain ⇒ empty
`fallback_triggers`).

```jsonc
{ "capability": "text_chat", "model": "gemma3:27b", "router": "ollama" }
```

### 2. Named chain

The caller sets `request.chain` and no `router`. It sets no `model` either: a
chain and a model with no router are refused.
The named `FallbackChainConfig` is walked in priority order, yielding an ordered
candidate list; the engine tries them in turn, honouring the chain's
`fallback_triggers` on provider errors. Tier 3 is the same machinery with the
chain chosen automatically by capability.

```jsonc
{ "capability": "text_chat", "chain": "chat_chain" }
```

### 3. Single-provider (`model.provider == router id`)

A model's `ModelConfig.provider` doubles as a router id. Inside a chain, an
entry that omits `router` resolves it to `model_config.provider`:

```rust
let router_name = entry.router.clone()
    .unwrap_or_else(|| model_config.provider.clone());
```

So a chain can list bare models and let each route to the router named by its
own `provider`. `Gateway::list_models_for_router` uses the same rule to
enumerate a router's reachable models: any model whose `provider == router_id`,
plus any chain entry pinned to that router.

> This provider fallback lives **only** in `resolve_chain`. `resolve_direct`
> does *not* fall back to `model.provider`: a request with a `model` but no
> `router` still enters tier 1, where `router_name` defaults to `""`, fails the
> "router not found" check, and yields no candidates. To route by provider,
> reach it through a chain (tier 2/3), not a bare model.

---

## Notes and surprises

Behaviours worth flagging when reading the source:

- **`select` and `select_all` are identical.** Both compute all candidates and
  set `selected` to the first. The doc comment on `select` ("Select the first
  valid candidate") describes intended, not actual, behaviour.
- **`SelectionResult.selected` is populated by the service**, but the engine
  ignores it and iterates `all_candidates` directly. Within `resolve_direct` /
  `resolve_chain` the field is left `None` with a `// filled by caller` comment;
  `select`/`select_all` fill it afterwards.
- **`ModelPricing.per_request` is never read** by `estimate_cost`; only
  `input_per_1k` and `output_per_1k` affect the estimate.
- **Direct requests never fall back.** A chain-less request has an empty
  trigger set, so a single provider error goes straight to `AllAttemptsFailed`.
- **Adapter-not-found always continues**, unlike a provider error which only
  continues when a fallback trigger matches.
- **`chain` and `model` are mutually exclusive unless a `router` is set.**
  Without one the pair is `InvalidRequest`; nothing is selected and no provider
  is called. With one the request is direct and the chain is ignored.
- **Selection is deterministic only while priorities are distinct.** Since
  SP-ROUTE-1 the default strategy load-balances *within* an equal-priority
  group, so a chain that ties two entries may route two fresh requests
  differently. Every chain in this repo has distinct priorities and is
  unaffected; the two ways to reach a tie unintentionally (a chain longer than
  255 entries, and unvalidated hand-authored priorities) are documented in
  [provider routing preferences §8](provider-preferences.md#8-determinism).
- **A direct (tier-1) request has no `RoutingDecision`.** It names its one
  candidate outright, so `SelectionResult.decision` and
  `InferenceResponse::routing` are both `None`. Ordering nothing is not the same
  as ordering by default.

## Scenarios

```gherkin
Feature: Routing & selection
  Scenario: A pinned model bypasses chains
    Given a request with model = "modelA"
    Then exactly one candidate (modelA) is produced with no fallback chain
  Scenario: A chain request cannot also pin a model
    Given a request with chain = "plan.frontier" and model = "modelA"
    Then the request is refused as InvalidRequest and no provider is called
  Scenario: A direct request sends the provider-facing id
    Given model "modelA" configured with api_model_id = "modelA-2025"
    And a request with router = "r1" and model = "modelA"
    Then the provider is asked for "modelA-2025" and the response names "modelA"
  Scenario: A named chain selects by priority
    Given a request with chain = "plan.frontier"
    Then candidates are the chain's entries ordered by ascending priority
  Scenario: Capability routing is deterministic
    Given a request pinning neither model nor chain, capability = chat
    And two chains match the capability
    Then the chain with the lowest id is chosen (stable across runs)
```
