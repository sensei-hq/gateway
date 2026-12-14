//! The conformance suite must FAIL a scheduler backend that cannot hold every [`RunStatus`]
//! (gateway#200). A status added to the engine needs a matching value in an external store's
//! schema; a store that has not learned it either maps it onto an older status or never lands
//! it, and the run then reads back as something it is not. Both shapes below are what a
//! backend that predates `Rejected` (AG-8 #137) and `Pending` (AG-8 #162) does.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use orchestrator_core::{
    Graph, OrchestratorError, RunId, RunStatus, ScheduledRun, SchedulerStore, WakeAttempt,
    WakeReceiver,
};
use orchestrator_store::InMemorySchedulerStore;

#[derive(Clone, Copy)]
enum Stale {
    /// Its status column has no `rejected`: the write is folded onto `failed`.
    StoresRejectedAsFailed,
    /// It never overrode `enqueue_pending`, so a detached submit lands `waking`.
    HasNoPending,
}

/// A conforming in-memory scheduler store except for the statuses it does not know.
struct StaleScheduler {
    inner: InMemorySchedulerStore,
    mode: Stale,
}

#[async_trait]
impl SchedulerStore for StaleScheduler {
    async fn enqueue(
        &self,
        run: RunId,
        graph: &Graph,
        now: DateTime<Utc>,
    ) -> Result<(), OrchestratorError> {
        self.inner.enqueue(run, graph, now).await
    }

    async fn enqueue_pending(
        &self,
        run: RunId,
        graph: &Graph,
        now: DateTime<Utc>,
    ) -> Result<(), OrchestratorError> {
        match self.mode {
            Stale::HasNoPending => self.inner.enqueue(run, graph, now).await,
            Stale::StoresRejectedAsFailed => self.inner.enqueue_pending(run, graph, now).await,
        }
    }

    fn subscribe(&self) -> Box<dyn WakeReceiver> {
        self.inner.subscribe()
    }

    async fn renew_lease(&self, run: RunId, now: DateTime<Utc>) -> Result<(), OrchestratorError> {
        self.inner.renew_lease(run, now).await
    }

    async fn try_lock_run(
        &self,
        run: RunId,
    ) -> Result<Option<Box<dyn orchestrator_core::RunLock>>, OrchestratorError> {
        self.inner.try_lock_run(run).await
    }

    async fn record_paused(
        &self,
        run: RunId,
        next_wake: Option<DateTime<Utc>>,
        reason: &str,
    ) -> Result<(), OrchestratorError> {
        self.inner.record_paused(run, next_wake, reason).await
    }

    async fn record_terminal(
        &self,
        run: RunId,
        status: RunStatus,
        reason: Option<&str>,
    ) -> Result<(), OrchestratorError> {
        let status = match (self.mode, status) {
            (Stale::StoresRejectedAsFailed, RunStatus::Rejected) => RunStatus::Failed,
            (_, other) => other,
        };
        self.inner.record_terminal(run, status, reason).await
    }

    async fn claim_due(
        &self,
        now: DateTime<Utc>,
        lease: Duration,
        limit: usize,
    ) -> Result<Vec<(RunId, Graph)>, OrchestratorError> {
        self.inner.claim_due(now, lease, limit).await
    }

    async fn begin_wake_attempt(
        &self,
        run: RunId,
        retry_at: &(dyn Fn(u32) -> DateTime<Utc> + Send + Sync),
    ) -> Result<Option<WakeAttempt>, OrchestratorError> {
        self.inner.begin_wake_attempt(run, retry_at).await
    }

    async fn record_wake_failed(
        &self,
        run: RunId,
        retry_at: DateTime<Utc>,
        error: &str,
    ) -> Result<(), OrchestratorError> {
        self.inner.record_wake_failed(run, retry_at, error).await
    }

    async fn status(&self, run: RunId) -> Result<Option<ScheduledRun>, OrchestratorError> {
        self.inner.status(run).await
    }

    async fn list_paused(&self) -> Result<Vec<ScheduledRun>, OrchestratorError> {
        self.inner.list_paused().await
    }

    async fn cancel(&self, run: RunId) -> Result<(), OrchestratorError> {
        self.inner.cancel(run).await
    }

    async fn force_wake(&self, run: RunId, now: DateTime<Utc>) -> Result<(), OrchestratorError> {
        self.inner.force_wake(run, now).await
    }

    async fn count_terminal_before(&self, before: DateTime<Utc>) -> Result<u64, OrchestratorError> {
        self.inner.count_terminal_before(before).await
    }

    async fn prune_terminal(&self, before: DateTime<Utc>) -> Result<u64, OrchestratorError> {
        self.inner.prune_terminal(before).await
    }
}

#[tokio::test]
#[should_panic(expected = "every RunStatus reads back as written: rejected")]
async fn the_testkit_fails_a_scheduler_that_stores_rejected_as_failed() {
    let s = StaleScheduler {
        inner: InMemorySchedulerStore::new(),
        mode: Stale::StoresRejectedAsFailed,
    };
    orchestrator_testkit::scheduler(&s).await;
}

#[tokio::test]
#[should_panic(expected = "every RunStatus reads back as written: pending")]
async fn the_testkit_fails_a_scheduler_with_no_pending_status() {
    let s = StaleScheduler {
        inner: InMemorySchedulerStore::new(),
        mode: Stale::HasNoPending,
    };
    orchestrator_testkit::scheduler(&s).await;
}
