//! SP-DATA-3: the in-memory [`SchedulerStore`] — the reference impl + parity target for
//! durable stores (torii's tenant-scoped `PgSchedulerStore`). `Clone` shares one `Arc`-backed map (the crash/resume seam, like
//! [`InMemoryJournal`](crate::InMemoryJournal)).

use chrono::{DateTime, Duration, Utc};
use orchestrator_core::graph::Graph;
use orchestrator_core::ids::RunId;
use orchestrator_core::{
    OrchestratorError, RunStatus, ScheduledRun, SchedulerStore, WakeAttempt, WakeReceiver,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// AG-8 #164: the in-memory hint channel's backlog. A subscriber that lags past this many
/// hints coalesces them into one re-check (hints are lossy by contract — see
/// [`WakeReceiver`]); the capacity only bounds how many hints a live subscriber can skip,
/// never correctness.
const WAKE_HINT_CAPACITY: usize = 1024;

#[derive(Clone)]
struct Row {
    graph: Graph,
    status: RunStatus,
    next_wake: Option<DateTime<Utc>>,
    claimed_at: Option<DateTime<Utc>>,
    reason: Option<String>,
    updated_at: DateTime<Utc>,
    /// AG-3: consecutive wake attempts since the last successful drive (see
    /// [`SchedulerStore::begin_wake_attempt`]).
    attempts: u32,
    /// AG-3: the error the latest attempt recorded, taken by the next `begin_wake_attempt`.
    last_wake_error: Option<String>,
}

/// In-memory durable-scheduler store. `Clone` shares one Arc-backed map.
#[derive(Clone)]
pub struct InMemorySchedulerStore {
    rows: Arc<Mutex<HashMap<RunId, Row>>>,
    /// SP-OPS-1.4: runs currently being driven. In-process, but NOT vacuous — one
    /// `Scheduler` drives up to `CLAIM_BATCH` runs through one `Executor`, and a caller may
    /// clone this store across tasks, so two concurrent drives of one run are reachable
    /// here exactly as they are across processes.
    driving: Arc<Mutex<std::collections::HashSet<RunId>>>,
    /// AG-8 #164: the hint channel behind `SchedulerStore::subscribe`. The sender is cloned
    /// with the store (like the Arc-backed maps), so every clone signals every subscriber.
    wakes: tokio::sync::broadcast::Sender<()>,
}

impl Default for InMemorySchedulerStore {
    fn default() -> Self {
        Self {
            rows: Arc::new(Mutex::new(HashMap::new())),
            driving: Arc::new(Mutex::new(std::collections::HashSet::new())),
            wakes: tokio::sync::broadcast::channel(WAKE_HINT_CAPACITY).0,
        }
    }
}

/// The in-memory hold: removes its run from `driving` on release, and on drop, so a panicking
/// drive cannot strand a run for the life of the process.
struct MemRunLock {
    run: RunId,
    driving: Arc<Mutex<std::collections::HashSet<RunId>>>,
}

#[async_trait::async_trait]
impl orchestrator_core::RunLock for MemRunLock {
    async fn release(self: Box<Self>) -> Result<(), OrchestratorError> {
        Ok(()) // `Drop` does the work, so an un-released lock behaves identically.
    }
}

impl Drop for MemRunLock {
    fn drop(&mut self) {
        self.driving
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.run);
    }
}

/// The in-memory [`WakeReceiver`]: hints sent after the subscription are buffered up to
/// [`WAKE_HINT_CAPACITY`]; a flood beyond that coalesces into ONE re-check. `changed` takes
/// `&self`, so the receiver is internally mutable behind a tokio `Mutex` (the async-aware one —
/// `recv` borrows `&mut`, and a `std` mutex held across that await would trip the
/// await-holding-lock lint).
struct MemWakeReceiver {
    rx: tokio::sync::Mutex<tokio::sync::broadcast::Receiver<()>>,
}

#[async_trait::async_trait]
impl WakeReceiver for MemWakeReceiver {
    async fn changed(&self) -> Result<(), OrchestratorError> {
        match self.rx.lock().await.recv().await {
            Ok(()) => Ok(()),
            // The subscriber lagged: the missed hints collapse into this one re-check.
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => Ok(()),
            // Every sender dropped (the store itself): never signal again — the poll fallback
            // owns liveness from here, rather than spinning on an immediately-resolving hint.
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                std::future::pending::<()>().await;
                unreachable!()
            }
        }
    }
}

impl InMemorySchedulerStore {
    pub fn new() -> Self {
        Self::default()
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<RunId, Row>> {
        self.rows.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Signal every subscriber that a row became claimable. Fails (silently) when no receiver
    /// exists — the common case — so this never errors a state transition.
    fn hint(&self) {
        let _ = self.wakes.send(());
    }
    fn observe(run: RunId, r: &Row) -> ScheduledRun {
        ScheduledRun {
            run,
            status: r.status,
            next_wake: r.next_wake,
            reason: r.reason.clone(),
            updated_at: r.updated_at,
        }
    }
}

#[async_trait::async_trait]
impl SchedulerStore for InMemorySchedulerStore {
    /// SP-OPS-1.4: non-blocking in-process exclusion, matching the Postgres semantics — a
    /// contended run is SKIPPED, never queued behind a drive that may run for minutes.
    async fn try_lock_run(
        &self,
        run: RunId,
    ) -> Result<Option<Box<dyn orchestrator_core::RunLock>>, OrchestratorError> {
        let taken = self
            .driving
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(run);
        Ok(taken.then(|| {
            Box::new(MemRunLock {
                run,
                driving: self.driving.clone(),
            }) as Box<dyn orchestrator_core::RunLock>
        }))
    }

    async fn enqueue(
        &self,
        run: RunId,
        graph: &Graph,
        now: DateTime<Utc>,
    ) -> Result<(), OrchestratorError> {
        let mut m = self.lock();
        if m.contains_key(&run) {
            return Err(OrchestratorError::Store(format!(
                "duplicate submit for run {run:?}"
            )));
        }
        m.insert(
            run,
            Row {
                graph: graph.clone(),
                status: RunStatus::Waking,
                next_wake: None,
                claimed_at: Some(now),
                reason: None,
                updated_at: now,
                // `submit`'s inline drive is the run's first attempt.
                attempts: 1,
                last_wake_error: None,
            },
        );
        Ok(())
    }

    /// AG-8 #162: the detached mirror — same loudness, but `Pending` (a queued
    /// row, never in-flight), due at the enqueue `now`, and zero attempts (no
    /// drive has happened yet — the first claim's `begin_wake_attempt` is the
    /// run's first attempt).
    async fn enqueue_pending(
        &self,
        run: RunId,
        graph: &Graph,
        now: DateTime<Utc>,
    ) -> Result<(), OrchestratorError> {
        let mut m = self.lock();
        if m.contains_key(&run) {
            return Err(OrchestratorError::Store(format!(
                "duplicate submit for run {run:?}"
            )));
        }
        m.insert(
            run,
            Row {
                graph: graph.clone(),
                status: RunStatus::Pending,
                next_wake: Some(now),
                claimed_at: None,
                reason: None,
                updated_at: now,
                attempts: 0,
                last_wake_error: None,
            },
        );
        drop(m);
        // AG-8 #164: a fresh Pending row is due at `now` — hint immediately so a
        // hint-driven driver does not wait out its poll interval to drive it.
        self.hint();
        Ok(())
    }

    /// AG-8 #164: the in-memory hint channel — every claimable transition hints (below).
    fn subscribe(&self) -> Box<dyn WakeReceiver> {
        Box::new(MemWakeReceiver {
            rx: tokio::sync::Mutex::new(self.wakes.subscribe()),
        })
    }

    /// AG-8 #165: bump `claimed_at` (and `updated_at` — it is a row change; the prune-age
    /// stamp now measures from the last activity, as the module's parity note below says).
    /// Conditional on `waking`, like every other transition.
    async fn renew_lease(&self, run: RunId, now: DateTime<Utc>) -> Result<(), OrchestratorError> {
        let mut m = self.lock();
        if let Some(r) = m.get_mut(&run)
            && r.status == RunStatus::Waking
        {
            r.claimed_at = Some(now);
            r.updated_at = now;
        }
        Ok(())
    }

    async fn record_paused(
        &self,
        run: RunId,
        next_wake: Option<DateTime<Utc>>,
        reason: &str,
    ) -> Result<(), OrchestratorError> {
        let mut m = self.lock();
        let armed = next_wake.is_some();
        if let Some(r) = m.get_mut(&run)
            && r.status == RunStatus::Waking
        {
            r.status = RunStatus::Paused;
            r.next_wake = next_wake;
            r.claimed_at = None;
            r.reason = Some(reason.to_string());
            // A drive that recorded a pause SUCCEEDED: the consecutive-failure count restarts.
            r.attempts = 0;
            r.last_wake_error = None;
        } else {
            // Not a waking row — no transition, so no hint (a hint for a no-op would only
            // wake every driver to re-check a state that did not change).
            return Ok(());
        }
        drop(m);
        // AG-8 #164: a deadline-armed pause is a scheduled wake. A null-deadline pause arms
        // nothing — its wake is `force_wake` (which hints), so it signals nothing here.
        if armed {
            self.hint();
        }
        Ok(())
    }

    async fn record_terminal(
        &self,
        run: RunId,
        status: RunStatus,
        reason: Option<&str>,
    ) -> Result<(), OrchestratorError> {
        let mut m = self.lock();
        if let Some(r) = m.get_mut(&run)
            && r.status == RunStatus::Waking
        {
            r.status = status;
            r.next_wake = None;
            r.claimed_at = None;
            r.reason = reason.map(str::to_string);
        }
        Ok(())
    }

    async fn claim_due(
        &self,
        now: DateTime<Utc>,
        lease: Duration,
        limit: usize,
    ) -> Result<Vec<(RunId, Graph)>, OrchestratorError> {
        let mut m = self.lock();
        let mut out = Vec::new();
        for (run, r) in m.iter_mut() {
            if out.len() >= limit {
                break;
            }
            let due_paused =
                r.status == RunStatus::Paused && r.next_wake.map(|w| w <= now).unwrap_or(false);
            // AG-8 #162: a queued detached row is due when its `next_wake` arrives
            // (enqueue stamps it `now`, so it is claimable from birth).
            let due_pending =
                r.status == RunStatus::Pending && r.next_wake.map(|w| w <= now).unwrap_or(true);
            // AG-3: on a `waking` row `next_wake` is the retry deadline `begin_wake_attempt`
            // armed — a lost drive is reclaimed only past BOTH its lease and its backoff.
            let stale_waking = r.status == RunStatus::Waking
                && r.claimed_at.map(|c| now - c > lease).unwrap_or(false)
                && r.next_wake.map(|w| w <= now).unwrap_or(true);
            if due_paused || due_pending || stale_waking {
                r.status = RunStatus::Waking;
                r.claimed_at = Some(now);
                r.updated_at = now;
                out.push((*run, r.graph.clone()));
            }
        }
        Ok(out)
    }

    async fn begin_wake_attempt(
        &self,
        run: RunId,
        retry_at: &(dyn Fn(u32) -> DateTime<Utc> + Send + Sync),
    ) -> Result<Option<WakeAttempt>, OrchestratorError> {
        let mut m = self.lock();
        let Some(r) = m.get_mut(&run) else {
            return Ok(None);
        };
        if r.status != RunStatus::Waking {
            return Ok(None);
        }
        r.attempts = r.attempts.saturating_add(1);
        r.next_wake = Some(retry_at(r.attempts));
        Ok(Some(WakeAttempt {
            attempt: r.attempts,
            last_error: r.last_wake_error.take(),
        }))
    }

    async fn record_wake_failed(
        &self,
        run: RunId,
        retry_at: DateTime<Utc>,
        error: &str,
    ) -> Result<(), OrchestratorError> {
        let mut m = self.lock();
        let transitioned = if let Some(r) = m.get_mut(&run)
            && r.status == RunStatus::Waking
        {
            r.status = RunStatus::Paused;
            r.next_wake = Some(retry_at);
            r.claimed_at = None;
            r.reason = Some(error.to_string());
            r.last_wake_error = Some(error.to_string());
            true
        } else {
            false
        };
        drop(m);
        // AG-8 #164: a backed-off retry is a scheduled wake (at `retry_at`).
        if transitioned {
            self.hint();
        }
        Ok(())
    }

    async fn status(&self, run: RunId) -> Result<Option<ScheduledRun>, OrchestratorError> {
        Ok(self.lock().get(&run).map(|r| Self::observe(run, r)))
    }

    async fn list_paused(&self) -> Result<Vec<ScheduledRun>, OrchestratorError> {
        Ok(self
            .lock()
            .iter()
            .filter(|(_, r)| r.status == RunStatus::Paused)
            .map(|(run, r)| Self::observe(*run, r))
            .collect())
    }

    async fn cancel(&self, run: RunId) -> Result<(), OrchestratorError> {
        let mut m = self.lock();
        if let Some(r) = m.get_mut(&run)
            && !r.status.is_terminal()
        {
            r.status = RunStatus::Cancelled;
            r.next_wake = None;
        }
        Ok(())
    }

    async fn force_wake(&self, run: RunId, now: DateTime<Utc>) -> Result<(), OrchestratorError> {
        let mut m = self.lock();
        let transitioned = if let Some(r) = m.get_mut(&run)
            && r.status == RunStatus::Paused
        {
            r.next_wake = Some(now);
            true
        } else {
            false
        };
        drop(m);
        // AG-8 #164: an operator's "wake now" is the most urgent hint there is.
        if transitioned {
            self.hint();
        }
        Ok(())
    }

    async fn count_terminal_before(&self, before: DateTime<Utc>) -> Result<u64, OrchestratorError> {
        Ok(self.lock().values().filter(|r| prunable(r, before)).count() as u64)
    }

    async fn prune_terminal(&self, before: DateTime<Utc>) -> Result<u64, OrchestratorError> {
        let mut m = self.lock();
        let before_len = m.len();
        m.retain(|_, r| !prunable(r, before));
        Ok((before_len - m.len()) as u64)
    }
}

/// The single eligibility predicate, shared by the count and the delete so the operator's
/// preview cannot disagree with the effect.
///
/// `RunStatus::is_terminal` is an ALLOWLIST (`Completed`|`Failed`|`Cancelled`), which is the
/// safety property: `paused` and `waking` are not merely excluded by name, they are outside
/// the set that is ever considered — so no age, and no future status added to the enum,
/// makes a live run eligible.
///
/// PARITY NOTE: this store stamps `updated_at` at `enqueue`/`claim_due`/`renew_lease` (AG-8
/// #165 — a renewal IS a row change) — its OTHER transition methods take no `now` and cannot
/// read a clock — whereas torii's `PgSchedulerStore` sets `updated_at = now()` on every
/// transition. So an in-memory row's age is measured from its last enqueue/claim/renewal
/// rather than from the moment it went terminal, which can make it eligible slightly sooner.
/// That gap is confined to the non-durable reference store (torii only ever prunes Postgres)
/// and cannot affect the safety property, which is keyed on status alone.
fn prunable(r: &Row, before: DateTime<Utc>) -> bool {
    r.status.is_terminal() && r.updated_at < before
}

#[cfg(test)]
mod tests {
    use super::*;
    use orchestrator_core::graph::Graph;
    use orchestrator_core::ids::RunId;
    use orchestrator_core::{RunStatus, SchedulerStore};

    fn t(secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_000_000 + secs, 0).unwrap()
    }
    fn run() -> RunId {
        RunId(uuid::Uuid::new_v4())
    }
    fn g() -> Graph {
        Graph { nodes: vec![] }
    }
    fn lease() -> Duration {
        Duration::seconds(60)
    }

    #[tokio::test]
    async fn claim_due_returns_a_due_paused_run_but_not_a_future_one() {
        let s = InMemorySchedulerStore::new();
        let (a, b) = (run(), run());
        s.enqueue(a, &g(), t(0)).await.unwrap();
        s.record_paused(a, Some(t(10)), "gated").await.unwrap();
        s.enqueue(b, &g(), t(0)).await.unwrap();
        s.record_paused(b, Some(t(100)), "gated").await.unwrap();
        let due = s.claim_due(t(20), lease(), 10).await.unwrap();
        assert_eq!(due.len(), 1, "only `a` is due");
        assert_eq!(due[0].0, a);
        assert_eq!(
            s.status(a).await.unwrap().unwrap().status,
            RunStatus::Waking,
            "claim flips to waking"
        );
    }

    /// AG-8 #162: `enqueue_pending` lands a real Pending row (never a drive),
    /// and `claim_due` picks it up once its `next_wake` has arrived.
    #[tokio::test]
    async fn enqueue_pending_lands_pending_and_claims_when_due() {
        let s = InMemorySchedulerStore::new();
        let (a, b) = (run(), run());
        s.enqueue_pending(a, &g(), t(0)).await.unwrap();
        s.enqueue_pending(b, &g(), t(0)).await.unwrap();
        assert_eq!(
            s.status(a).await.unwrap().unwrap().status,
            RunStatus::Pending,
            "a detached enqueue lands Pending, not Waking"
        );
        // Enqueue stamped next_wake = now, so both rows are due immediately — but a
        // LATER enqueue isn't claimed before its own wake time.
        let due = s.claim_due(t(0), lease(), 10).await.unwrap();
        assert_eq!(due.len(), 2, "both pending rows are claimed when due");
        assert_eq!(
            s.status(a).await.unwrap().unwrap().status,
            RunStatus::Waking,
            "the claim flips a pending row to waking"
        );
        let _ = b;
    }

    #[tokio::test]
    async fn enqueue_pending_is_a_loud_duplicate_like_enqueue() {
        let s = InMemorySchedulerStore::new();
        let a = run();
        s.enqueue_pending(a, &g(), t(0)).await.unwrap();
        assert!(
            s.enqueue_pending(a, &g(), t(0)).await.is_err(),
            "a second enqueue of the same run is loud"
        );
    }

    #[tokio::test]
    async fn claim_due_never_claims_a_null_deadline_pause() {
        let s = InMemorySchedulerStore::new();
        let a = run();
        s.enqueue(a, &g(), t(0)).await.unwrap();
        s.record_paused(a, None, "in-doubt").await.unwrap();
        assert!(
            s.claim_due(t(10_000), lease(), 10)
                .await
                .unwrap()
                .is_empty(),
            "NULL next_wake is never auto-woken"
        );
    }

    #[tokio::test]
    async fn claim_due_reclaims_a_stale_waking_but_not_a_fresh_one() {
        let s = InMemorySchedulerStore::new();
        let (stale, fresh) = (run(), run());
        s.enqueue(stale, &g(), t(0)).await.unwrap(); // claimed_at = t(0)
        s.enqueue(fresh, &g(), t(100)).await.unwrap(); // claimed_at = t(100)
        // now = t(120), lease = 60: stale (120-0 > 60) reclaimed; fresh (120-100 < 60) not.
        let due = s.claim_due(t(120), lease(), 10).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].0, stale);
    }

    #[tokio::test]
    async fn cancel_makes_a_paused_run_unwakeable() {
        let s = InMemorySchedulerStore::new();
        let a = run();
        s.enqueue(a, &g(), t(0)).await.unwrap();
        s.record_paused(a, Some(t(10)), "gated").await.unwrap();
        s.cancel(a).await.unwrap();
        assert_eq!(
            s.status(a).await.unwrap().unwrap().status,
            RunStatus::Cancelled
        );
        assert!(
            s.claim_due(t(1000), lease(), 10).await.unwrap().is_empty(),
            "a cancelled run is never claimed"
        );
    }

    #[tokio::test]
    async fn force_wake_makes_a_null_deadline_pause_claimable() {
        let s = InMemorySchedulerStore::new();
        let a = run();
        s.enqueue(a, &g(), t(0)).await.unwrap();
        s.record_paused(a, None, "in-doubt").await.unwrap();
        s.force_wake(a, t(50)).await.unwrap();
        let due = s.claim_due(t(60), lease(), 10).await.unwrap();
        assert_eq!(due.len(), 1, "force_wake makes it due");
        assert_eq!(due[0].0, a);
    }

    // ---- SP-DATA-4.1 #7: retention pruning -------------------------------------------
    //
    // `updated_at` in THIS store is stamped at `enqueue`/`claim_due`/`renew_lease` only (its
    // other transition methods take no `now`), so these tests age a row by enqueuing it at
    // `t(0)` and then pruning with a cutoff decades later — see `prune_terminal`'s impl comment.

    /// A cutoff so far past every row's `updated_at` that age can never be the reason a
    /// row survives — ~31 years after `t(0)`. The safety tests below rely on this: if a
    /// `paused` row survives THIS, it survived because of its status, not its age.
    fn far_future() -> DateTime<Utc> {
        t(1_000_000_000)
    }

    #[tokio::test]
    async fn prune_terminal_deletes_old_terminal_rows_of_every_terminal_status() {
        let s = InMemorySchedulerStore::new();
        let (c, f, x) = (run(), run(), run());
        for r in [c, f, x] {
            s.enqueue(r, &g(), t(0)).await.unwrap();
        }
        s.record_terminal(c, RunStatus::Completed, None)
            .await
            .unwrap();
        s.record_terminal(f, RunStatus::Failed, Some("boom"))
            .await
            .unwrap();
        s.cancel(x).await.unwrap();

        assert_eq!(s.count_terminal_before(far_future()).await.unwrap(), 3);
        assert_eq!(s.prune_terminal(far_future()).await.unwrap(), 3);
        for r in [c, f, x] {
            assert!(
                s.status(r).await.unwrap().is_none(),
                "every terminal status must be eligible"
            );
        }
        assert_eq!(
            s.prune_terminal(far_future()).await.unwrap(),
            0,
            "a second prune finds nothing left"
        );
    }

    #[tokio::test]
    async fn prune_terminal_keeps_a_terminal_row_newer_than_the_cutoff() {
        let s = InMemorySchedulerStore::new();
        let (old, new) = (run(), run());
        s.enqueue(old, &g(), t(0)).await.unwrap();
        s.enqueue(new, &g(), t(500)).await.unwrap();
        for r in [old, new] {
            s.record_terminal(r, RunStatus::Completed, None)
                .await
                .unwrap();
        }
        // Cutoff between the two: strictly-older-than, so `new` (at t(500)) is out of scope.
        assert_eq!(s.count_terminal_before(t(100)).await.unwrap(), 1);
        assert_eq!(s.prune_terminal(t(100)).await.unwrap(), 1);
        assert!(s.status(old).await.unwrap().is_none(), "the old one goes");
        assert!(
            s.status(new).await.unwrap().is_some(),
            "a terminal row inside the retention window stays"
        );
    }

    /// THE safety property. A `paused` run has no age at which it becomes safe to forget:
    /// it is live work awaiting a wake, and the in-doubt-mutation class pauses with a NULL
    /// `next_wake` and waits INDEFINITELY for a human. Deleting one destroys a run that was
    /// working correctly. The cutoff here is decades past both rows, so nothing but the
    /// status guard can be saving them.
    #[tokio::test]
    async fn prune_terminal_never_deletes_a_paused_run_however_old() {
        let s = InMemorySchedulerStore::new();
        let (timed, in_doubt) = (run(), run());
        s.enqueue(timed, &g(), t(0)).await.unwrap();
        s.record_paused(timed, Some(t(10)), "quota").await.unwrap();
        s.enqueue(in_doubt, &g(), t(0)).await.unwrap();
        s.record_paused(in_doubt, None, "in-doubt mutation")
            .await
            .unwrap();

        assert_eq!(
            s.count_terminal_before(far_future()).await.unwrap(),
            0,
            "a paused row must not even be COUNTED as prunable"
        );
        assert_eq!(s.prune_terminal(far_future()).await.unwrap(), 0);
        assert_eq!(
            s.status(timed).await.unwrap().unwrap().status,
            RunStatus::Paused,
            "a paused run awaiting a deadline is never prunable"
        );
        assert_eq!(
            s.status(in_doubt).await.unwrap().unwrap().status,
            RunStatus::Paused,
            "a NULL-deadline pause waits indefinitely for a human — deleting it is data loss"
        );
    }

    /// THE other safety property: a `waking` row may be a LIVE LEASE — an in-flight drive
    /// in another process. Its `claimed_at` being ancient means the lease is reclaimable,
    /// not that the run is disposable.
    #[tokio::test]
    async fn prune_terminal_never_deletes_a_waking_run_however_old() {
        let s = InMemorySchedulerStore::new();
        let a = run();
        s.enqueue(a, &g(), t(0)).await.unwrap(); // enqueue leaves it `waking`

        assert_eq!(s.count_terminal_before(far_future()).await.unwrap(), 0);
        assert_eq!(s.prune_terminal(far_future()).await.unwrap(), 0);
        assert_eq!(
            s.status(a).await.unwrap().unwrap().status,
            RunStatus::Waking,
            "a waking row may be an in-flight drive holding a lease"
        );
    }

    /// The count is the CLI's preview of the delete, so the two must agree on the same
    /// cutoff — a preview that over-counts asks an operator to consent to more than
    /// happens, and one that under-counts deletes more than they agreed to.
    #[tokio::test]
    async fn count_terminal_before_agrees_with_what_prune_deletes() {
        let s = InMemorySchedulerStore::new();
        let (done, paused, waking) = (run(), run(), run());
        s.enqueue(done, &g(), t(0)).await.unwrap();
        s.record_terminal(done, RunStatus::Completed, None)
            .await
            .unwrap();
        s.enqueue(paused, &g(), t(0)).await.unwrap();
        s.record_paused(paused, None, "in-doubt").await.unwrap();
        s.enqueue(waking, &g(), t(0)).await.unwrap();

        let counted = s.count_terminal_before(far_future()).await.unwrap();
        let deleted = s.prune_terminal(far_future()).await.unwrap();
        assert_eq!(counted, 1, "only the terminal row is in scope");
        assert_eq!(deleted, counted, "the preview must match the effect");
    }

    #[tokio::test]
    async fn record_paused_is_a_noop_after_cancel_no_resurrection() {
        let s = InMemorySchedulerStore::new();
        let a = run();
        s.enqueue(a, &g(), t(0)).await.unwrap(); // waking
        s.cancel(a).await.unwrap(); // cancelled
        s.record_paused(a, Some(t(10)), "gated").await.unwrap(); // conditional on waking → no-op
        assert_eq!(
            s.status(a).await.unwrap().unwrap().status,
            RunStatus::Cancelled,
            "cancel wins; the row is not resurrected"
        );
    }

    /// AG-8 #164: every transition that makes a row claimable signals the
    /// subscribers, so a hint-driven driver wakes promptly instead of polling
    /// to the next deadline.
    #[tokio::test]
    async fn a_claimable_transition_signals_subscribers() {
        let s = InMemorySchedulerStore::new();
        let hint = s.subscribe();
        let timeout = std::time::Duration::from_secs(5);

        // enqueue_pending lands due-immediately.
        s.enqueue_pending(run(), &g(), t(0)).await.unwrap();
        tokio::time::timeout(timeout, hint.changed())
            .await
            .expect("a hint follows enqueue_pending")
            .expect("the hint resolves");

        // record_paused with a deadline arms a wake.
        let a = run();
        s.enqueue(a, &g(), t(0)).await.unwrap();
        s.record_paused(a, Some(t(10)), "gated").await.unwrap();
        tokio::time::timeout(timeout, hint.changed())
            .await
            .expect("a hint follows record_paused")
            .expect("the hint resolves");

        // record_wake_failed backs off to a deadline.
        let b = run();
        s.enqueue(b, &g(), t(0)).await.unwrap();
        s.record_wake_failed(b, t(20), "boom").await.unwrap();
        tokio::time::timeout(timeout, hint.changed())
            .await
            .expect("a hint follows record_wake_failed")
            .expect("the hint resolves");

        // force_wake makes a null-deadline pause claimable.
        let c = run();
        s.enqueue(c, &g(), t(0)).await.unwrap();
        s.record_paused(c, None, "in-doubt").await.unwrap();
        s.force_wake(c, t(30)).await.unwrap();
        tokio::time::timeout(timeout, hint.changed())
            .await
            .expect("a hint follows force_wake")
            .expect("the hint resolves");
    }

    /// A null-deadline pause arms no wake, so it signals nothing — the poll
    /// fallback and `force_wake` own that class.
    #[tokio::test]
    async fn a_null_deadline_pause_signals_nothing() {
        let s = InMemorySchedulerStore::new();
        let hint = s.subscribe();
        let a = run();
        s.enqueue(a, &g(), t(0)).await.unwrap();
        s.record_paused(a, None, "in-doubt").await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), hint.changed())
                .await
                .is_err(),
            "no hint is signalled for a null-deadline pause"
        );
    }

    /// A subscriber that lags far behind collapses the backlog into one
    /// re-check instead of panicking or replaying every hint.
    #[tokio::test]
    async fn a_lagging_subscriber_gets_one_collapsed_hint() {
        let s = InMemorySchedulerStore::new();
        let hint = s.subscribe();
        for _ in 0..1100 {
            s.enqueue_pending(run(), &g(), t(0)).await.unwrap();
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), hint.changed())
            .await
            .expect("a collapsed hint follows a hint flood")
            .expect("the hint resolves");
    }

    /// AG-8 #165: renewing a waking row pushes the stale-lease reclaim out to the renewed
    /// deadline — the live-but-slow drive is not reclaimed mid-drive.
    #[tokio::test]
    async fn renew_lease_pushes_the_reclaim_past_the_renewed_deadline() {
        let s = InMemorySchedulerStore::new();
        let a = run();
        s.enqueue(a, &g(), t(0)).await.unwrap(); // waking, claimed_at = t(0), lease 60s
        s.renew_lease(a, t(59)).await.unwrap(); // claimed_at = t(59)
        assert!(
            s.claim_due(t(61), lease(), 100).await.unwrap().is_empty(),
            "the renewed row is not reclaimed one second past its ORIGINAL deadline"
        );
        let due = s.claim_due(t(120), lease(), 100).await.unwrap();
        assert_eq!(
            due.len(),
            1,
            "once the RENEWED lease has lapsed, the row is reclaimable again"
        );
        assert_eq!(due[0].0, a);
    }

    /// Renewal is conditional on `waking`, like every other transition: unknown and paused
    /// rows are a no-op (`Ok`), never an error and never a status change.
    #[tokio::test]
    async fn renew_lease_is_conditional_on_waking() {
        let s = InMemorySchedulerStore::new();
        let unknown = run();
        s.renew_lease(unknown, t(10)).await.unwrap();
        assert!(
            s.status(unknown).await.unwrap().is_none(),
            "renewing an unknown run creates nothing"
        );
        let a = run();
        s.enqueue(a, &g(), t(0)).await.unwrap();
        s.record_paused(a, Some(t(10)), "gated").await.unwrap();
        s.renew_lease(a, t(20)).await.unwrap();
        assert_eq!(
            s.status(a).await.unwrap().unwrap().status,
            RunStatus::Paused,
            "renewing a paused row does not wake it"
        );
        let due = s.claim_due(t(11), lease(), 100).await.unwrap();
        assert_eq!(
            due.len(),
            1,
            "a paused row's own deadline still fires after a renewal no-op"
        );
    }
}
