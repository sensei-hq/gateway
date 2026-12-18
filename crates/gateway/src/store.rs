use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::types::capability::Capability;
use crate::types::config::{MeterUnit, QuotaLimit, Window};
use crate::types::cost::CostBasis;
use crate::types::credential::CredentialSource;
use crate::types::error::GatewayError;
use crate::types::trace::ExecutionTrace;

// ---------------------------------------------------------------------------
// Domain types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallStatus {
    Success,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InferenceCall {
    pub id: Uuid,
    pub session_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub capability: Capability,
    pub chain_id: Option<String>,
    pub adapter: String,
    pub model: String,
    pub api_model_id: Option<String>,
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    pub cost_usd: f64,
    /// §D Ledger Normalize LN-4: the gateway's pre-call cost estimate (USD), snapshotted alongside the
    /// actual `cost_usd` for estimate-vs-actual reconciliation (analytics A3/A4). `None` when the path
    /// produced no estimate (e.g. the C6 judge). `serde(default)` keeps older payloads decodable.
    #[serde(default)]
    pub cost_estimated: Option<f64>,
    pub duration_ms: u64,
    pub status: CallStatus,
    pub error_type: Option<String>,
    pub fallback_sequence: u8,
    pub recorded_at: DateTime<Utc>,
    /// Subject (team/tenant) the call is metered against — populated from the
    /// request's `AuthContext` (AUTH track). `None` when unauthenticated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<Uuid>,
    /// Subscription tier label at call time, for attribution/reporting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    /// The orchestrator run this call was made inside, when it was made inside one.
    ///
    /// The engine cannot fill this: a `Gateway` is shared by every run in the process, so
    /// the process has no single "current run" — the identity is per TASK. The engine
    /// therefore leaves it `None` and builds the row as it always did, and a store that
    /// serves the executor stamps it from the orchestrator's run scope
    /// (`orchestrator::metering::current_run`). A chat call, made outside any run, stays
    /// `None`.
    ///
    /// `serde(default)` keeps an older payload decodable, and `skip_serializing_if` keeps
    /// a store-less configuration byte-identical on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<Uuid>,
    /// Whose credential the call was served on (gh#240): the serving attempt's
    /// source, and for a failed row the last attempt's. `None` on rows written
    /// before gh#240, and when the row's attempt was refused before its
    /// credential was resolved. Omitted from JSON when `None`, so a row without
    /// one is written as it was before the field existed.
    ///
    /// A store that persists rows column by column has to add a column for
    /// this, or the value is dropped without an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_source: Option<CredentialSource>,
    /// Per-caller metering key (`auth.caller.id`, gh#241 S16): the row
    /// folds under this key as well as the subject's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_id: Option<Uuid>,
    /// How `cost_usd` was arrived at (gh#241 S6b). `None` on rows
    /// written before this field existed or built by a consumer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_basis: Option<CostBasis>,
    /// What this row charges against dollar caps, in micro-USD, as
    /// computed by the engine's costing rule. `None` on older rows;
    /// [`InferenceCall::charged_micros`] then derives it from
    /// `cost_usd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charged_usd_micros: Option<u64>,
    /// The reservations this row settles (gh#241 S13): inserting the
    /// row ends each named hold, so a hold and its row can never both
    /// count the same call. Empty on rows that settled nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reservations: Vec<Uuid>,
}

impl InferenceCall {
    /// `charged_usd_micros` when the engine wrote it, else
    /// `usd_to_micros_ceil(cost_usd)` for a row that predates it.
    pub fn charged_micros(&self) -> u64 {
        match self.charged_usd_micros {
            Some(charged) => charged,
            None => kernel::types::cost::usd_to_micros_ceil(self.cost_usd),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredTrace {
    pub id: Uuid,
    pub inference_call_id: Option<Uuid>,
    pub trace: ExecutionTrace,
    pub created_at: DateTime<Utc>,
}

/// A held quota reservation (gh#198): one in-flight call's pre-call deltas,
/// pinned against every windowed limit at once so concurrent calls cannot all
/// pass the same check and overshoot. The engine holds the returned value
/// across dispatch and ends it with [`GatewayStore::commit`] (the call ran
/// and its row is recorded) or [`GatewayStore::release`] (nothing was
/// recorded for it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reservation {
    pub id: Uuid,
    pub subject_id: Uuid,
}

/// A subject's aggregated usage over a window, in the units the AUTH quota
/// enforcer checks. Dollars are integer micro-USD (gh#241 S10): each row
/// contributes its charged amount, so sub-cent calls accumulate instead of
/// rounding away per call.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageTotals {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    /// Micro-USD charged (gh#241 S10): the sum of each row's charged
    /// amount, so sub-cent calls accumulate instead of rounding to
    /// zero per call.
    pub cost_usd_micros: u64,
}

// ---------------------------------------------------------------------------
// Trait
// ---------------------------------------------------------------------------

#[async_trait]
pub trait GatewayStore: Send + Sync {
    async fn insert_inference_call(&self, call: &InferenceCall) -> Result<Uuid, GatewayError>;
    async fn get_inference_calls_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<InferenceCall>, GatewayError>;
    async fn get_spend_since(&self, since: DateTime<Utc>) -> Result<f64, GatewayError>;
    async fn get_spend_by_model_since(
        &self,
        since: DateTime<Utc>,
    ) -> Result<Vec<(String, f64)>, GatewayError>;

    /// Aggregate usage per MODEL since `since` (a rolling-window start), for
    /// the dynamic intra-tier strategies (`Headroom` / `LeastUsed`, gh#208):
    /// one entry per model with recorded calls in the window; a model with
    /// none is absent (the ordering reads absent as zero). The window is the
    /// caller's to choose — it should match the tier's allowance reset (e.g.
    /// the month start for a monthly allowance).
    ///
    /// DEFAULT: empty — "no usage known", so the dynamic strategies degrade
    /// to `Priority` order exactly as before. Pre-existing implementors get
    /// this for free (the defaulted-method seam, gh#198); override it to
    /// make `Headroom` / `LeastUsed` real.
    async fn get_usage_by_model_since(
        &self,
        _since: DateTime<Utc>,
    ) -> Result<Vec<(String, UsageTotals)>, GatewayError> {
        Ok(Vec::new())
    }

    /// Aggregate a subject's usage since `since` (a rolling-window start), for
    /// AUTH quota enforcement. Counts only calls attributed to `subject_id`
    /// (`InferenceCall::subject_id`); an unknown subject yields zeroes.
    async fn get_usage_since(
        &self,
        subject_id: Uuid,
        since: DateTime<Utc>,
    ) -> Result<UsageTotals, GatewayError>;

    // Hold end conditions (gh#241 S13, hard-cap contract clause 3):
    // a hold counts as used until one of — a row naming it in
    // `reservations` is inserted; `commit` or `release` is called for
    // it; it reaches `held_at + window` for the limit being checked;
    // it reaches the store's configured hold TTL. Clause 4: inserting
    // a row that names a hold ends that hold in the same atomic step,
    // so hold and row are never both counted; a later `commit` is a
    // no-op. A crash between `reserve` and settlement therefore leaks
    // at most until window/TTL expiry, never forever.
    /// Whether this store HOLDS reservations atomically (gh#241 S12):
    /// `reserve` checks and holds in one critical section, so a
    /// concurrently reserving call sees the capacity as taken. A store
    /// answering `false` serves the default soft check, which
    /// overshoots under concurrency by roughly the in-flight count.
    ///
    /// The hard-cap contract: a configured DOLLAR limit
    /// (`CostUsdMillis`) is enforced only against a holding store —
    /// the engine refuses the pairing (`InvalidConfig`) rather than
    /// let concurrent calls jointly overshoot a cap whose whole point
    /// is the bound. Non-dollar limits keep the soft behaviour.
    /// DEFAULT: `false` — pre-existing implementors keep compiling and
    /// serving requests/token caps exactly as before.
    fn enforces_hard_caps(&self) -> bool {
        false
    }

    /// Atomically check this call's pre-call `deltas` (one per `(unit,
    /// window)`, see `call_estimate`) against every `limit` — and, for a
    /// store that overrides this, HOLD them so a concurrently reserving call
    /// for the same subject sees this call's capacity as taken. Returns
    /// [`GatewayError::QuotaExceeded`] without holding anything if any limit
    /// would be crossed. Units with no pre-call estimate (`OutputTokens`,
    /// `CostUsdMillis`, delta 0) engage once recorded usage already crosses
    /// the line, exactly as the soft path did.
    ///
    /// DEFAULT: the soft check — read `get_usage_since` per distinct window,
    /// compare, hold nothing. Pre-existing implementors get this for free
    /// (the defaulted-method seam, gh#198); override it for a hard hold.
    async fn reserve(
        &self,
        subject: Uuid,
        deltas: &[(MeterUnit, Window, u64)],
        limits: &[QuotaLimit],
    ) -> Result<Reservation, GatewayError> {
        // Soft path: one usage read per distinct window, reused across its
        // limits, then the same comparison the engine ran inline before
        // gh#198 — so an impl that overrides nothing checks exactly as it
        // did, and overshoots under concurrency by ~the in-flight count.
        let now = Utc::now();
        let windows: HashSet<Window> = limits.iter().map(|l| l.window).collect();
        let mut usage_by_window: HashMap<Window, UsageTotals> = HashMap::new();
        for w in windows {
            let usage = self
                .get_usage_since(subject, crate::engine::util::window_start(now, w))
                .await?;
            usage_by_window.insert(w, usage);
        }
        for limit in limits {
            let used =
                crate::engine::util::usage_value(&usage_by_window[&limit.window], limit.unit);
            let delta: u64 = deltas
                .iter()
                .filter(|(unit, window, _)| *unit == limit.unit && *window == limit.window)
                .map(|(_, _, d)| *d)
                .sum();
            if used.saturating_add(delta) > crate::engine::util::limit_value(limit) {
                return Err(GatewayError::QuotaExceeded {
                    unit: limit.unit,
                    window: limit.window,
                    limit: limit.limit,
                    used,
                    subject,
                    requested: delta,
                });
            }
        }
        Ok(Reservation {
            id: Uuid::new_v4(),
            subject_id: subject,
        })
    }

    /// Finalize a reservation with the call's ACTUAL usage (the recorded
    /// row's totals). A counter-backing impl reconciles here (`actual −
    /// estimate`); impls whose holds are separate from the recorded-call
    /// ledger (the in-memory store) instead just drop the hold — the row
    /// the engine recorded IS the actuals. Idempotent: ending an unknown or
    /// already-ended reservation is `Ok`.
    ///
    /// DEFAULT: no-op (the default `reserve` held nothing).
    async fn commit(&self, _r: &Reservation, _actual: &UsageTotals) -> Result<(), GatewayError> {
        Ok(())
    }

    /// Roll back a held reservation whose call recorded nothing (dispatch
    /// never ran, or the engine released instead of committing). Idempotent
    /// like `commit`: unknown ids are `Ok`, so a double-release after a
    /// commit is safe.
    ///
    /// DEFAULT: no-op (the default `reserve` held nothing).
    async fn release(&self, _r: &Reservation) -> Result<(), GatewayError> {
        Ok(())
    }

    async fn insert_execution_trace(&self, trace: &StoredTrace) -> Result<Uuid, GatewayError>;
    async fn get_execution_trace(&self, id: Uuid) -> Result<Option<StoredTrace>, GatewayError>;
    async fn get_traces_by_call(
        &self,
        inference_call_id: Uuid,
    ) -> Result<Vec<StoredTrace>, GatewayError>;
}

// ---------------------------------------------------------------------------
// In-memory implementation (for testing)
// ---------------------------------------------------------------------------

/// One live [`Reservation`] hold: whose, and which `(unit, window)` deltas
/// it pinned. Deliberately DELTA-shaped, not limit-shaped — a later
/// reservation with a DIFFERENT limit set on the same window must still see
/// this hold's capacity as taken.
struct HeldReservation {
    subject_id: Uuid,
    deltas: Vec<(MeterUnit, Window, u64)>,
    /// When the hold was taken (gh#241 S13): a hold counts only until
    /// `held_at + min(ttl, window)` for the limit being checked.
    held_at: DateTime<Utc>,
}

#[derive(Default)]
pub struct InMemoryStore {
    calls: Mutex<Vec<InferenceCall>>,
    traces: Mutex<Vec<StoredTrace>>,
    /// Live reservation holds, by reservation id. A hold lives between
    /// `reserve` and `commit`/`release` — normally one dispatch long.
    /// Orphaned holds (a crash or a cancelled future between the two)
    /// stop counting once they age out of their window (gh#241 S13).
    holds: Mutex<HashMap<Uuid, HeldReservation>>,
    /// Optional hold TTL on top of the per-window expiry: a hold counts
    /// until `held_at + min(ttl, window)`. `None` (default): a hold
    /// counts until its window passes.
    hold_ttl: Option<chrono::Duration>,
}

impl InMemoryStore {
    /// Configure the hold TTL (gh#241 S13): past `held_at + ttl` a hold
    /// stops counting even inside a long window.
    pub fn with_hold_ttl(mut self, ttl: std::time::Duration) -> Self {
        self.hold_ttl = Some(chrono::Duration::from_std(ttl).unwrap_or(chrono::Duration::MAX));
        self
    }

    /// Test/conformance seam (gh#241 S13): age `subject`'s holds by
    /// `by`, so expiry behaviour can be exercised without sleeping.
    // PR-10 (S18) widens this gate to the conformance feature.
    #[cfg(test)]
    pub fn backdate_holds(&self, subject: Uuid, by: chrono::Duration) {
        let mut holds = self.holds.lock().unwrap();
        for h in holds.values_mut() {
            if h.subject_id == subject {
                h.held_at -= by;
            }
        }
    }
}

/// One row's charged micro-USD (gh#241 S10): the charged amount the
/// ledger recorded, or — for a row written before the charged column
/// existed — its cost ceiled to micros. Summing the CHARGED amount (not
/// a per-row rounding of `cost_usd`) is what lets a thousand
/// sub-milli calls accumulate instead of each rounding to zero.
fn call_charged_micros(c: &InferenceCall) -> u64 {
    c.charged_usd_micros
        .unwrap_or_else(|| kernel::types::cost::usd_to_micros_ceil(c.cost_usd.max(0.0)))
}

/// Fold one recorded call into `totals`. The ONE per-call fold:
/// `fold_usage_since` and `get_usage_by_model_since` both read through
/// here, so every usage view charges a row identically.
fn add_call(totals: &mut UsageTotals, c: &InferenceCall) {
    let input = c.input_tokens.unwrap_or(0) as u64;
    let output = c.output_tokens.unwrap_or(0) as u64;
    totals.requests += 1;
    totals.input_tokens += input;
    totals.output_tokens += output;
    totals.total_tokens += input + output;
    totals.cost_usd_micros = totals
        .cost_usd_micros
        .saturating_add(call_charged_micros(c));
}

/// Fold a subject's [`UsageTotals`] over the recorded calls since `since`.
/// The ONE fold: `get_usage_since` and the `reserve` override both read
/// through here, so a reservation checks exactly the usage reporting sees.
fn fold_usage_since(
    calls: &[InferenceCall],
    subject_id: Uuid,
    since: DateTime<Utc>,
) -> UsageTotals {
    let mut totals = UsageTotals::default();
    for c in calls.iter().filter(|c| {
        // gh#241 S16: a row folds under BOTH its subject key and
        // its caller key — `get_usage_since(key)` matches either.
        (c.subject_id == Some(subject_id) || c.caller_id == Some(subject_id))
            && c.recorded_at >= since
    }) {
        add_call(&mut totals, c);
    }
    totals
}

#[async_trait]
impl GatewayStore for InMemoryStore {
    fn enforces_hard_caps(&self) -> bool {
        true
    }

    async fn insert_inference_call(&self, call: &InferenceCall) -> Result<Uuid, GatewayError> {
        let id = call.id;
        // Same lock order as `reserve` (calls, then holds): the row
        // lands and the holds it names end in one atomic step, so the
        // call is never counted twice — once as a hold, once as a row
        // (gh#241 S13 clause 4).
        let mut calls = self.calls.lock().unwrap();
        calls.push(call.clone());
        if !call.reservations.is_empty() {
            let mut holds = self.holds.lock().unwrap();
            for rid in &call.reservations {
                holds.remove(rid);
            }
        }
        Ok(id)
    }

    async fn get_inference_calls_by_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<InferenceCall>, GatewayError> {
        let calls = self.calls.lock().unwrap();
        Ok(calls
            .iter()
            .filter(|c| c.session_id == Some(session_id))
            .cloned()
            .collect())
    }

    async fn get_spend_since(&self, since: DateTime<Utc>) -> Result<f64, GatewayError> {
        let calls = self.calls.lock().unwrap();
        Ok(calls
            .iter()
            .filter(|c| c.recorded_at >= since)
            .map(|c| c.cost_usd)
            .sum())
    }

    async fn get_spend_by_model_since(
        &self,
        since: DateTime<Utc>,
    ) -> Result<Vec<(String, f64)>, GatewayError> {
        let calls = self.calls.lock().unwrap();
        let mut map: HashMap<String, f64> = HashMap::new();
        for call in calls.iter().filter(|c| c.recorded_at >= since) {
            *map.entry(call.model.clone()).or_default() += call.cost_usd;
        }
        let mut result: Vec<(String, f64)> = map.into_iter().collect();
        result.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(result)
    }

    async fn get_usage_by_model_since(
        &self,
        since: DateTime<Utc>,
    ) -> Result<Vec<(String, UsageTotals)>, GatewayError> {
        let calls = self.calls.lock().unwrap();
        let mut map: HashMap<String, UsageTotals> = HashMap::new();
        for c in calls.iter().filter(|c| c.recorded_at >= since) {
            let totals = map.entry(c.model.clone()).or_default();
            add_call(totals, c);
        }
        let mut result: Vec<(String, UsageTotals)> = map.into_iter().collect();
        result.sort_by(|a, b| a.0.cmp(&b.0)); // determinism: id order
        Ok(result)
    }

    async fn get_usage_since(
        &self,
        subject_id: Uuid,
        since: DateTime<Utc>,
    ) -> Result<UsageTotals, GatewayError> {
        let calls = self.calls.lock().unwrap();
        Ok(fold_usage_since(&calls, subject_id, since))
    }

    async fn reserve(
        &self,
        subject: Uuid,
        deltas: &[(MeterUnit, Window, u64)],
        limits: &[QuotaLimit],
    ) -> Result<Reservation, GatewayError> {
        let now = Utc::now();
        // One critical section over BOTH collections (calls, then holds —
        // the same order nothing else violates, so no lock cycle): the
        // check and the hold are one atomic step, which is exactly the
        // TOCTOU overshoot the soft path leaves open.
        let calls = self.calls.lock().unwrap();
        let mut holds = self.holds.lock().unwrap();

        // Prune TTL-expired holds first (gh#241 S13): past
        // `held_at + ttl` a hold counts for no limit, whatever its
        // window. Window expiry is applied per-limit below, since the
        // same hold can be dead for a Day limit and live for a Month.
        if let Some(ttl) = self.hold_ttl {
            holds.retain(|_, h| now < h.held_at + ttl);
        }

        // Recorded usage per distinct window (holds add on top below).
        let windows: HashSet<Window> = limits.iter().map(|l| l.window).collect();
        let mut recorded: HashMap<Window, UsageTotals> = HashMap::new();
        for w in &windows {
            recorded.insert(
                *w,
                fold_usage_since(&calls, subject, crate::engine::util::window_start(now, *w)),
            );
        }

        for limit in limits {
            // Live holds for this subject on this (unit, window) count as
            // used: a reserving call behind this one must see this call's
            // capacity as taken. Summed per limit (no `MeterUnit: Hash`
            // derive needed) — holds are few (one per in-flight call).
            // A hold counts for THIS limit only while unexpired:
            // `now < held_at + min(ttl, window)` (gh#241 S13 clause 3).
            let window_end = |h: &HeldReservation| {
                let by_window = h.held_at + crate::engine::util::window_period(limit.window);
                match self.hold_ttl {
                    Some(ttl) => by_window.min(h.held_at + ttl),
                    None => by_window,
                }
            };
            let held: u64 = holds
                .values()
                .filter(|h| h.subject_id == subject && now < window_end(h))
                .flat_map(|h| h.deltas.iter())
                .filter(|(unit, window, _)| *unit == limit.unit && *window == limit.window)
                .map(|(_, _, d)| *d)
                .sum();
            let used = crate::engine::util::usage_value(&recorded[&limit.window], limit.unit)
                .saturating_add(held);
            let delta: u64 = deltas
                .iter()
                .filter(|(unit, window, _)| *unit == limit.unit && *window == limit.window)
                .map(|(_, _, d)| *d)
                .sum();
            if used.saturating_add(delta) > crate::engine::util::limit_value(limit) {
                return Err(GatewayError::QuotaExceeded {
                    unit: limit.unit,
                    window: limit.window,
                    limit: limit.limit,
                    used,
                    subject,
                    requested: delta,
                });
            }
        }

        let reservation = Reservation {
            id: Uuid::new_v4(),
            subject_id: subject,
        };
        holds.insert(
            reservation.id,
            HeldReservation {
                subject_id: subject,
                deltas: deltas.to_vec(),
                held_at: now,
            },
        );
        Ok(reservation)
    }

    async fn commit(&self, r: &Reservation, _actual: &UsageTotals) -> Result<(), GatewayError> {
        // The engine recorded the call row before committing, so the rows
        // are the actuals — dropping the hold reconciles. Unknown or
        // already-ended ids are a no-op (`HashMap::remove` on a missing
        // key), which is the idempotence the trait promises.
        self.holds.lock().unwrap().remove(&r.id);
        Ok(())
    }

    async fn release(&self, r: &Reservation) -> Result<(), GatewayError> {
        // Same removal as `commit`: for a ledger-separated hold, ending a
        // reservation IS dropping it, whether its call ran or not.
        self.holds.lock().unwrap().remove(&r.id);
        Ok(())
    }

    async fn insert_execution_trace(&self, trace: &StoredTrace) -> Result<Uuid, GatewayError> {
        let id = trace.id;
        self.traces.lock().unwrap().push(trace.clone());
        Ok(id)
    }

    async fn get_execution_trace(&self, id: Uuid) -> Result<Option<StoredTrace>, GatewayError> {
        let traces = self.traces.lock().unwrap();
        Ok(traces.iter().find(|t| t.id == id).cloned())
    }

    async fn get_traces_by_call(
        &self,
        inference_call_id: Uuid,
    ) -> Result<Vec<StoredTrace>, GatewayError> {
        let traces = self.traces.lock().unwrap();
        Ok(traces
            .iter()
            .filter(|t| t.inference_call_id == Some(inference_call_id))
            .cloned()
            .collect())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;
    use crate::types::cost::CostEstimate;
    use crate::types::trace::{
        Attempt, AttemptStatus, CandidateInfo, RoutedCandidate, RoutingDecision, SkippedInfo,
        TraceStatus,
    };

    fn make_call(
        session_id: Option<Uuid>,
        model: &str,
        cost: f64,
        recorded_at: DateTime<Utc>,
    ) -> InferenceCall {
        InferenceCall {
            cost_basis: None,
            charged_usd_micros: None,
            id: Uuid::new_v4(),
            session_id,
            project_id: None,
            capability: Capability::TextChat,
            chain_id: None,
            adapter: "anthropic".to_string(),
            model: model.to_string(),
            api_model_id: Some("claude-3-5-sonnet-20241022".to_string()),
            input_tokens: Some(100),
            output_tokens: Some(50),
            cost_usd: cost,
            cost_estimated: None,
            duration_ms: 1200,
            status: CallStatus::Success,
            error_type: None,
            fallback_sequence: 0,
            recorded_at,
            subject_id: None,
            tier: None,
            caller_id: None,
            run_id: None,
            credential_source: None,
            reservations: Vec::new(),
        }
    }

    fn make_trace(call_id: Option<Uuid>) -> StoredTrace {
        StoredTrace {
            id: Uuid::new_v4(),
            inference_call_id: call_id,
            trace: ExecutionTrace {
                request_id: Uuid::new_v4().to_string(),
                capability: Capability::TextChat,
                status: TraceStatus::Success,
                duration_ms: 1500,
                candidates: vec![CandidateInfo {
                    model: "claude-sonnet".to_string(),
                    router: "priority".to_string(),
                    priority: 1,
                }],
                skipped: vec![SkippedInfo {
                    model: "gpt-4o".to_string(),
                    router: "priority".to_string(),
                    reason: "circuit breaker open".to_string(),
                }],
                attempts: vec![Attempt {
                    sequence: 0,
                    adapter: "anthropic".to_string(),
                    model: "claude-sonnet".to_string(),
                    api_model_id: "claude-3-5-sonnet-20241022".to_string(),
                    status: AttemptStatus::Success,
                    duration_ms: 1400,
                    tokens: None,
                    cost: Some(0.003),
                    error: None,
                    fallback_triggered: false,
                    location: None,
                    credential_source: None,
                }],
                estimated_cost: Some(CostEstimate {
                    estimated: 0.003,
                    minimum: 0.001,
                    maximum: 0.01,
                    currency: "USD".to_string(),
                    model: "claude-sonnet".to_string(),
                }),
                actual_cost: None,
                routing: Some(RoutingDecision {
                    strategy: "grouped_weighted".to_string(),
                    degraded: false,
                    ranking: None,
                    order: vec![RoutedCandidate {
                        endpoint: "priority:claude-sonnet".to_string(),
                        priority: 1,
                        cost: Some(0.003),
                        reliability: Some(0.75),
                        weight: Some(0.5),
                    }],
                }),
                location: None,
                created_at: Utc::now(),
            },
            created_at: Utc::now(),
        }
    }

    // 1. InferenceCall serde roundtrip
    #[test]
    fn inference_call_serde_roundtrip() {
        let call = make_call(Some(Uuid::new_v4()), "claude-sonnet", 0.003, Utc::now());
        let json = serde_json::to_string(&call).unwrap();
        let deserialized: InferenceCall = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.id, call.id);
        assert_eq!(deserialized.session_id, call.session_id);
        assert_eq!(deserialized.model, "claude-sonnet");
        assert!((deserialized.cost_usd - 0.003).abs() < f64::EPSILON);
        assert_eq!(deserialized.status, CallStatus::Success);
    }

    /// A ledger row as it was written before gh#240: no `credential_source`.
    const ROW_BEFORE_GH240: &str = r#"{"id":"00000000-0000-0000-0000-000000000240","session_id":null,"project_id":null,"capability":"text_chat","chain_id":null,"adapter":"anthropic","model":"claude-sonnet","api_model_id":"claude-3-5-sonnet-20241022","input_tokens":100,"output_tokens":50,"cost_usd":0.25,"cost_estimated":null,"duration_ms":1200,"status":"success","error_type":null,"fallback_sequence":0,"recorded_at":"2026-01-01T00:00:00Z"}"#;

    #[test]
    fn a_ledger_row_without_a_credential_source_decodes() {
        let row: InferenceCall = serde_json::from_str(ROW_BEFORE_GH240)
            .expect("a row written before gh#240 still reads back");
        assert_eq!(row.credential_source, None);
        assert_eq!(
            serde_json::to_string(&row).unwrap(),
            ROW_BEFORE_GH240,
            "a row with no source is written byte for byte as it was before the field existed"
        );
    }

    #[test]
    fn a_ledger_row_carries_its_credential_source_on_the_wire() {
        let mut row = make_call(None, "claude-sonnet", 0.25, Utc::now());
        row.credential_source = Some(CredentialSource::Caller);

        let json = serde_json::to_string(&row).unwrap();
        assert!(json.contains(r#""credential_source":"caller""#), "{json}");
        let back: InferenceCall = serde_json::from_str(&json).unwrap();
        assert_eq!(back.credential_source, Some(CredentialSource::Caller));
    }

    // 2. StoredTrace serde roundtrip
    #[test]
    fn stored_trace_serde_roundtrip() {
        let trace = make_trace(Some(Uuid::new_v4()));
        let json = serde_json::to_string(&trace).unwrap();
        let deserialized: StoredTrace = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.id, trace.id);
        assert_eq!(deserialized.inference_call_id, trace.inference_call_id);
        assert_eq!(deserialized.trace.request_id, trace.trace.request_id);
        assert_eq!(deserialized.trace.candidates.len(), 1);
        assert_eq!(deserialized.trace.attempts.len(), 1);
        // SP-ROUTE-1 AC10. Asserted as a WHOLE `RoutingDecision` rather than
        // field by field: a persisted trace whose weights survived but whose
        // `reliability: Some(0.75)` came back as `None` would still explain the
        // wrong routing, and the nested `Option<f64>`s are exactly the shape a
        // serde attribute typo silently drops.
        assert_eq!(
            deserialized.trace.routing, trace.trace.routing,
            "a routing decision must survive persistence intact, or the trace \
             explains nothing once it is read back out of the store"
        );
        assert!(
            deserialized.trace.routing.is_some(),
            "and be present at all"
        );
    }

    /// An `ExecutionTrace` written before SP-ROUTE-1 has no `routing` key at
    /// all, and must still read back.
    ///
    /// Deserialized from a LITERAL pre-SP-ROUTE-1 payload rather than from a
    /// `routing: None` struct we serialized ourselves. Round-tripping our own
    /// output only proves `skip_serializing_if` and `default` agree with each
    /// other; a hand-written payload is the actual historical input, and it is
    /// what the test's name promises.
    ///
    /// Note what this does NOT prove: `#[serde(default)]` is not what makes it
    /// pass. Serde routes a missing field through `missing_field`, whose
    /// `deserialize_option` visits `none`, so an `Option<T>` already defaults
    /// to `None` — removing the attribute keeps the whole workspace green
    /// (verified). The attribute is belt-and-braces, and stating a false
    /// rationale for it would be worse than omitting one: the next reader would
    /// "discover" that an equivalent field elsewhere is unsafe without it.
    #[test]
    fn a_trace_persisted_without_a_routing_decision_still_deserializes() {
        let json = r#"{
            "id": "7ec1f6be-1ba4-4f54-9f0f-18bb7bfd3d7e",
            "inference_call_id": null,
            "trace": {
                "request_id": "legacy",
                "capability": "text_chat",
                "status": "success",
                "duration_ms": 1500,
                "candidates": [],
                "skipped": [],
                "attempts": [],
                "created_at": "2026-01-01T00:00:00Z"
            },
            "created_at": "2026-01-01T00:00:00Z"
        }"#;
        let deserialized: StoredTrace =
            serde_json::from_str(json).expect("a pre-SP-ROUTE-1 trace must still read back");
        assert_eq!(deserialized.trace.routing, None);
        assert_eq!(deserialized.trace.request_id, "legacy");

        // And the write side: `None` is not emitted, so an OLD reader is
        // equally unaffected by the new field.
        let mut trace = make_trace(Some(Uuid::new_v4()));
        trace.trace.routing = None;
        assert!(!serde_json::to_string(&trace).unwrap().contains("routing"));
    }

    // 3. CallStatus serde
    #[test]
    fn call_status_serde() {
        let success = CallStatus::Success;
        let json = serde_json::to_string(&success).unwrap();
        assert_eq!(json, r#""success""#);

        let failed = CallStatus::Failed;
        let json = serde_json::to_string(&failed).unwrap();
        assert_eq!(json, r#""failed""#);

        let roundtrip: CallStatus = serde_json::from_str(r#""success""#).unwrap();
        assert_eq!(roundtrip, CallStatus::Success);

        let roundtrip: CallStatus = serde_json::from_str(r#""failed""#).unwrap();
        assert_eq!(roundtrip, CallStatus::Failed);
    }

    // 4. Insert and get call by session
    #[tokio::test]
    async fn in_memory_insert_and_get_call() {
        let store = InMemoryStore::default();
        let session_id = Uuid::new_v4();
        let call = make_call(Some(session_id), "claude-sonnet", 0.003, Utc::now());
        let expected_id = call.id;

        let id = store.insert_inference_call(&call).await.unwrap();
        assert_eq!(id, expected_id);

        let calls = store
            .get_inference_calls_by_session(session_id)
            .await
            .unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, expected_id);
        assert_eq!(calls[0].model, "claude-sonnet");
    }

    // 5. Unknown session returns empty vec
    #[tokio::test]
    async fn in_memory_get_calls_empty_session() {
        let store = InMemoryStore::default();
        let session_id = Uuid::new_v4();

        // Insert a call for a different session
        let other_session = Uuid::new_v4();
        let call = make_call(Some(other_session), "claude-sonnet", 0.003, Utc::now());
        store.insert_inference_call(&call).await.unwrap();

        let calls = store
            .get_inference_calls_by_session(session_id)
            .await
            .unwrap();
        assert!(calls.is_empty());
    }

    // 6. Spend since cutoff
    #[tokio::test]
    async fn in_memory_spend_since() {
        let store = InMemoryStore::default();
        let now = Utc::now();
        let one_hour_ago = now - Duration::hours(1);
        let two_hours_ago = now - Duration::hours(2);

        // Call from 2 hours ago (should be excluded when querying from 90 min ago)
        let call1 = make_call(None, "claude-sonnet", 0.01, two_hours_ago);
        // Call from 1 hour ago (included)
        let call2 = make_call(None, "claude-sonnet", 0.02, one_hour_ago);
        // Call from now (included)
        let call3 = make_call(None, "claude-sonnet", 0.03, now);

        store.insert_inference_call(&call1).await.unwrap();
        store.insert_inference_call(&call2).await.unwrap();
        store.insert_inference_call(&call3).await.unwrap();

        let cutoff = now - Duration::minutes(90);
        let spend = store.get_spend_since(cutoff).await.unwrap();
        assert!((spend - 0.05).abs() < f64::EPSILON);

        // All-time spend
        let ancient = now - Duration::days(365);
        let total = store.get_spend_since(ancient).await.unwrap();
        assert!((total - 0.06).abs() < f64::EPSILON);
    }

    // 7. Spend by model
    #[tokio::test]
    async fn in_memory_spend_by_model() {
        let store = InMemoryStore::default();
        let now = Utc::now();

        let call1 = make_call(None, "claude-sonnet", 0.01, now);
        let call2 = make_call(None, "claude-sonnet", 0.02, now);
        let call3 = make_call(None, "gpt-4o", 0.05, now);

        store.insert_inference_call(&call1).await.unwrap();
        store.insert_inference_call(&call2).await.unwrap();
        store.insert_inference_call(&call3).await.unwrap();

        let cutoff = now - Duration::hours(1);
        let by_model = store.get_spend_by_model_since(cutoff).await.unwrap();

        assert_eq!(by_model.len(), 2);
        // Sorted alphabetically by model name
        let sonnet = by_model.iter().find(|(m, _)| m == "claude-sonnet").unwrap();
        let gpt = by_model.iter().find(|(m, _)| m == "gpt-4o").unwrap();

        assert!((sonnet.1 - 0.03).abs() < f64::EPSILON);
        assert!((gpt.1 - 0.05).abs() < f64::EPSILON);
    }

    // 7b. Usage aggregation is scoped to the subject and the window.
    #[tokio::test]
    async fn in_memory_usage_since_filters_by_subject_and_window() {
        let store = InMemoryStore::default();
        let subject = Uuid::new_v4();
        let now = Utc::now();

        // make_call records 100 input + 50 output tokens each.
        let mut c1 = make_call(None, "m", 0.01, now);
        c1.subject_id = Some(subject);
        let mut c2 = make_call(None, "m", 0.02, now);
        c2.subject_id = Some(subject);
        // Different subject — excluded.
        let mut c3 = make_call(None, "m", 0.05, now);
        c3.subject_id = Some(Uuid::new_v4());
        // Same subject but before the window — excluded.
        let mut c4 = make_call(None, "m", 0.04, now - Duration::hours(2));
        c4.subject_id = Some(subject);

        for c in [&c1, &c2, &c3, &c4] {
            store.insert_inference_call(c).await.unwrap();
        }

        let usage = store
            .get_usage_since(subject, now - Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(usage.requests, 2);
        assert_eq!(usage.input_tokens, 200);
        assert_eq!(usage.output_tokens, 100);
        assert_eq!(usage.total_tokens, 300);
        assert_eq!(usage.cost_usd_micros, 30_000); // $0.01 + $0.02 in micros (gh#241 S10)
    }

    // 7c. Unknown subject aggregates to zero.
    #[tokio::test]
    async fn in_memory_usage_since_unknown_subject_is_zero() {
        let store = InMemoryStore::default();
        let usage = store
            .get_usage_since(Uuid::new_v4(), Utc::now() - Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(usage, UsageTotals::default());
    }

    // 7d. Per-model usage folds every recorded call for that model since the
    // window start (gh#208 — the usage-read port the dynamic tier strategies
    // order by). Old calls are excluded; a model with no calls is absent.
    #[tokio::test]
    async fn in_memory_usage_by_model_since_folds_per_model_totals() {
        let store = InMemoryStore::default();
        let now = Utc::now();
        let since = now - Duration::hours(1);
        let c1 = make_call(None, "m1", 0.01, now);
        let c2 = make_call(None, "m1", 0.02, now);
        let c3 = make_call(None, "m2", 0.05, now);
        // Before the window — excluded from every model's totals.
        let c4 = make_call(None, "m1", 0.04, now - Duration::hours(2));
        for c in [&c1, &c2, &c3, &c4] {
            store.insert_inference_call(c).await.unwrap();
        }

        let mut by_model: HashMap<String, UsageTotals> = store
            .get_usage_by_model_since(since)
            .await
            .unwrap()
            .into_iter()
            .collect();
        let m1 = by_model.remove("m1").expect("m1 recorded in window");
        assert_eq!(m1.requests, 2);
        assert_eq!(m1.total_tokens, 300); // make_call: 100 in + 50 out per call
        assert_eq!(m1.cost_usd_micros, 30_000);
        let m2 = by_model.remove("m2").expect("m2 recorded in window");
        assert_eq!(m2.requests, 1);
        assert_eq!(m2.total_tokens, 150);
        assert!(
            by_model.is_empty(),
            "a model with no in-window calls is absent"
        );
    }

    // 7e. The defaulted port degrades to "no usage known" for stores that do
    // not implement it (back-compat, gh#208).
    #[tokio::test]
    async fn default_usage_by_model_since_is_empty() {
        struct Bare;
        #[async_trait::async_trait]
        impl GatewayStore for Bare {
            async fn insert_inference_call(
                &self,
                _c: &InferenceCall,
            ) -> Result<Uuid, GatewayError> {
                Ok(Uuid::new_v4())
            }
            async fn get_inference_calls_by_session(
                &self,
                _s: Uuid,
            ) -> Result<Vec<InferenceCall>, GatewayError> {
                Ok(Vec::new())
            }
            async fn get_spend_since(&self, _d: DateTime<Utc>) -> Result<f64, GatewayError> {
                Ok(0.0)
            }
            async fn get_spend_by_model_since(
                &self,
                _d: DateTime<Utc>,
            ) -> Result<Vec<(String, f64)>, GatewayError> {
                Ok(Vec::new())
            }
            async fn get_usage_since(
                &self,
                _s: Uuid,
                _d: DateTime<Utc>,
            ) -> Result<UsageTotals, GatewayError> {
                Ok(UsageTotals::default())
            }
            async fn insert_execution_trace(&self, _t: &StoredTrace) -> Result<Uuid, GatewayError> {
                Ok(Uuid::new_v4())
            }
            async fn get_execution_trace(
                &self,
                _i: Uuid,
            ) -> Result<Option<StoredTrace>, GatewayError> {
                Ok(None)
            }
            async fn get_traces_by_call(&self, _i: Uuid) -> Result<Vec<StoredTrace>, GatewayError> {
                Ok(Vec::new())
            }
        }
        let usages = Bare
            .get_usage_by_model_since(Utc::now() - Duration::hours(1))
            .await
            .unwrap();
        assert!(usages.is_empty(), "the default port reports no usage");
    }

    // 8. Insert and get trace
    #[tokio::test]
    async fn in_memory_insert_and_get_trace() {
        let store = InMemoryStore::default();
        let trace = make_trace(Some(Uuid::new_v4()));
        let expected_id = trace.id;

        let id = store.insert_execution_trace(&trace).await.unwrap();
        assert_eq!(id, expected_id);

        let retrieved = store.get_execution_trace(expected_id).await.unwrap();
        assert!(retrieved.is_some());
        let retrieved = retrieved.unwrap();
        assert_eq!(retrieved.id, expected_id);
        assert_eq!(retrieved.trace.request_id, trace.trace.request_id);
    }

    // 9. Get trace not found
    #[tokio::test]
    async fn in_memory_get_trace_not_found() {
        let store = InMemoryStore::default();
        let result = store.get_execution_trace(Uuid::new_v4()).await.unwrap();
        assert!(result.is_none());
    }

    // 10. Traces by call
    #[tokio::test]
    async fn in_memory_traces_by_call() {
        let store = InMemoryStore::default();
        let call_id = Uuid::new_v4();

        let trace1 = make_trace(Some(call_id));
        let trace2 = make_trace(Some(call_id));
        let trace3 = make_trace(Some(Uuid::new_v4())); // different call

        store.insert_execution_trace(&trace1).await.unwrap();
        store.insert_execution_trace(&trace2).await.unwrap();
        store.insert_execution_trace(&trace3).await.unwrap();

        let traces = store.get_traces_by_call(call_id).await.unwrap();
        assert_eq!(traces.len(), 2);
        assert!(traces.iter().all(|t| t.inference_call_id == Some(call_id)));
    }

    // gh#241 S10 — micro-dollar accounting: the fold sums each row's
    // CHARGED micros, so sub-milli calls accumulate instead of rounding
    // to zero per call.
    #[tokio::test]
    async fn sub_milli_calls_accumulate_instead_of_rounding_to_zero() {
        let store = InMemoryStore::default();
        let subject = Uuid::new_v4();
        let now = Utc::now();
        for _ in 0..1000 {
            let mut c = make_call(None, "m", 0.0000004, now);
            c.subject_id = Some(subject);
            store.insert_inference_call(&c).await.unwrap();
        }
        let usage = store
            .get_usage_since(subject, now - Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(usage.requests, 1000);
        assert_eq!(usage.cost_usd_micros, 1000);
    }

    #[tokio::test]
    async fn usage_sums_the_charged_amount_not_the_cost() {
        let store = InMemoryStore::default();
        let subject = Uuid::new_v4();
        let mut c = make_call(None, "m", 0.0, Utc::now());
        c.subject_id = Some(subject);
        c.charged_usd_micros = Some(5_000);
        store.insert_inference_call(&c).await.unwrap();
        let usage = store
            .get_usage_since(subject, Utc::now() - Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(usage.cost_usd_micros, 5_000);
    }

    #[tokio::test]
    async fn a_row_recorded_before_the_charged_column_is_charged_at_its_cost() {
        let store = InMemoryStore::default();
        let subject = Uuid::new_v4();
        let mut c = make_call(None, "m", 0.01, Utc::now());
        c.subject_id = Some(subject);
        // charged_usd_micros stays None (pre-column row).
        store.insert_inference_call(&c).await.unwrap();
        let usage = store
            .get_usage_since(subject, Utc::now() - Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(usage.cost_usd_micros, 10_000);
    }

    #[tokio::test]
    async fn charged_sums_saturate() {
        let store = InMemoryStore::default();
        let subject = Uuid::new_v4();
        for charged in [u64::MAX, 1] {
            let mut c = make_call(None, "m", 0.0, Utc::now());
            c.subject_id = Some(subject);
            c.charged_usd_micros = Some(charged);
            store.insert_inference_call(&c).await.unwrap();
        }
        let usage = store
            .get_usage_since(subject, Utc::now() - Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(usage.cost_usd_micros, u64::MAX);
    }

    // gh#241 S13 — a hold is ended by the row that names it.
    fn day_request_limit(limit: u64) -> Vec<QuotaLimit> {
        vec![QuotaLimit {
            unit: MeterUnit::Requests,
            window: Window::Day,
            limit,
        }]
    }

    #[tokio::test]
    async fn a_hold_that_is_never_ended_still_counts() {
        let store = InMemoryStore::default();
        let subject = Uuid::new_v4();
        let deltas = vec![(MeterUnit::Requests, Window::Day, 1)];
        store
            .reserve(subject, &deltas, &day_request_limit(1))
            .await
            .unwrap();
        // Never committed, released, or named by a row: still held.
        let err = store
            .reserve(subject, &deltas, &day_request_limit(1))
            .await
            .unwrap_err();
        assert!(
            matches!(err, GatewayError::QuotaExceeded { .. }),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn inserting_a_row_ends_the_holds_it_names() {
        let store = InMemoryStore::default();
        let subject = Uuid::new_v4();
        let deltas = vec![(MeterUnit::Requests, Window::Day, 1)];
        let reservation = store
            .reserve(subject, &deltas, &day_request_limit(2))
            .await
            .unwrap();
        let mut row = make_call(None, "m", 0.0, Utc::now());
        row.subject_id = Some(subject);
        row.reservations = vec![reservation.id];
        store.insert_inference_call(&row).await.unwrap();

        // Usage is exactly the row, once — hold and row do not stack.
        let usage = store
            .get_usage_since(subject, Utc::now() - Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(usage.requests, 1);
        // And the hold is gone: one more fits under the limit of 2
        // (row 1 + delta 1), which a surviving hold would refuse.
        store
            .reserve(subject, &deltas, &day_request_limit(2))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn committing_after_the_row_landed_changes_nothing() {
        let store = InMemoryStore::default();
        let subject = Uuid::new_v4();
        let deltas = vec![(MeterUnit::Requests, Window::Day, 1)];
        let reservation = store
            .reserve(subject, &deltas, &day_request_limit(2))
            .await
            .unwrap();
        let mut row = make_call(None, "m", 0.0, Utc::now());
        row.subject_id = Some(subject);
        row.reservations = vec![reservation.id];
        store.insert_inference_call(&row).await.unwrap();
        let before = store
            .get_usage_since(subject, Utc::now() - Duration::hours(1))
            .await
            .unwrap();

        // The engine's settled path ALSO calls commit after the row
        // lands: idempotent, changes nothing.
        store
            .commit(&reservation, &UsageTotals::default())
            .await
            .unwrap();
        let after = store
            .get_usage_since(subject, Utc::now() - Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(before, after);
        store
            .reserve(subject, &deltas, &day_request_limit(2))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_abandoned_hold_stops_counting_once_it_ages_out_of_its_window() {
        let store = InMemoryStore::default();
        let day_subject = Uuid::new_v4();
        let month_subject = Uuid::new_v4();
        let day_deltas = vec![(MeterUnit::Requests, Window::Day, 1)];
        let month_deltas = vec![(MeterUnit::Requests, Window::Month, 1)];
        let month_limit = vec![QuotaLimit {
            unit: MeterUnit::Requests,
            window: Window::Month,
            limit: 1,
        }];
        store
            .reserve(day_subject, &day_deltas, &day_request_limit(1))
            .await
            .unwrap();
        store
            .reserve(month_subject, &month_deltas, &month_limit)
            .await
            .unwrap();
        store.backdate_holds(day_subject, Duration::hours(25));
        store.backdate_holds(month_subject, Duration::hours(25));

        // 25h is past the Day window: free again.
        store
            .reserve(day_subject, &day_deltas, &day_request_limit(1))
            .await
            .expect("day hold aged out");
        // …but inside the Month window: still held.
        let err = store
            .reserve(month_subject, &month_deltas, &month_limit)
            .await
            .unwrap_err();
        assert!(
            matches!(err, GatewayError::QuotaExceeded { .. }),
            "month hold still counts: {err:?}"
        );
    }

    #[tokio::test]
    async fn a_hold_past_the_configured_ttl_stops_counting() {
        let store = InMemoryStore::default().with_hold_ttl(std::time::Duration::from_secs(3600));
        let subject = Uuid::new_v4();
        let deltas = vec![(MeterUnit::Requests, Window::Day, 1)];
        store
            .reserve(subject, &deltas, &day_request_limit(1))
            .await
            .unwrap();
        store.backdate_holds(subject, Duration::hours(2));
        store
            .reserve(subject, &deltas, &day_request_limit(1))
            .await
            .expect("past the configured TTL, inside the Day window");
    }

    #[tokio::test]
    async fn usage_is_counted_for_the_subject_and_for_the_caller() {
        // gh#241 S16: one row, two keys — the fold matches either id.
        let store = InMemoryStore::default();
        let subject = Uuid::new_v4();
        let caller = Uuid::new_v4();
        let mut c = make_call(None, "m", 0.0, Utc::now());
        c.subject_id = Some(subject);
        c.caller_id = Some(caller);
        store.insert_inference_call(&c).await.unwrap();

        let as_subject = store
            .get_usage_since(subject, Utc::now() - Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(as_subject.requests, 1);
        let as_caller = store
            .get_usage_since(caller, Utc::now() - Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(as_caller.requests, 1);
    }
}
