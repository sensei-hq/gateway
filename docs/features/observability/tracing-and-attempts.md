---
title: Tracing & Attempts
doctype: feature
module: observability
status: implemented
source: crates/kernel/src/types/request.rs
---

# Tracing and Attempts

Every call the engine makes against a provider endpoint is recorded as a
structured `Attempt`. On success the full ordered list of attempts is attached
to the response so callers can see the entire fallback walk that led to the
answer. This doc describes the `Attempt` record, how the engine builds one per
candidate, what survives to the caller on success versus total failure, and the
`StreamEvent` streaming trace surface `execute_stream` emits.

Source: `crates/kernel/src/types/trace.rs`,
`crates/gateway/src/engine/mod.rs`,
`crates/kernel/src/types/request.rs`,
`crates/kernel/src/types/cost.rs`.

## `AttemptStatus`

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptStatus { Success, Failed }
```

A two-state marker for a single attempt. Serializes as `"success"` / `"failed"`.
It derives `PartialEq`/`Eq` (used by the engine tests to assert per-attempt
status); the sibling `TraceStatus` enum in the same file is the equivalent for a
whole `ExecutionTrace`.

## `Attempt`

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attempt { … }
```

One `Attempt` records a single try against one selected candidate endpoint.

| Field | Type | What it records |
| --- | --- | --- |
| `sequence` | `u8` | 1-based position in the candidate walk. The engine iterates with `(1_u8..).zip(result.all_candidates.iter())`, so the first candidate is `1`, the second `2`, and so on. |
| `adapter` | `String` | The router id the attempt was routed to (`candidate.router`) — the registered adapter that handled (or would have handled) the call. |
| `model` | `String` | The gateway's registry model id (`candidate.model`), e.g. the internal key, not the provider's wire name. |
| `api_model_id` | `String` | The resolved provider-facing model id (`candidate.api_model_id`) actually sent to the provider. May differ from `model` (see `fallback-chains` / `routing-and-selection`). |
| `status` | `AttemptStatus` | `Success` or `Failed`. |
| `duration_ms` | `u64` | Wall-clock elapsed for this attempt, measured from an `Instant::now()` taken just before adapter dispatch to the point the result is observed (`start.elapsed().as_millis() as u64`). |
| `tokens` | `Option<TokenUsage>` | Token counts (`input_tokens` / `output_tokens` / `total_tokens`) from `response.usage` — set only on success; `None` on any failure. Omitted from JSON when `None`. |
| `cost` | `Option<f64>` | Actual total cost for the attempt, taken from `response.actual_cost.total_cost` — set only on success; `None` on failure or when the adapter reported no cost. Omitted from JSON when `None`. |
| `error` | `Option<String>` | Failure detail: `err.to_string()` for a provider/transport error, or a `"no adapter registered for router '<id>'"` message when no adapter was found. `None` on success. Omitted from JSON when `None`. |
| `fallback_triggered` | `bool` | `true` when this attempt's failure was classified as a fallback trigger (see below), i.e. the engine moved on to the next candidate because of it. Always `false` for a successful attempt and for the "no adapter registered" case. |

`tokens`, `cost`, and `error` carry `#[serde(skip_serializing_if = "Option::is_none")]`;
the remaining fields are always serialized. `Attempt` derives `Clone` but not
`PartialEq`.

## How the engine builds the attempt list

All construction happens in `Gateway::execute` (`engine/mod.rs`). Selection first
produces `result.all_candidates` (ordered) plus, if a chain was chosen, its
`fallback_triggers`:

```rust
let fallback_triggers = result.chain.as_ref()
    .map(|c| c.fallback_triggers.as_slice())
    .unwrap_or(&[]);          // empty when no chain (direct model/router pin)

let mut attempts: Vec<Attempt> = Vec::new();
for (sequence, candidate) in (1_u8..).zip(result.all_candidates.iter()) {
    let start = Instant::now();
    …
}
```

Inside the loop there are exactly three places an `Attempt` is pushed:

1. **No adapter registered.** `self.adapters.get(&candidate.router)` returns
   `None`. A `Failed` attempt is pushed with `tokens: None`, `cost: None`,
   `error: Some("no adapter registered for router '<router>'")`,
   `fallback_triggered: false`, then the loop **`continue`s** to the next
   candidate unconditionally (a missing adapter never stops the walk).

2. **Adapter succeeded.** The adapter's `Ok(response)` branch records the
   circuit-breaker success for `"<router>:<model>"`, then pushes a `Success`
   attempt carrying `duration_ms`, `tokens: response.usage.clone()`, and
   `cost: response.actual_cost.map(|c| c.total_cost)`, with `error: None` and
   `fallback_triggered: false`. It then **attaches the whole list and returns**:

   ```rust
   response.attempts = attempts;              // all prior failures + this success
   response.model = Some(candidate.model.clone());
   return Ok(response);
   ```

3. **Adapter failed.** The `Err(err)` branch records a circuit-breaker failure,
   computes `should_fallback = err.should_trigger_fallback(fallback_triggers)`,
   and pushes a `Failed` attempt with `error: Some(err.to_string())` and
   `fallback_triggered: should_fallback`. Then:
   - if `should_fallback` → `continue` (try the next candidate);
   - else → `break` (stop the walk — e.g. an auth error, or any failure when the
     candidate came from a direct pin with no chain, since `fallback_triggers`
     is then empty and nothing qualifies).

Because the loop threads a single `attempts` vec, a successful response's
`InferenceResponse.attempts` contains the **full history**: every skipped/failed
candidate that came before, followed by the winning `Success` attempt as the
last element. (`response.attempts` is a required, non-`Option` `Vec<Attempt>`
field on `InferenceResponse`.)

## What the caller sees: success vs. total failure

**On success** the caller gets an `InferenceResponse` whose `attempts` field is
the complete structured trace — sequence numbers, per-attempt adapter/model,
durations, tokens, cost, errors of failed predecessors, and fallback flags — all
preserved as typed `Attempt` values. `response.model` is set to the winning
candidate's registry `model`, and `response.attribution` carries the call's
itemized bill (the terminal surface for the ledger row — see below).

**On total failure** (the loop ends without any success) the caller gets
`AllAttemptsFailed`, which since gh#241 carries the structured trace **and** the
failed call's attribution alongside the flattened summary:

- `attempts: usize` — the number of attempts made;
- `errors: String` — a `"; "`-joined list of `"[<adapter>:<model>] <error>"`
  fragments (built only from attempts that carried an `error`);
- `attempts_detail: Vec<Attempt>` — the full structured per-attempt records
  (the same values a success would have carried, minus a winning attempt);
- `attribution: Option<Box<Attribution>>` — the failed call's bill, present
  exactly when a failed ledger row was built (its `charged_usd_micros` is what a
  cap was charged — `0` for an unbilled failure, the presumption for an
  outcome-unknown one);
- `retryable: bool` — whether trying again later could plausibly succeed
  (computed from the per-attempt classification; see `is_retryable`).

`AllGated` (every candidate gated, none attempted) carries the same
`attempts_detail` (usually empty) and `attribution` fields, plus each skipped
candidate's gate reason. Per-attempt detail stays limited to what an `Attempt`
records — `tokens` and `cost` per attempt; there is no per-leg attribution on
the failure path beyond the call-level one. Note this is distinct
from the richer `ExecutionTrace` type in `trace.rs` (which also holds a
`Vec<Attempt>` plus candidates/skipped/costs) — `Gateway::execute` fills the
response's `attempts` and, since System One §9.6, also **persists** one
`ExecutionTrace` for every call it records when built with a `GatewayStore` — a
candidate that answered and an exhausted chain alike (see the `RoutingDecision`
section below). A failed request still has no response, so the flattened error on
the `GatewayError` is all a caller gets; the structured per-attempt record is in
the trace.

## `RoutingDecision` — why the candidates were in that order

Since SP-ROUTE-1 the default ordering strategy is a **weighted draw** within any
equal-priority group, which makes routing unfalsifiable without a record: two
identical requests may legitimately route differently, so there is nothing to
re-run and compare against. `InferenceResponse::routing` carries the
explanation.

```rust
pub struct RoutingDecision {
    pub strategy: String,            // the strategy that ACTUALLY ran
    pub degraded: bool,              // a metric sort had too few samples to reorder anything
    pub order: Vec<RoutedCandidate>, // AFTER any `order` re-rank
}

pub struct RoutedCandidate {
    pub endpoint: String,            // "{router}:{model}"
    pub priority: u8,
    pub cost: Option<f64>,           // None ⇒ unpriced (free)
    pub reliability: Option<f64>,    // None ⇒ UNMEASURED, which is not Some(0.0)
    pub weight: Option<f64>,         // None ⇒ never entered a draw; Some(0.0) ⇒ a real zero
}
```

Read it alongside `attempts`, not instead of it: `order` is the ranking
selection handed the walk ("would try"), while `attempts` records what was
actually tried. The walk can end before the tail is reached —
`allow_fallback: false` attempts only the first entry, and a terminal error stops
it where it stands.

`routing` is `None` when no strategy ran: a direct router+model request names its
one candidate and orders nothing.

**The streaming path reports it too** (SP-ROUTE-1.2). `execute_stream` returns
`StreamEvent`s rather than an `InferenceResponse`, so the decision rides the
terminal event: `StreamEvent::Done { .., routing: Option<RoutingDecision> }`,
carrying the decision the selection produced rather than one re-derived at the
yield site. Read it exactly as you read `InferenceResponse::routing`, `None`
condition included.

**The trace carries it too, since System One §9.6.** `RoutingDecision` used to
reach only the two response surfaces above; `Gateway::execute` now also builds an
`ExecutionTrace` for every call it records — a candidate that answered, and a
chain that exhausted — and persists it through the store the gateway was built
with, so `ExecutionTrace::routing` is populated in production. That is what makes
a *run's* decision durable: the executor's gateway is the store-attached one, and
the trace is where the ranking's category and revision are readable after the boot
log is gone. Two boundaries worth stating, because both read as bugs otherwise:

- **No store, no trace.** A gateway built without one (every embedder, and the
  API service, whose routes persist their own traces) writes nothing.
- **A failure is traced with what it has, not with what it lacks.** An exhausted
  chain gets a `failed` trace carrying the attempts it made, the order it was
  handed (`routing`, with the same category and revision when a ranking was in
  force), and every model the gates withheld. It carries no cost: nothing was
  served, so `estimated_cost` and `actual_cost` are absent rather than `0` — "this
  failed call cost $0.00" would be a different, wrong statement. Read `status`
  first: a failed trace is the only one whose attempts are all failures.

**Where a human reads it.** `GET /v1/requests/{id}/trace` serves one call's
persisted trace, and Seiki's run detail expands a call into it: the attempt
chain, the order selection handed the walk (`strategy`, `degraded`, `order`), the
ranking's category and artifact revision when one was in force (`routing.ranking`,
with the `unmatched` refs no admitted candidate answered), and every withheld
candidate with its gate's own reason (`skipped`) — the "filtered-out models" half,
which no other surface carries. `order` and `attempts` are read side by side and
never merged, because the walk can stop before the tail of `order` is reached:
"what it would have tried" and "what it did try" are two different statements.
Field shapes for that screen live in the admin portal's `lib/api.ts`, which
mirrors this `ExecutionTrace`.

## `StreamEvent` — the streaming trace surface

`types/request.rs` defines the streaming-side event enum:

```rust
#[derive(Debug, Clone)]
pub enum StreamEvent {
    Chunk        { content: String, tool_calls: Vec<ToolCall>,
                   finish_reason: Option<String> },
    ProviderSwitch { from_adapter: String, from_model: String,
                     to_adapter: String, to_model: String, reason: String },
    Done         { model: String, attribution: Box<Attribution>,
                   routing: Option<RoutingDecision> },
    Error        { code: String, message: String,
                   resume_after: Option<DateTime<Utc>>,
                   attribution: Option<Box<Attribution>> },
}
```

| Variant | Fields | Meaning |
| --- | --- | --- |
| `Chunk` | `content`, `tool_calls`, `finish_reason` | An incremental slice of generated text (plus any tool-call deltas and a finish reason when the delta carries one). |
| `ProviderSwitch` | `from_adapter`, `from_model`, `to_adapter`, `to_model`, `reason` | A mid-stream fallback: the stream moved from one endpoint to another; the streaming analogue of a `fallback_triggered` `Attempt`. Fallback is **pre-first-byte only** — once bytes flow, a failure is terminal. |
| `Done` | `model`, `attribution`, `routing` | Terminal success event carrying the final model, the call's `Attribution` (usage, priced cost, basis and charge — replacing the pre-gh#241 `tokens`/`cost` scalars, where zero ambiguously meant both "nothing" and "unknown"), and the `RoutingDecision` — the streaming counterpart to a `Success` attempt's `tokens` + `cost`, to `InferenceResponse::attribution`, and to `InferenceResponse::routing`. |
| `Error` | `code`, `message`, `resume_after`, `attribution` | Terminal error event. `resume_after` is `Some` only for a timed all-gated exhaustion, mirroring `GatewayError::AllGated`. `attribution` is `Some` exactly when a failed ledger row was built for this call (mirroring `GatewayError::attribution()`); `None` when no attempt was made — never a fabricated zero. |

Notes and caveats:

- Unlike `Attempt`, `StreamEvent` derives only `Debug, Clone` — **no
  `Serialize`/`Deserialize`**. It is not a wire type as written, so a streaming
  trace that has to cross a process boundary needs a projection of your own.
- **`Done.routing` is moved, not recomputed.** `execute_stream` pulls the
  decision off its `SelectionResult` alongside the other owned pieces and
  attaches it to the terminal event. Re-deriving it at the yield site would
  re-read a live performance port and could disagree with the order the walk
  was actually handed — the hazard SP-ROUTE-1 Task 9 hit and Task 11 shipped
  once before it was caught.
- **Every terminal event — `Done` *and* `Error` — is yielded only after this
  attempt's health verdict and its `InferenceCall` row have been issued.** Both
  sit above the `yield` on purpose: in an `async_stream` generator, code after a
  `yield` runs only on the next poll, and a consumer that stops at the terminal
  event never provides one. The two are not the same kind of work, though — the
  verdict dispatch is a synchronous in-memory fold, while the metering write is
  an `async` call into a consumer-supplied store, so only the latter runs under
  a wall-clock budget (2s) to keep the terminal event from being held open by a
  stalled database. See `persistence-store.md`.
- `StreamChunk` (the type adapters actually stream) is the per-token unit:
  `content: String`, `finish_reason: Option<String>`, `usage: Option<TokenUsage>`,
  and `tool_calls: Vec<ToolCall>` (assembled tool calls arrive on the terminal
  chunk). It, too, is a plain `Debug, Clone` struct with no serde. `StreamEvent`
  is the **gateway-level** event the engine assembles from those chunks;
  `StreamChunk` is the **adapter-level** unit underneath it.

## Observers, spans & metrics

The trace this page describes is also the wire for the other observability
surfaces: `ExecutionObserver` sinks receive each `ExecutionTrace` from
`record_trace`, the engine's `tracing` spans (`execute`, `attempt_candidate`)
carry the caller's `correlation_id` — the same value the trace lands in
`request_id` — and the `metrics` feature emits labelled series (attempts,
latency histogram, tokens, cost, fallbacks, gate decisions) from the same
trace. See [Metrics, spans & correlation](metrics-and-spans.md).

## Scenarios

```gherkin
Feature: Tracing & attempts
  Scenario: Success carries the full attempts trail
    Given one failed then one successful attempt
    Then response.attempts lists both with their AttemptStatus
  Scenario: Chain exhaustion preserves structured attempt detail
    Given every candidate fails
    Then AllAttemptsFailed carries attempts_detail (not a flattened string only)
```
