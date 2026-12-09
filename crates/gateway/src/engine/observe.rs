//! Engine observer surface (gh#106): an optional, best-effort sink for
//! per-call [`ExecutionTrace`]s, for dashboards, alerting, and metrics
//! pipelines. Registered via [`crate::engine::Gateway::with_execution_observer`]; notified
//! from `record_trace` on BOTH success and failure paths. Observers must
//! never fail the call they describe (panics are caught by the caller side
//! convention — keep them cheap and non-blocking).

use kernel::types::trace::ExecutionTrace;

/// Sink for per-call execution traces. Implementors receive one trace per
/// dispatched call that produced a trace (served or exhausted), linked to
/// the ledger row by `request_id` (the caller's `correlation_id` when set).
pub trait ExecutionObserver: Send + Sync {
    fn on_trace(&self, trace: &ExecutionTrace);
}
