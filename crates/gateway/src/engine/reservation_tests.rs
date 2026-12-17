//! How the engine ends the quota reservation it takes (gh#198): `commit` once
//! the call's ledger row is written — served or failed — and `release` only
//! when the call leaves no row.
//!
//! The doubles and builders come from `super::tests`, where every top-level
//! helper is `pub(super)`. A new engine test module is a file like this one
//! beside `decision_tests.rs`, declared in `engine/mod.rs`.

use super::tests::{
    CountingOkAdapter, FakeProbe, FakeStreamFailer, FakeStreamer, QuotaCall, RecordingStore,
    SoftOnlyStore, UsageAdapter, chat_model, chat_request, collect_stream, gw_from,
    priced_chat_request, priced_gateway_config, register_chat_err, requests_per_day, router,
    test_config_with_noop,
};
use super::*;
use crate::types::config::{MeterUnit, TierConstraints, Window};
use crate::types::request::AuthContext;
use std::collections::HashMap;

/// The daily request allowance [`capped`] gives every subject.
const ALLOWANCE: u64 = 5;

/// A gateway over `config` that holds every authenticated caller to
/// [`ALLOWANCE`] requests a day and records what it asks of `store`.
fn capped(mut config: GatewayConfig, store: &Arc<RecordingStore>) -> Gateway {
    config.constraints.default = Some(TierConstraints {
        quota: requests_per_day(ALLOWANCE),
        per_capability: HashMap::new(),
    });
    gw_from(config).with_store(store.clone())
}

/// `request`, made by `subject`.
fn by(subject: Uuid, mut request: InferenceRequest) -> InferenceRequest {
    request.auth = Some(AuthContext {
        subject_id: subject,
        tier: None,
    });
    request
}

/// The reservation the store granted, read back from the first call it saw.
fn granted(calls: &[QuotaCall]) -> Reservation {
    match calls.first() {
        Some(QuotaCall::Reserve { reservation, .. }) => reservation.clone(),
        other => panic!("the first quota call must be the reserve, got {other:?}"),
    }
}

/// The reserve the engine makes for one call by `subject` under [`capped`]:
/// one request against the daily allowance.
fn the_reserve(subject: Uuid, reservation: &Reservation) -> QuotaCall {
    QuotaCall::Reserve {
        subject,
        deltas: vec![(MeterUnit::Requests, Window::Day, 1)],
        limits: requests_per_day(ALLOWANCE),
        reservation: reservation.clone(),
    }
}

/// What the `priced` doubles report — 1000 tokens in and 500 out, at $0.0008
/// and $0.004 per 1k — as the totals a commit carries: $0.0028 = 2800 micros.
fn priced_actuals() -> UsageTotals {
    UsageTotals {
        requests: 1,
        input_tokens: 1000,
        output_tokens: 500,
        total_tokens: 1500,
        cost_usd_micros: 2800,
    }
}

/// A provider that answers every call on the `noop` router with a 500.
async fn register_a_failing_noop(gw: &Gateway) {
    register_chat_err(gw, "noop", || GatewayError::ProviderError {
        adapter: "noop".into(),
        message: "upstream fell over".into(),
        status: Some(500),
    })
    .await;
}

#[tokio::test]
async fn a_served_call_commits_its_reservation_with_what_the_call_used() {
    let store = Arc::new(RecordingStore::default());
    let gw = capped(priced_gateway_config(), &store);
    gw.adapters.register_chat(Arc::new(UsageAdapter)).await;
    let subject = Uuid::new_v4();

    gw.execute(&by(subject, priced_chat_request()))
        .await
        .expect("the call is served");

    let calls = store.quota_calls();
    let reservation = granted(&calls);
    assert_eq!(
        calls,
        vec![
            the_reserve(subject, &reservation),
            QuotaCall::Commit {
                reservation,
                actual: priced_actuals(),
            },
        ],
        "a served call reserves once, then commits that reservation with its actual usage"
    );
    assert_eq!(
        store.calls_for("priced").len(),
        1,
        "the commit stands for the one row the call wrote"
    );
}

#[tokio::test]
async fn a_served_stream_commits_its_reservation_with_what_the_call_used() {
    let store = Arc::new(RecordingStore::default());
    let gw = capped(priced_gateway_config(), &store);
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "priced".to_string(),
        }))
        .await;
    let subject = Uuid::new_v4();

    let events = collect_stream(&gw, &by(subject, priced_chat_request())).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Done { .. })),
        "the stream runs to completion: {events:?}"
    );

    let calls = store.quota_calls();
    let reservation = granted(&calls);
    assert_eq!(
        calls,
        vec![
            the_reserve(subject, &reservation),
            QuotaCall::Commit {
                reservation,
                actual: priced_actuals(),
            },
        ],
        "a served stream settles its reservation exactly as `execute` does"
    );
}

/// A call that reached a provider and failed still writes its failed row, so
/// its reservation converts to recorded usage: it is committed, not released.
#[tokio::test]
async fn a_failed_call_that_left_a_row_commits_its_reservation() {
    let store = Arc::new(RecordingStore::default());
    let gw = capped(test_config_with_noop(), &store);
    register_a_failing_noop(&gw).await;
    let subject = Uuid::new_v4();

    let err = gw
        .execute(&by(subject, chat_request()))
        .await
        .expect_err("the only candidate fails");
    assert!(
        matches!(err, GatewayError::AllAttemptsFailed { .. }),
        "got {err:?}"
    );

    let calls = store.quota_calls();
    let reservation = granted(&calls);
    assert_eq!(
        calls,
        vec![
            the_reserve(subject, &reservation),
            QuotaCall::Commit {
                reservation,
                actual: UsageTotals {
                    requests: 1,
                    ..Default::default()
                },
            },
        ],
        "the failed row counts as one request, so the hold is committed"
    );
    let rows = store.calls_for("noop");
    assert_eq!(rows.len(), 1, "the failed call wrote its row");
    assert_eq!(rows[0].status, CallStatus::Failed);
}

/// The same failing walk, with a readiness probe that reports the model still
/// downloading: the call ends as `ModelNotReady` and writes no row, so there is
/// no usage to convert and the reservation is rolled back.
#[tokio::test]
async fn a_failed_call_that_left_no_row_releases_its_reservation() {
    let store = Arc::new(RecordingStore::default());
    let downloading = kernel::ProvisionPhase::Downloading {
        done: 3,
        total: Some(10),
    };
    let gw = capped(test_config_with_noop(), &store).with_readiness(Arc::new(FakeProbe {
        phases: HashMap::from([("noop".to_string(), downloading)]),
    }));
    register_a_failing_noop(&gw).await;
    let subject = Uuid::new_v4();

    let err = gw
        .execute(&by(subject, chat_request()))
        .await
        .expect_err("the only candidate fails");
    assert!(
        matches!(err, GatewayError::ModelNotReady { .. }),
        "got {err:?}"
    );

    let calls = store.quota_calls();
    let reservation = granted(&calls);
    assert_eq!(
        calls,
        vec![
            the_reserve(subject, &reservation),
            QuotaCall::Release { reservation },
        ],
        "a call that wrote no row releases its reservation and commits nothing"
    );
    assert!(
        store.calls_for("noop").is_empty(),
        "a not-ready model records no row"
    );
}

/// gh#241 S10: ten-thousandths of a cent per call must still trip a
/// dollar cap — the fold sums charged micros, so $0.0004 calls against
/// a 1-milli/day cap refuse within four calls (today each rounds to
/// zero milli and the cap never engages).
#[tokio::test]
async fn a_loop_of_sub_milli_calls_trips_a_dollar_cap() {
    let store = Arc::new(crate::store::InMemoryStore::default());
    let mut config = priced_gateway_config();
    // $0.0004 per call at the double's 1000-token input: input priced,
    // output free.
    let pricing = config
        .models
        .get_mut("priced")
        .unwrap()
        .pricing
        .as_mut()
        .unwrap();
    pricing.input_per_1k = 0.0004;
    pricing.output_per_1k = 0.0;
    config.constraints.tiers.insert(
        "free".to_string(),
        TierConstraints {
            quota: vec![QuotaLimit {
                unit: MeterUnit::CostUsdMillis,
                window: Window::Day,
                limit: 1,
            }],
            per_capability: HashMap::new(),
        },
    );
    config.constraints.default = None;
    let gw = gw_from(config).with_store(store);
    gw.adapters.register_chat(Arc::new(UsageAdapter)).await;

    let subject = Uuid::new_v4();
    let mut served = 0u32;
    let mut refusal = None;
    for _ in 0..8 {
        let mut req = priced_chat_request();
        req.session_id = Some(Uuid::new_v4());
        req.auth = Some(AuthContext {
            subject_id: subject,
            tier: Some("free".to_string()),
        });
        match gw.execute(&req).await {
            Ok(_) => served += 1,
            Err(e) => {
                refusal = Some(e);
                break;
            }
        }
    }
    let err = refusal.expect("the cap must eventually refuse");
    assert!(
        matches!(err, GatewayError::QuotaExceeded { .. }),
        "got {err:?}"
    );
    assert!(
        served < 4,
        "refused within four calls (served {served} first)"
    );
}

/// gh#241 S11: a quota refusal reports WHO was refused and WHAT the
/// call asked for — the subject key and the requested delta ride on
/// the error, not just the limit that was crossed.
#[tokio::test]
async fn a_quota_refusal_reports_the_key_and_what_the_call_asked_for() {
    let store = Arc::new(crate::store::InMemoryStore::default());
    let mut config = priced_gateway_config();
    config.constraints.tiers.insert(
        "free".to_string(),
        TierConstraints {
            quota: requests_per_day(1),
            per_capability: HashMap::new(),
        },
    );
    config.constraints.default = None;
    let gw = gw_from(config).with_store(store);
    gw.adapters.register_chat(Arc::new(UsageAdapter)).await;

    let subject = Uuid::new_v4();
    let mk = || {
        let mut req = priced_chat_request();
        req.session_id = Some(Uuid::new_v4());
        req.auth = Some(AuthContext {
            subject_id: subject,
            tier: Some("free".to_string()),
        });
        req
    };
    gw.execute(&mk()).await.expect("first call within quota");
    let err = gw.execute(&mk()).await.expect_err("second call refused");
    match err {
        GatewayError::QuotaExceeded {
            unit,
            window,
            limit,
            used,
            subject: refused_subject,
            requested,
        } => {
            assert_eq!(refused_subject, subject);
            assert_eq!(requested, 1, "one request was asked for");
            assert_eq!(unit, MeterUnit::Requests);
            assert_eq!(window, Window::Day);
            assert_eq!(limit, 1);
            assert_eq!(used, 1);
        }
        other => panic!("expected QuotaExceeded, got {other:?}"),
    }
}

/// A one-milli-a-day dollar cap, for the soft-store refusal tests.
fn dollar_per_day(limit: u64) -> Vec<QuotaLimit> {
    vec![QuotaLimit {
        unit: MeterUnit::CostUsdMillis,
        window: Window::Day,
        limit,
    }]
}

/// gh#241 S12: a dollar cap on a store that does not HOLD reservations
/// is refused (InvalidConfig) at both entry points, before any
/// provider call — the soft check would let concurrent calls jointly
/// overshoot it (S14's negative control proves the same shape).
#[tokio::test]
async fn a_dollar_limit_on_a_soft_store_is_refused() {
    let mut config = priced_gateway_config();
    config.constraints.tiers.insert(
        "free".to_string(),
        TierConstraints {
            quota: dollar_per_day(1_000_000),
            per_capability: HashMap::new(),
        },
    );
    config.constraints.default = None;
    let soft: Arc<dyn crate::store::GatewayStore> = Arc::new(SoftOnlyStore(Arc::new(
        crate::store::InMemoryStore::default(),
    )));
    let gw = gw_from(config).with_store(soft);
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "priced".to_string(),
            hits: hits.clone(),
        }))
        .await;

    let mut req = priced_chat_request();
    req.session_id = Some(Uuid::new_v4());
    req.auth = Some(AuthContext {
        subject_id: Uuid::new_v4(),
        tier: Some("free".to_string()),
    });

    let err = gw
        .execute(&req)
        .await
        .expect_err("dollar cap on a soft store");
    assert!(
        matches!(err, GatewayError::InvalidConfig(_)),
        "execute: got {err:?}"
    );
    match gw.execute_stream(&req).await {
        Ok(_) => panic!("execute_stream: dollar cap on a soft store must refuse"),
        Err(e) => assert!(
            matches!(e, GatewayError::InvalidConfig(_)),
            "execute_stream: got {e:?}"
        ),
    }
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "zero adapter calls"
    );
}

/// gh#241 S12: the refusal is dollar-shaped, not store-shaped — a
/// requests cap on the same soft store keeps the existing soft
/// behaviour and serves.
#[tokio::test]
async fn a_requests_limit_on_a_soft_store_still_works() {
    let mut config = priced_gateway_config();
    config.constraints.tiers.insert(
        "free".to_string(),
        TierConstraints {
            quota: requests_per_day(5),
            per_capability: HashMap::new(),
        },
    );
    config.constraints.default = None;
    let soft: Arc<dyn crate::store::GatewayStore> = Arc::new(SoftOnlyStore(Arc::new(
        crate::store::InMemoryStore::default(),
    )));
    let gw = gw_from(config).with_store(soft);
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "priced".to_string(),
            hits: hits.clone(),
        }))
        .await;

    let mut req = priced_chat_request();
    req.session_id = Some(Uuid::new_v4());
    req.auth = Some(AuthContext {
        subject_id: Uuid::new_v4(),
        tier: Some("free".to_string()),
    });
    gw.execute(&req)
        .await
        .expect("requests cap on a soft store serves");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------
// gh#241 S13: settlement — a hold is ended by the row that names it
// ---------------------------------------------------------------------------

/// A store whose every row insert FAILS, delegating everything else to
/// an inner [`crate::store::InMemoryStore`] (which holds reservations).
struct FailingInsertStore {
    inner: Arc<crate::store::InMemoryStore>,
}

#[async_trait::async_trait]
impl crate::store::GatewayStore for FailingInsertStore {
    fn enforces_hard_caps(&self) -> bool {
        true
    }
    async fn insert_inference_call(
        &self,
        _call: &crate::store::InferenceCall,
    ) -> Result<Uuid, GatewayError> {
        Err(GatewayError::ProviderError {
            adapter: "store".to_string(),
            message: "insert failed".to_string(),
            status: Some(500),
        })
    }
    async fn get_inference_calls_by_session(
        &self,
        s: Uuid,
    ) -> Result<Vec<crate::store::InferenceCall>, GatewayError> {
        self.inner.get_inference_calls_by_session(s).await
    }
    async fn get_spend_since(
        &self,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<f64, GatewayError> {
        self.inner.get_spend_since(since).await
    }
    async fn get_spend_by_model_since(
        &self,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<(String, f64)>, GatewayError> {
        self.inner.get_spend_by_model_since(since).await
    }
    async fn get_usage_since(
        &self,
        subject: Uuid,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<crate::store::UsageTotals, GatewayError> {
        self.inner.get_usage_since(subject, since).await
    }
    async fn reserve(
        &self,
        subject: Uuid,
        deltas: &[(MeterUnit, Window, u64)],
        limits: &[crate::types::config::QuotaLimit],
    ) -> Result<crate::store::Reservation, GatewayError> {
        self.inner.reserve(subject, deltas, limits).await
    }
    async fn commit(
        &self,
        r: &crate::store::Reservation,
        actual: &crate::store::UsageTotals,
    ) -> Result<(), GatewayError> {
        self.inner.commit(r, actual).await
    }
    async fn release(&self, r: &crate::store::Reservation) -> Result<(), GatewayError> {
        self.inner.release(r).await
    }
    async fn insert_execution_trace(
        &self,
        t: &crate::store::StoredTrace,
    ) -> Result<Uuid, GatewayError> {
        self.inner.insert_execution_trace(t).await
    }
    async fn get_execution_trace(
        &self,
        id: Uuid,
    ) -> Result<Option<crate::store::StoredTrace>, GatewayError> {
        self.inner.get_execution_trace(id).await
    }
    async fn get_traces_by_call(
        &self,
        id: Uuid,
    ) -> Result<Vec<crate::store::StoredTrace>, GatewayError> {
        self.inner.get_traces_by_call(id).await
    }
}

#[tokio::test]
async fn a_call_whose_row_cannot_be_written_keeps_its_hold() {
    let mut config = priced_gateway_config();
    config.constraints.tiers.insert(
        "free".to_string(),
        TierConstraints {
            quota: requests_per_day(1),
            per_capability: HashMap::new(),
        },
    );
    config.constraints.default = None;
    let store: Arc<dyn crate::store::GatewayStore> = Arc::new(FailingInsertStore {
        inner: Arc::new(crate::store::InMemoryStore::default()),
    });
    let gw = gw_from(config).with_store(store);
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "priced".to_string(),
            hits: hits.clone(),
        }))
        .await;

    let subject = Uuid::new_v4();
    let mk = || {
        let mut req = priced_chat_request();
        req.session_id = Some(Uuid::new_v4());
        req.auth = Some(AuthContext {
            subject_id: subject,
            tier: Some("free".to_string()),
        });
        req
    };
    // The call itself succeeds (metering is best-effort for the
    // caller), but its row did not land — so its hold stays.
    gw.execute(&mk()).await.expect("first call served");
    let err = gw.execute(&mk()).await.expect_err("hold still counted");
    assert!(
        matches!(err, GatewayError::QuotaExceeded { .. }),
        "got {err:?}"
    );
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the refused call never reached the provider"
    );
}

/// A store whose inserts stall far past the streaming write budget.
/// `Hang` never lands a row; `LandLater` detaches the real insert (a
/// buffered writer) and then stalls the CALL, so the row lands after
/// the bounded write has already given up on it.
struct StalledStore {
    inner: Arc<crate::store::InMemoryStore>,
    land_later: bool,
}

#[async_trait::async_trait]
impl crate::store::GatewayStore for StalledStore {
    fn enforces_hard_caps(&self) -> bool {
        true
    }
    async fn insert_inference_call(
        &self,
        call: &crate::store::InferenceCall,
    ) -> Result<Uuid, GatewayError> {
        if self.land_later {
            let inner = self.inner.clone();
            let owned = call.clone();
            tokio::spawn(async move {
                let _ = inner.insert_inference_call(&owned).await;
            });
        }
        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        self.inner.insert_inference_call(call).await
    }
    async fn get_inference_calls_by_session(
        &self,
        s: Uuid,
    ) -> Result<Vec<crate::store::InferenceCall>, GatewayError> {
        self.inner.get_inference_calls_by_session(s).await
    }
    async fn get_spend_since(
        &self,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<f64, GatewayError> {
        self.inner.get_spend_since(since).await
    }
    async fn get_spend_by_model_since(
        &self,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<(String, f64)>, GatewayError> {
        self.inner.get_spend_by_model_since(since).await
    }
    async fn get_usage_since(
        &self,
        subject: Uuid,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<crate::store::UsageTotals, GatewayError> {
        self.inner.get_usage_since(subject, since).await
    }
    async fn reserve(
        &self,
        subject: Uuid,
        deltas: &[(MeterUnit, Window, u64)],
        limits: &[crate::types::config::QuotaLimit],
    ) -> Result<crate::store::Reservation, GatewayError> {
        self.inner.reserve(subject, deltas, limits).await
    }
    async fn commit(
        &self,
        r: &crate::store::Reservation,
        actual: &crate::store::UsageTotals,
    ) -> Result<(), GatewayError> {
        self.inner.commit(r, actual).await
    }
    async fn release(&self, r: &crate::store::Reservation) -> Result<(), GatewayError> {
        self.inner.release(r).await
    }
    async fn insert_execution_trace(
        &self,
        t: &crate::store::StoredTrace,
    ) -> Result<Uuid, GatewayError> {
        self.inner.insert_execution_trace(t).await
    }
    async fn get_execution_trace(
        &self,
        id: Uuid,
    ) -> Result<Option<crate::store::StoredTrace>, GatewayError> {
        self.inner.get_execution_trace(id).await
    }
    async fn get_traces_by_call(
        &self,
        id: Uuid,
    ) -> Result<Vec<crate::store::StoredTrace>, GatewayError> {
        self.inner.get_traces_by_call(id).await
    }
}

fn requests_capped_gateway(store: Arc<dyn crate::store::GatewayStore>) -> Gateway {
    let mut config = priced_gateway_config();
    config.constraints.tiers.insert(
        "free".to_string(),
        TierConstraints {
            quota: requests_per_day(1),
            per_capability: HashMap::new(),
        },
    );
    config.constraints.default = None;
    gw_from(config).with_store(store)
}

fn authed_stream_request(subject: Uuid, session: Uuid) -> InferenceRequest {
    let mut req = priced_chat_request();
    req.session_id = Some(session);
    req.auth = Some(AuthContext {
        subject_id: subject,
        tier: Some("free".to_string()),
    });
    req
}

#[tokio::test(start_paused = true)]
async fn a_streamed_row_that_misses_its_write_budget_keeps_its_hold() {
    let inner = Arc::new(crate::store::InMemoryStore::default());
    let store: Arc<dyn crate::store::GatewayStore> = Arc::new(StalledStore {
        inner: inner.clone(),
        land_later: false,
    });
    let gw = requests_capped_gateway(store);
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "priced".to_string(),
        }))
        .await;

    let subject = Uuid::new_v4();
    let req = authed_stream_request(subject, Uuid::new_v4());
    let events = collect_stream(&gw, &req).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Done { .. })),
        "the stream still terminates: {events:?}"
    );
    // The bounded write gave up; the hold was left, not committed —
    // the next call at the limit is refused by it.
    let err = gw
        .execute(&authed_stream_request(subject, Uuid::new_v4()))
        .await
        .expect_err("held reservation still counts");
    assert!(
        matches!(err, GatewayError::QuotaExceeded { .. }),
        "got {err:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_row_that_lands_after_its_write_budget_is_counted_once() {
    use crate::store::GatewayStore as _;
    let inner = Arc::new(crate::store::InMemoryStore::default());
    let store: Arc<dyn crate::store::GatewayStore> = Arc::new(StalledStore {
        inner: inner.clone(),
        land_later: true,
    });
    let gw = requests_capped_gateway(store);
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "priced".to_string(),
        }))
        .await;

    let subject = Uuid::new_v4();
    let session = Uuid::new_v4();
    let req = authed_stream_request(subject, session);
    let events = collect_stream(&gw, &req).await;
    assert!(matches!(events.last(), Some(StreamEvent::Done { .. })));

    // Let the detached insert land.
    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    let rows = inner
        .get_inference_calls_by_session(session)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1, "the late row landed exactly once");
    let usage = inner
        .get_usage_since(subject, chrono::Utc::now() - chrono::Duration::hours(1))
        .await
        .expect("usage");
    assert_eq!(usage.requests, 1, "charged once, not hold-plus-row");
    // The hold is gone: a fresh reservation under a limit of 2 fits
    // (row 1 + delta 1); a surviving hold would refuse it.
    let deltas = vec![(MeterUnit::Requests, Window::Day, 1)];
    let limits = requests_per_day(2);
    inner
        .reserve(subject, &deltas, &limits)
        .await
        .expect("hold ended by the landed row");
}

/// gh#241 S13: a streamed walk that ends with dead-router skips
/// behind it still ends its hold exactly once. The spec names
/// `a_walk_that_ends_on_a_dead_router_skip_releases_its_hold` for the
/// post-loop terminal site (`stream.rs`, after the loop), but that
/// site is unreachable by construction: a dead-router skip is always
/// followed by the switch target's own attempt, and a terminal
/// failure with no eligible successor returns through the in-loop
/// exhaustion branch — so the loop never ends on a skip. The
/// post-loop site still releases defensively (see `stream.rs`); this
/// pins the reachable settlement: routed through two routers, both
/// terminal, the same-router candidate skipped between them, the
/// hold ends by the exhaustion row exactly once — no dangling
/// reservation.
#[tokio::test]
async fn a_walk_ending_on_dead_router_skips_ends_its_hold_once() {
    let store = Arc::new(RecordingStore::default());
    let mut config = priced_gateway_config();
    config.routers.insert("r1".to_string(), router(true));
    config.routers.insert("r2".to_string(), router(true));
    config
        .models
        .insert("m1".to_string(), chat_model("m1", "r1", "fam1"));
    config
        .models
        .insert("m2".to_string(), chat_model("m2", "r1", "fam2"));
    config
        .models
        .insert("m3".to_string(), chat_model("m3", "r2", "fam3"));
    let entry = |model: &str, router: &str, priority: u8| crate::types::config::ChainEntry {
        model: model.to_string(),
        router: Some(router.to_string()),
        api_model_id: None,
        priority,
        plane: Default::default(),
    };
    config.chains.insert(
        "c".to_string(),
        crate::types::config::FallbackChainConfig {
            id: "c".to_string(),
            capability: Capability::TextChat,
            models: vec![
                entry("m1", "r1", 1),
                entry("m2", "r1", 2),
                entry("m3", "r2", 3),
            ],
            fallback_triggers: vec![],
        },
    );
    config.constraints.default = Some(TierConstraints {
        quota: requests_per_day(5),
        per_capability: HashMap::new(),
    });
    let gw = gw_from(config).with_store(store.clone() as Arc<dyn crate::store::GatewayStore>);
    for r in ["r1", "r2"] {
        gw.adapters
            .register_chat(Arc::new(FakeStreamFailer {
                id: r.to_string(),
                status: 402,
            }))
            .await;
    }

    let mut req = chat_request();
    req.chain = Some("c".to_string());
    req.session_id = Some(Uuid::new_v4());
    req.auth = Some(AuthContext {
        subject_id: Uuid::new_v4(),
        tier: None,
    });
    let events = collect_stream(&gw, &req).await;
    assert!(
        matches!(events.last(), Some(StreamEvent::Error { .. })),
        "terminal error: {events:?}"
    );

    let calls = store.quota_calls();
    let reserves = calls
        .iter()
        .filter(|c| matches!(c, QuotaCall::Reserve { .. }))
        .count();
    let commits = calls
        .iter()
        .filter(|c| matches!(c, QuotaCall::Commit { .. }))
        .count();
    let releases = calls
        .iter()
        .filter(|c| matches!(c, QuotaCall::Release { .. }))
        .count();
    assert_eq!(reserves, 1);
    assert_eq!(
        commits + releases,
        1,
        "the hold is ended exactly once: {calls:?}"
    );
    assert_eq!(commits, 1, "ended by the exhaustion row: {calls:?}");
}
