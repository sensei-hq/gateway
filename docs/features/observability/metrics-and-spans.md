---
title: Metrics, Spans & Correlation
doctype: feature
module: observability
status: implemented
source: crates/gateway/src/engine/mod.rs
---

# Metrics, Spans & Correlation

Three surfaces let an operator answer "what did that call do, and what did it
cost" without reading the ledger: per-call `ExecutionObserver` sinks, the
`tracing` spans around each call and attempt, and the labelled `metrics`
series emitted from the same trace. All three are best-effort — observability
never fails the call it describes.

Source: `crates/gateway/src/engine/mod.rs`, `crates/gateway/src/engine/observe.rs`,
`crates/gateway/src/engine/execute.rs`, `crates/orchestrator/src/executor/mod.rs`,
`crates/orchestrator/src/executor/agent.rs`.

## `ExecutionObserver`

```rust
pub trait ExecutionObserver: Send + Sync {
    fn on_trace(&self, trace: &ExecutionTrace);
}
```

Register sinks on the gateway with `Gateway::with_execution_observer` —
an `Arc<dyn ExecutionObserver>`, one per sink (dashboards, alerting,
metrics pipelines). `record_trace` notifies every registered observer on
**both** success and exhaustion paths, passing the same `ExecutionTrace` it
persists to the store. Observers must be cheap and non-blocking: they run
inline in the call path, and a panic is the implementor's fault (the caller
follows the log-and-swallow convention, not a catch).

The trace's `request_id` is the join key back to the caller: it is the
request's `correlation_id` when the caller sets one
(see [Correlation id](#correlation-id) below), and the ledger row's own id
otherwise. Observer receives the whole trace — candidates, skips, per-attempt
records, cost estimates — so a sink can rebuild dashboards from the same
artefact the store persists.

## Tracing spans

Spans are `#[tracing::instrument]` spans (no extra feature — `tracing` is an
unconditional dependency). OTel export stays the consumer's job, exactly as
the `metrics` feature comment on `crates/gateway/Cargo.toml` states: set up
an OpenTelemetry subscriber and the spans flow out of it. There is no second
export path to configure.

| Span | Where | Fields |
| --- | --- | --- |
| `execute` | `Gateway::execute` (`engine/execute.rs`) | `capability`, `chain`, `correlation_id` |
| `execute_stream` | `Gateway::execute_stream` (`engine/stream.rs`) | `capability`, `chain`, `correlation_id` |
| `attempt_candidate` | per candidate attempt (`engine/execute.rs`) | `sequence`, `router`, `model`, `correlation_id` |
| `run_node` | per orchestrator node turn (`orchestrator/src/executor/mod.rs`) | `correlation_id` (the run id, see below), `node` |
| `drive_agent` | per orchestrator agent turn (`orchestrator/src/executor/agent.rs`) | `correlation_id` (the run id), `node` |

`attempt_candidate` nests inside `execute`, and `drive_agent` nests inside
`run_node`, so a span tree reads call → attempt (or run → node → agent).

## Correlation id

A caller links its call to the work that made it by setting
`InferenceRequest.correlation_id: Option<String>` (kernel
`types/request.rs`). The value is used verbatim as
`ExecutionTrace::request_id` — the same string observers and the store see —
and every gateway span above carries it on the `correlation_id` field, so a
trace exporter can join span trees to traces without reading the ledger.
`None` ⇒ the engine generates the trace id per dispatch, and spans carry an
empty `correlation_id`.

The orchestrator side of the link is the **run id**: `run_node` and
`drive_agent` spans carry `correlation_id` set to their `RunId`, the same join
key a gateway caller would pass as `InferenceRequest.correlation_id` to link
a call back to the orchestrator run/effect that made it. (The executor
currently builds its gateway requests with `correlation_id: None`; the span
field carries the run id regardless.)

## `metrics` feature

The `metrics` feature (`crates/gateway/Cargo.toml`: `metrics = ["dep:metrics"]`)
turns on emission from `record_trace`. Export is through any recorder the
consumer installs (e.g. Prometheus); nothing is emitted without the feature.
All emission is on the **unary `execute` path** — `record_trace` is what the
unary walk calls — so streamed calls do not emit metrics today (the engine
records their calls but writes no traces).

### Unlabelled counters (gh#106, back-compat)

These three always fire together, one per recorded call. Other systems count
them — they are kept byte-identical beside the labelled set below.

| Name | When |
| --- | --- |
| `gateway.calls` | Every recorded call |
| `gateway.calls.success` | Call succeeded |
| `gateway.calls.failed` | Call exhausted its candidates |

### Labelled series (gh#204)

Emitted from the same trace, beside the counters above. Labels are router/model
**ids only** — no secrets — and bounded by the configured endpoints, so
cardinality is one series per configured endpoint per status/kind.

| Name | Kind | Labels | Meaning |
| --- | --- | --- | --- |
| `gateway.attempts` | counter | `router`, `model`, `status` (`success`/`failed`) | One per attempted candidate |
| `gateway.attempt_latency_ms` | histogram | `router`, `model`, `status` | Per-attempt wall-clock ms |
| `gateway.tokens_total` | counter | `router`, `model`, `kind` (`input`/`output`/`total`) | Token counts per successful attempt, added by kind |
| `gateway.cost_micro_usd_total` | counter | `router`, `model` | Actual cost in **micro-dollars** (`dollars × 1e6`, rounded) per successful attempt |
| `gateway.fallbacks` | counter | `router`, `model` | Failed attempts that fell back to the next candidate |
| `gateway.gates.decisions` | counter | `gate`, `router`, `model` | One per candidate refused at selection (see below) |

Status values match the trace serde names (`success`/`failed`). Attempts with
no reported usage emit no token/cost series (`None` in the trace stays
`None` here — never a zero). The cost counter counts micro-dollars because
`metrics` counters are `u64` and dollars are fractional.

`gate` maps the rendered skip reason back to the gate that refused the
candidate: `circuit_breaker` (breaker open), `cooldown` (router cooling),
`lockout` (model locked out), `budget` (over budget / unpriced against a
budget), `context_window` (estimated input exceeds the window), and
`structural` for everything else (misconfig, wrong capability, caller
routing preferences). Gate decisions are selection-time skips from the
trace's `skipped` list — a walk-time dead-router skip (a terminal failure
scoping its router, gh#196) is not in the trace and emits nothing.
