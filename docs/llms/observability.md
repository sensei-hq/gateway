# Observability

What you can see: per-call traces to your own sinks, `tracing` spans with a
correlation id, and (behind the `metrics` feature) labelled Prometheus-bound
metrics. All three are best-effort — they never fail the call. For the
reference version see `docs/features/observability/metrics-and-spans.md`.

## Dependencies

```toml
gateway = { package = "sensei-gateway", git = "https://github.com/sensei-hq/gateway", tag = "v0.18.0", features = ["metrics"] }
# tracing spans need no feature; `tracing` is an unconditional dependency.
```

## Correlation id

Set `correlation_id` on the request to link the call back to the work that
made it (e.g. an orchestrator run or effect). The value lands verbatim in
`ExecutionTrace.request_id` — the same string your observers and the store
see — and on every gateway span's `correlation_id` field. `None` ⇒ the
engine generates the trace id per dispatch and spans carry an empty
`correlation_id`. Orchestrator spans (`run_node`, `drive_agent`) carry the
run id on `correlation_id`.

## Observers

```rust
use std::sync::Arc;
use gateway::ExecutionObserver;
use gateway::types::trace::ExecutionTrace;

struct DashboardSink;
impl ExecutionObserver for DashboardSink {
    fn on_trace(&self, trace: &ExecutionTrace) {
        // Cheap and non-blocking: this runs inline in the call path
        // (candidates, skips, attempts, costs). Enqueue, don't block.
        let _ = trace.request_id.clone();
    }
}

let gateway = gateway.with_execution_observer(Arc::new(DashboardSink));
```

Observers fire on both success and exhaustion paths with the same trace the
engine persists to the `GatewayStore`.

## Attribution

Every terminal call carries an `Attribution` — the call's itemized bill —
on the surface you already read: `InferenceResponse.attribution` (unary),
`StreamEvent::Done.attribution` / `StreamEvent::Error.attribution` (streamed),
and `GatewayError::attribution()` / the `AllAttemptsFailed`/`AllGated`
`attribution` fields (failures, present exactly when a failed ledger row was
built). Fields: `call_id` (the ledger row id — your debit idempotency key),
`router`, `model`, `api_model_id`, `usage`, `cost` (priced cost, `None` when
unknown), `cost_basis` (`Priced` / `Unpriced` / `Unmetered` / `Presumed` /
`Unbilled`), `cost_estimated`, `charged_usd_micros` (what caps were charged —
the presumption for unmetered/presumed calls, never a silent $0) and
`credential_source`. `Done` no longer carries separate `tokens`/`cost`
scalars: read them from `attribution`.

## Spans

`#[tracing::instrument]` spans (no feature needed; export via any OpenTelemetry
subscriber you install):

| Span | Fields |
| --- | --- |
| `execute` (and `execute_stream`) | `capability`, `chain`, `correlation_id` |
| `attempt_candidate` (per attempt) | `sequence`, `router`, `model`, `correlation_id` |
| `run_node`, `drive_agent` (orchestrator) | `correlation_id` (run id), `node` |

## Metrics (`metrics` feature)

Emitted from the recorded trace on the unary `execute` path (streamed calls
record calls but write no traces). Unlabelled back-compat counters that always
fire: `gateway.calls`, `gateway.calls.success`, `gateway.calls.failed`.

Labelled series (labels are router/model ids only — no secrets):

| Name | Kind | Labels |
| --- | --- | --- |
| `gateway.attempts` | counter | `router`, `model`, `status` (`success`/`failed`) |
| `gateway.attempt_latency_ms` | histogram | `router`, `model`, `status` |
| `gateway.tokens_total` | counter | `router`, `model`, `kind` (`input`/`output`/`total`) |
| `gateway.cost_micro_usd_total` | counter | `router`, `model` (micro-dollars, `dollars × 1e6`) |
| `gateway.fallbacks` | counter | `router`, `model` |
| `gateway.gates.decisions` | counter | `gate` (`circuit_breaker`/`cooldown`/`lockout`/`budget`/`context_window`/`structural`), `router`, `model` |

Install any `metrics` recorder (e.g. Prometheus) to export them.
