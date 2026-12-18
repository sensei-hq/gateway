---
title: Persistence Store
doctype: feature
module: observability
status: implemented
source: crates/gateway/src/store.rs
---

# Persistence Store

The `gateway` crate has **no database of its own**. It never opens a connection,
runs a migration, or picks a storage engine. Instead, persistence is delegated
to the consumer through the `GatewayStore` trait: the consumer (e.g. the daemon)
implements the trait against whatever backing store it uses and owns the schema,
connection pool, and lifecycle.

Source: `crates/gateway/src/store.rs`.

## Purpose

`GatewayStore` is the contract for recording and querying the two durable
artefacts the gateway produces:

- **Inference calls** — one accounting record per model invocation (adapter,
  model, tokens, cost, status, timing). Used for spend tracking and per-session
  history.
- **Execution traces** — the structured `ExecutionTrace` for a request (the
  candidates considered, what was skipped, each attempt, cost estimates). Used
  for debugging and observability.

By keeping this behind a trait, the crate stays storage-agnostic: the same
gateway logic can be backed by Postgres, SQLite, an in-memory map, or anything
else the consumer provides.

## Domain types

These are plain data structs the consumer stores and returns; all derive
`Serialize`/`Deserialize`.

### `CallStatus`

```rust
pub enum CallStatus { Success, Failed }
```

`#[serde(rename_all = "snake_case")]` — serialises to `"success"` / `"failed"`.

### `InferenceCall`

One accounting record per model invocation.

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | `Uuid` | Primary key for the call. |
| `session_id` | `Option<Uuid>` | Owning session, copied from `InferenceRequest::session_id` by the engine (gh#208). `None` when the request sets none; drives `get_inference_calls_by_session`. |
| `project_id` | `Option<Uuid>` | Owning project, copied from `InferenceRequest::project_id` by the engine (gh#208). `None` when the request sets none. |
| `capability` | `Capability` | The capability requested (text chat, embed, etc.). |
| `chain_id` | `Option<String>` | Fallback chain that produced the call, if selection went via a chain. |
| `adapter` | `String` | Adapter / router id that served the call. |
| `model` | `String` | Internal model id. |
| `api_model_id` | `Option<String>` | Provider-facing model id actually sent, if different. |
| `input_tokens` | `Option<u32>` | Input tokens (may be unknown). |
| `output_tokens` | `Option<u32>` | Output tokens (may be unknown). |
| `cost_usd` | `f64` | Cost of the call in USD. |
| `cost_estimated` | `Option<f64>` | The selection-time USD estimate snapshotted alongside the actual, for estimate-vs-actual reconciliation (gh#208). `None` when no estimate was computed (unpriced model) or the path produced none. |
| `duration_ms` | `u64` | Wall-clock duration of the **whole attempt** — from just before adapter dispatch to the point the result is complete. Identical in meaning on both paths: for a streamed call it covers acquisition *and* generation, not generation alone (see below). |
| `status` | `CallStatus` | Success or failure. |
| `error_type` | `Option<String>` | Error classification when failed. |
| `fallback_sequence` | `u8` | Position in the fallback walk (0 = first candidate). |
| `recorded_at` | `DateTime<Utc>` | When the call was recorded (the field spend queries filter on). |
| `subject_id` | `Option<Uuid>` | Metering subject (team/tenant) from `request.auth`; `None` when unauthenticated. Quota folds under this key. |
| `tier` | `Option<String>` | Subscription tier label at call time. |
| `caller_id` | `Option<Uuid>` | Per-caller metering key (`auth.caller.id`, gh#241). A row folds under the caller **as well as** the subject: usage reads and reserves count it under both keys. |
| `cost_basis` | `Option<CostBasis>` | How `cost_usd` was arrived at — `priced` / `unpriced` / `unmetered` / `presumed` / `unbilled` (gh#241). `None` only on rows written before gh#241. `Unpriced` rows carry `cost_usd: 0.0` with basis `unpriced` — unknown is never reported as a measured zero. |
| `charged_usd_micros` | `Option<u64>` | What dollar caps were charged for this call, in micros, by the engine's costing rule (gh#241). For `unmetered`/`presumed` calls this is the serving candidate's presumption, not the priced cost. `None` on older rows; stores sum `coalesce(charged_usd_micros, ceil(cost_usd × 1e6))`. |
| `reservations` | `Vec<Uuid>` | Quota holds this row settles (gh#241): inserting the row ends each named hold in the same atomic step, so a hold and its row never both count. Empty when the call held nothing. |
| `credential_source` | `Option<CredentialSource>` | Whose credential the (last) attempt presented — `caller` or `operator` (gh#240). The credential value itself is never stored. |
| `run_id` | `Option<Uuid>` | Orchestrator run the call was made inside, when a run-scoped store stamps it (the engine leaves it `None`). |

#### Three things to know about streamed rows (SP-ROUTE-1.2)

**A streamed call is metered whether it succeeds or fails.** Two separate gaps
closed here, and they had different causes.

*Successes* were lost to **event ordering**: the `insert_inference_call` write
sat *after* the terminal `StreamEvent::Done` was yielded, and in an
`async_stream` generator code after a `yield` runs only on the **next poll** —
so a consumer that stopped at the terminal event (the normal SSE shape) produced
**no row at all**. The write now precedes the `yield`.

*Failures* were lost to **absence**: neither streaming failure path wrote a row
at all, for any consumer, however thoroughly it polled. A stream that died
mid-generation — after the provider had generated and reported real tokens — and
a stream whose every candidate failed at setup both recorded nothing, while
`execute` wrote a `CallStatus::Failed` row for the analogous exhaustion. Unary
one row, streamed zero, same adapter. Both streaming paths now write one, before
their terminal `StreamEvent::Error`, mirroring `execute` field-for-field:

| Outcome | Row | `output_tokens` | `cost_usd` |
|---|---|---|---|
| Stream completes | `Success` | reported usage | costed from usage |
| Stream completes but the reply is rejected | `Failed` | reported usage | costed from usage |
| Stream dies mid-generation | `Failed` (basis `presumed`, gh#241) | usage reported before the death | caps charged the candidate's presumption; any reported-usage pricing stays as a lower bound |
| Every candidate fails at setup | `Failed` | `None` — unknown, as `execute` writes | `0.0` |

The rejected-reply row is a streamed structured-output refusal
(gh#239): the stream completed and the provider billed the reply, but
the text violated the request's `response_format`, so the row is
`Failed` with `error_type` `structured_output_invalid: …` and the
reported usage priced — the same shape `execute` writes for a unary
rejection. The chunks themselves were held and never reached the
consumer (see `docs/features/inference/streaming.md`).

The middle row is the one that differs from `execute`, and only because
`execute` has no partial-success concept: those tokens were generated and the
provider bills for them, so discarding them would knowingly under-count spend.
The last row uses `None` rather than `Some(0)` deliberately — a setup failure
does not prove the provider generated nothing, only that no usage was reported.

Expect more rows than before the upgrade, across successes *and* failures, and a
higher streamed-traffic total. Nothing is back-filled.

**`duration_ms` changed meaning for streamed rows, once.** It used to be
measured from the moment the stream was obtained — generation time only — while
`execute` wrote the same column with the whole attempt's wall time, so this
table mixed two quantities under one name with nothing in the row to say which.
Both paths now record the total attempt span. Rows written before that change
still carry the old quantity and cannot be repaired (the acquisition span of a
past call was never recorded anywhere), so **analytics spanning the upgrade sees
a one-time upward step**. Annotate the date; see `docs/llms/upgrading.md`.

**Metering is best-effort in latency as well as in success — the streaming write
is time-bounded.** On both paths a store *error* is logged at `warn` and never
surfaces to the caller. On the streaming path the write also runs under a
**2-second ceiling**, because it now sits *ahead* of the terminal event: without
a bound, a saturated connection pool or an unreachable database would hold the
terminal event open, and a consumer with a per-event timeout would receive the
full content and then **no terminal event at all** — losing the tokens, the cost
and the routing decision, and cancelling the in-flight write so no row landed
either. Exceeding the ceiling drops the row and logs loudly.

There is no knob to raise it: it is a liveness guarantee, not a tuning
parameter, and raising it would reintroduce the block it prevents.

**So do not treat an absent row as proof a call did not happen.** If you
reconcile against a provider invoice, a persistent shortfall on streamed traffic
means your store is too slow to meet the ceiling — check your logs for the
budget warning rather than assuming the calls were not made.

### `StoredTrace`

An `ExecutionTrace` wrapped with storage metadata.

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | `Uuid` | Primary key for the trace. |
| `inference_call_id` | `Option<Uuid>` | Links the trace back to an `InferenceCall`, if one exists. |
| `trace` | `ExecutionTrace` | The full structured trace payload. |
| `created_at` | `DateTime<Utc>` | When the trace was stored. |

## The `GatewayStore` trait

```rust
#[async_trait]
pub trait GatewayStore: Send + Sync {
    async fn insert_inference_call(&self, call: &InferenceCall) -> Result<Uuid, GatewayError>;
    async fn get_inference_calls_by_session(&self, session_id: Uuid) -> Result<Vec<InferenceCall>, GatewayError>;
    async fn get_spend_since(&self, since: DateTime<Utc>) -> Result<f64, GatewayError>;
    async fn get_spend_by_model_since(&self, since: DateTime<Utc>) -> Result<Vec<(String, f64)>, GatewayError>;
    async fn get_usage_by_model_since(&self, since: DateTime<Utc>) -> Result<Vec<(String, UsageTotals)>, GatewayError>; // defaulted: empty
    async fn get_usage_since(&self, subject_id: Uuid, since: DateTime<Utc>) -> Result<UsageTotals, GatewayError>;

    // Hard-cap seam (gh#241), all defaulted — see "Hard-cap contract" below.
    fn enforces_hard_caps(&self) -> bool;                // default: false
    async fn reserve(&self, subject: Uuid, deltas: &[(MeterUnit, Window, u64)], limits: &[QuotaLimit]) -> Result<Reservation, GatewayError>; // default: soft read-check, holds nothing
    async fn commit(&self, reservation: &Reservation, actual: &UsageTotals) -> Result<(), GatewayError>;  // default: no-op
    async fn release(&self, reservation: &Reservation) -> Result<(), GatewayError>;                        // default: no-op

    async fn insert_execution_trace(&self, trace: &StoredTrace) -> Result<Uuid, GatewayError>;
    async fn get_execution_trace(&self, id: Uuid) -> Result<Option<StoredTrace>, GatewayError>;
    async fn get_traces_by_call(&self, inference_call_id: Uuid) -> Result<Vec<StoredTrace>, GatewayError>;
}
```

It is `async` (via `#[async_trait]`) and `Send + Sync` so a single
implementation can be shared across tasks. All methods return
`Result<_, GatewayError>`, so a consumer maps its storage errors into the
crate's error type.

### Inference-call methods

- **`insert_inference_call(&self, call) -> Uuid`** — Persist one `InferenceCall`
  and return its id. Implementations typically echo back `call.id`.
- **`get_inference_calls_by_session(&self, session_id) -> Vec<InferenceCall>`** —
  All calls whose `session_id == Some(session_id)`. Returns an empty vec for an
  unknown session (not an error).
- **`get_spend_since(&self, since) -> f64`** — Total `cost_usd` summed over all
  calls with `recorded_at >= since`. Used for time-window budget checks.
- **`get_spend_by_model_since(&self, since) -> Vec<(String, f64)>`** — Spend
  grouped by `model` for calls with `recorded_at >= since`, as `(model, cost)`
  pairs. The reference impl sorts alphabetically by model name; the trait itself
  does not mandate an order.
- **`get_usage_by_model_since(&self, since) -> Vec<(String, UsageTotals)>`** —
  Per-model usage totals (requests, input/output/total tokens, micro-USD in `cost_usd_micros`) for
  calls with `recorded_at >= since`; a model with none is absent (readers
  treat absent as zero). This is the usage-read port the dynamic intra-tier
  strategies (`headroom` / `least-used`) order by (gh#208). Defaulted to
  "no usage known" (empty), so pre-existing impls keep working: without an
  override the two strategies degrade to `priority` order.
- **`get_usage_since(&self, subject_id, since) -> UsageTotals`** — One key's
  aggregated usage since `since`, for quota enforcement; an unknown key yields
  zeroes. The key is a subject **or a caller**: a row counts when the key equals
  its `subject_id` *or* its `caller_id` (gh#241). `cost_usd_micros` sums each
  row's charged micros (`charged_usd_micros`, else `ceil(cost_usd × 1e6)` for
  pre-gh#241 rows), so sub-milli calls accumulate instead of rounding away.

### Execution-trace methods

- **`insert_execution_trace(&self, trace) -> Uuid`** — Persist one `StoredTrace`
  and return its id.
- **`get_execution_trace(&self, id) -> Option<StoredTrace>`** — Fetch a trace by
  its own id; `None` if not found (a missing row is not an error).
- **`get_traces_by_call(&self, inference_call_id) -> Vec<StoredTrace>`** — All
  traces whose `inference_call_id == Some(inference_call_id)`.

### Hard-cap contract and conformance (gh#241)

`enforces_hard_caps` may return `true` only when **all** of these hold:

1. `reserve` is an atomic check-and-hold — concurrent reserves for one key cannot
   jointly pass a limit.
2. Rows count under both their `subject_id` and their `caller_id` (above).
3. A hold counts as used until a row naming it in `reservations` is inserted,
   `commit`/`release` ends it, it reaches `held_at + window` for the limit being
   checked, or it reaches the store's configured hold TTL
   (`InMemoryStore::with_hold_ttl`; default none — a hold counts until its window
   passes).
4. Inserting a row that names a hold ends it in the same atomic step; a later
   `commit` for it is a no-op.
5. `commit` and `release` are idempotent.
6. A refusal is `QuotaExceeded` carrying the called key as `subject` and the delta
   as `requested`.

The engine refuses to engage a dollar limit or any per-caller limit on a store
returning `false` (checked at build by `Gateway::try_new_with_store`, and per
request with `InvalidConfig`); subject request/token caps keep the soft default
behaviour. `gateway::store_conformance` (feature `conformance`) checks a store
against the usage contract, clauses 1/2/4/5/6 (`hard_caps`) and clause 3
(`holds_expire`, with a consumer-supplied `backdate` over its hold storage) —
run it in your own test suite before claiming hard caps. A row write failure
never commits the call's reservations: the engine releases them instead.

## What the crate ships

The consumer implements `GatewayStore`. There is **no** production, DB-backed
implementation in the crate.

There is, however, one concrete implementation shipped: `InMemoryStore`, a
`pub struct` backed by two `Mutex<Vec<…>>` fields. Its source comment labels it
"In-memory implementation (for testing)". Note two things:

- It is **not** gated behind `#[cfg(test)]` — only the unit tests are — so it is
  part of the crate's public API and a consumer *can* depend on it, e.g. for
  tests or ephemeral runs. It provides no durability.
- The task premise that the crate "ships no concrete impl" is therefore slightly
  inaccurate: it ships `InMemoryStore`. What it does not ship is any *persistent*
  store; that remains the consumer's responsibility.

## Wiring note (surprise, corrected)

The store module is **wired into the engine**. `Gateway`
(`crates/gateway/src/engine/`) holds an `Option<Arc<dyn GatewayStore>>` set via
`Gateway::with_store(...)` (or the checked `try_new_with_store`): on `execute`
and `execute_stream` the engine itself constructs one `InferenceCall` per
terminal call (success, failure, stream exhaustion — see above) and one
`StoredTrace` per recorded call, and persists both through the attached store.
`session_id` / `project_id` are copied from the request's attribution fields
(gh#208); unattributed requests record `None` and match no session read.
Without a store attached nothing is recorded, and quota limits configured
without one fail closed rather than never engaging (see
[subscription-quota](../governance/subscription-quota.md)).

## Scenarios

```gherkin
Feature: Persistence store
  Scenario: A GatewayStore records an inference call
    Given a gateway configured with a GatewayStore
    When a request completes
    Then insert_inference_call is invoked with the call record
  Scenario: A store error is best-effort
    Given the store's insert fails
    Then the request still succeeds and the error is logged, not propagated
```
