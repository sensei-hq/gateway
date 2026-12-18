//! gh#241 S20: the store conformance suite, run against the in-memory
//! store — and against three wrappers that break one clause each, proving
//! the suite catches the break it names.
//!
//! Behind the `conformance` feature (`required-features` below): a
//! consumer enables it to run the same three functions against its own
//! `GatewayStore` from its own test suite.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use gateway::store::{GatewayStore, InMemoryStore, InferenceCall, StoredTrace, UsageTotals};
use gateway::store_conformance::{hard_caps, holds_expire, usage_accounting};
use kernel::types::error::GatewayError;

#[tokio::test]
async fn the_in_memory_store_keeps_the_usage_contract() {
    usage_accounting(&InMemoryStore::default()).await;
}

#[tokio::test]
async fn the_in_memory_store_keeps_the_hard_cap_contract() {
    hard_caps(Arc::new(InMemoryStore::default())).await;
}

#[tokio::test]
async fn the_in_memory_store_expires_its_holds() {
    // Without a TTL: holds stop counting per-window as they age past it.
    let store = Arc::new(InMemoryStore::default());
    let backdate_store = store.clone();
    holds_expire(store, None, move |subject, age| {
        let store = backdate_store.clone();
        async move { store.backdate_holds(subject, age) }
    })
    .await;

    // With a TTL: holds stop counting past it, inside their window.
    let store = Arc::new(InMemoryStore::default().with_hold_ttl(Duration::from_secs(60)));
    let backdate_store = store.clone();
    holds_expire(store, Some(Duration::from_secs(60)), move |subject, age| {
        let store = backdate_store.clone();
        async move { store.backdate_holds(subject, age) }
    })
    .await;
}

/// How a [`TestStore`] misbehaves — one mode per clause-breaking wrapper.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// `get_usage_since` rounds the summed micros down to whole millis —
    /// the pre-S10 per-call rounding defect, reintroduced at read time.
    MilliRounding,
    /// Claims hard caps but holds nothing: `reserve` is the trait's
    /// default soft check.
    SoftClaiming,
    /// Usage reads filter rows by `subject_id` only — rows charged to a
    /// caller never count under the caller's key.
    CallerBlind,
}

/// A delegating store with exactly one broken behaviour, per [`Mode`].
struct TestStore {
    inner: Arc<InMemoryStore>,
    mode: Mode,
    rows: std::sync::Mutex<Vec<InferenceCall>>,
}

impl TestStore {
    fn new(mode: Mode) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(InMemoryStore::default()),
            mode,
            rows: std::sync::Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl GatewayStore for TestStore {
    async fn insert_inference_call(
        &self,
        call: &InferenceCall,
    ) -> Result<uuid::Uuid, GatewayError> {
        self.rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(call.clone());
        self.inner.insert_inference_call(call).await
    }

    async fn get_inference_calls_by_session(
        &self,
        session_id: uuid::Uuid,
    ) -> Result<Vec<InferenceCall>, GatewayError> {
        self.inner.get_inference_calls_by_session(session_id).await
    }

    async fn get_spend_since(&self, since: DateTime<Utc>) -> Result<f64, GatewayError> {
        self.inner.get_spend_since(since).await
    }

    async fn get_spend_by_model_since(
        &self,
        since: DateTime<Utc>,
    ) -> Result<Vec<(String, f64)>, GatewayError> {
        self.inner.get_spend_by_model_since(since).await
    }

    async fn get_usage_since(
        &self,
        subject_id: uuid::Uuid,
        since: DateTime<Utc>,
    ) -> Result<UsageTotals, GatewayError> {
        match self.mode {
            Mode::MilliRounding => {
                let mut totals = self.inner.get_usage_since(subject_id, since).await?;
                totals.cost_usd_micros = (totals.cost_usd_micros / 1000) * 1000;
                Ok(totals)
            }
            Mode::CallerBlind => {
                let rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
                let mut totals = UsageTotals {
                    requests: 0,
                    input_tokens: 0,
                    output_tokens: 0,
                    total_tokens: 0,
                    cost_usd_micros: 0,
                };
                for row in rows.iter() {
                    if row.subject_id == Some(subject_id) && row.recorded_at >= since {
                        totals.requests += 1;
                        totals.input_tokens += u64::from(row.input_tokens.unwrap_or(0));
                        totals.output_tokens += u64::from(row.output_tokens.unwrap_or(0));
                        totals.total_tokens += u64::from(row.input_tokens.unwrap_or(0))
                            + u64::from(row.output_tokens.unwrap_or(0));
                        totals.cost_usd_micros += row.charged_micros();
                    }
                }
                Ok(totals)
            }
            Mode::SoftClaiming => self.inner.get_usage_since(subject_id, since).await,
        }
    }

    fn enforces_hard_caps(&self) -> bool {
        true
    }

    // No `reserve` override: the trait's soft default (read-check, hold
    // nothing) — correct for the usage-only mode; the SoftClaiming and
    // CallerBlind modes' brokenness is exactly this.

    async fn insert_execution_trace(
        &self,
        trace: &StoredTrace,
    ) -> Result<uuid::Uuid, GatewayError> {
        self.inner.insert_execution_trace(trace).await
    }

    async fn get_execution_trace(
        &self,
        id: uuid::Uuid,
    ) -> Result<Option<StoredTrace>, GatewayError> {
        self.inner.get_execution_trace(id).await
    }

    async fn get_traces_by_call(
        &self,
        inference_call_id: uuid::Uuid,
    ) -> Result<Vec<StoredTrace>, GatewayError> {
        self.inner.get_traces_by_call(inference_call_id).await
    }
}

#[tokio::test]
#[should_panic(expected = "sub-milli")]
async fn a_store_that_rounds_each_call_to_millis_fails_the_usage_contract() {
    let store = TestStore::new(Mode::MilliRounding);
    usage_accounting(&*store).await;
}

#[tokio::test]
#[should_panic]
async fn a_store_that_holds_nothing_fails_the_hard_cap_contract() {
    let store = TestStore::new(Mode::SoftClaiming);
    hard_caps(store).await;
}

#[tokio::test]
#[should_panic]
async fn a_store_that_ignores_the_caller_key_fails_the_hard_cap_contract() {
    let store = TestStore::new(Mode::CallerBlind);
    hard_caps(store).await;
}
