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

        caller: None,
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
            caller: None,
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
            caller: None,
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
        caller: None,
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
        caller: None,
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
            caller: None,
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
        caller: None,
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

        caller: None,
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

// ---------------------------------------------------------------------------
// gh#241 S14: a dollar cap holds before dispatch
// ---------------------------------------------------------------------------

/// Blocks inside `chat` until released; counts entries so a test can
/// observe how many calls are simultaneously in flight.
struct GatedAdapter {
    id: String,
    entered: Arc<std::sync::atomic::AtomicUsize>,
    released: Arc<std::sync::Mutex<bool>>,
    notify: Arc<tokio::sync::Notify>,
}

impl GatedAdapter {
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.notify.notify_waiters();
    }
}

impl crate::adapters::capability::Model for GatedAdapter {
    fn id(&self) -> &str {
        &self.id
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for GatedAdapter {
    async fn chat(
        &self,
        _cfg: &crate::types::config::RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        self.entered
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        loop {
            if *self.released.lock().unwrap() {
                break;
            }
            self.notify.notified().await;
        }
        Ok(crate::types::io::ChatResponse {
            content: Some("ok".to_string()),
            tool_calls: Vec::new(),
            usage: Some(TokenUsage {
                input_tokens: 1000,
                output_tokens: 500,
                total_tokens: 1500,
                ..TokenUsage::default()
            }),
            model: Some(self.id.clone()),
            finish_reason: Some(crate::types::io::FinishReason::Stop),
            degraded: false,
        })
    }
}

/// Sleeps past any request timeout used against it; reports no usage.
struct SlowPricedAdapter;

impl crate::adapters::capability::Model for SlowPricedAdapter {
    fn id(&self) -> &str {
        "priced"
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for SlowPricedAdapter {
    async fn chat(
        &self,
        _cfg: &crate::types::config::RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        Ok(crate::types::io::ChatResponse {
            content: Some("slow".to_string()),
            tool_calls: Vec::new(),
            usage: None,
            model: None,
            finish_reason: None,
            degraded: false,
        })
    }
}

/// Always rate-limited; counts calls.
struct CountingRateLimitAdapter {
    hits: Arc<std::sync::atomic::AtomicUsize>,
}

impl crate::adapters::capability::Model for CountingRateLimitAdapter {
    fn id(&self) -> &str {
        "priced"
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for CountingRateLimitAdapter {
    async fn chat(
        &self,
        _cfg: &crate::types::config::RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        self.hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(GatewayError::RateLimit {
            adapter: "priced".to_string(),
            retry_after_ms: None,
        })
    }
}

type TokenUsage = crate::types::cost::TokenUsage;

/// The hold one priced call carries under `config` — computed through
/// selection exactly as the engine computes it, so limits below are
/// sized FROM the hold rather than guessed.
fn priced_hold(gw: &Gateway, config: &GatewayConfig, req: &InferenceRequest) -> u64 {
    let criteria = Gateway::selection_criteria_for(req);
    let result = gw.selection_service(config).select_all(&criteria);
    super::util::hold_cost_micros(
        &result.all_candidates,
        super::util::estimate_input_tokens_pessimistic(&req.payload),
        None,
    )
}

fn dollar_gateway(store: Arc<dyn crate::store::GatewayStore>, limit_millis: u64) -> Gateway {
    let mut config = priced_gateway_config();
    config.constraints.tiers.insert(
        "free".to_string(),
        TierConstraints {
            quota: vec![QuotaLimit {
                unit: MeterUnit::CostUsdMillis,
                window: Window::Day,
                limit: limit_millis,
            }],
            per_capability: HashMap::new(),
        },
    );
    config.constraints.default = None;
    gw_from(config).with_store(store)
}

fn priced_authed(subject: Uuid) -> InferenceRequest {
    let mut req = priced_chat_request();
    req.session_id = Some(Uuid::new_v4());
    req.auth = Some(AuthContext {
        subject_id: subject,
        tier: Some("free".to_string()),
        caller: None,
    });
    req
}

#[tokio::test]
async fn a_dollar_cap_refuses_a_call_whose_hold_does_not_fit() {
    let gw = dollar_gateway(Arc::new(crate::store::InMemoryStore::default()), 1);
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "priced".to_string(),
            hits: hits.clone(),
        }))
        .await;
    let subject = Uuid::new_v4();
    let req = priced_authed(subject);
    let hold = priced_hold(&gw, &gw.config.read().await.clone(), &req);
    assert!(hold > 1000, "the hold alone busts a 1-milli cap: {hold}");

    let err = gw.execute(&req).await.expect_err("hold does not fit");
    match err {
        GatewayError::QuotaExceeded {
            unit, requested, ..
        } => {
            assert_eq!(unit, MeterUnit::CostUsdMillis);
            assert_eq!(requested, hold, "requested IS the hold");
        }
        other => panic!("expected QuotaExceeded, got {other:?}"),
    }
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "zero adapter calls"
    );
}

#[tokio::test]
async fn concurrent_calls_cannot_jointly_overshoot_a_dollar_cap() {
    let subject = Uuid::new_v4();
    let probe = dollar_gateway(Arc::new(crate::store::InMemoryStore::default()), 1);
    let hold = priced_hold(
        &probe,
        &probe.config.read().await.clone(),
        &priced_authed(subject),
    );
    assert!(hold > 0);
    // A cap that fits exactly five holds.
    let limit_millis = (5 * hold).div_ceil(1000);
    let gw = Arc::new(dollar_gateway(
        Arc::new(crate::store::InMemoryStore::default()),
        limit_millis,
    ));
    let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let released = Arc::new(std::sync::Mutex::new(false));
    let notify = Arc::new(tokio::sync::Notify::new());
    let gated = Arc::new(GatedAdapter {
        id: "priced".to_string(),
        entered: entered.clone(),
        released: released.clone(),
        notify: notify.clone(),
    });
    gw.adapters.register_chat(gated.clone()).await;

    let refused = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut handles = Vec::new();
    for _ in 0..20 {
        let gw = gw.clone();
        let refused = refused.clone();
        handles.push(tokio::spawn(async move {
            let req = priced_authed(subject);
            if matches!(
                gw.execute(&req).await,
                Err(GatewayError::QuotaExceeded { .. })
            ) {
                refused.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }));
    }
    // Wait until every task has either entered the adapter or been
    // refused at reserve — while the five admitted are still in flight.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while entered.load(std::sync::atomic::Ordering::SeqCst)
        + refused.load(std::sync::atomic::Ordering::SeqCst)
        < 20
    {
        assert!(
            std::time::Instant::now() < deadline,
            "entered {} refused {} — tasks did not settle",
            entered.load(std::sync::atomic::Ordering::SeqCst),
            refused.load(std::sync::atomic::Ordering::SeqCst)
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(entered.load(std::sync::atomic::Ordering::SeqCst), 5);
    assert_eq!(refused.load(std::sync::atomic::Ordering::SeqCst), 15);
    gated.release();
    for h in handles {
        h.await.expect("task joins");
    }
}

#[tokio::test]
async fn a_soft_store_would_overshoot_the_same_load() {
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
    let gw = Arc::new(gw_from(config).with_store(soft));
    let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let released = Arc::new(std::sync::Mutex::new(false));
    let notify = Arc::new(tokio::sync::Notify::new());
    let gated = Arc::new(GatedAdapter {
        id: "priced".to_string(),
        entered: entered.clone(),
        released: released.clone(),
        notify: notify.clone(),
    });
    gw.adapters.register_chat(gated.clone()).await;

    let subject = Uuid::new_v4();
    let mut handles = Vec::new();
    for _ in 0..20 {
        let gw = gw.clone();
        handles.push(tokio::spawn(async move {
            let _ = gw.execute(&priced_authed(subject)).await;
        }));
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while entered.load(std::sync::atomic::Ordering::SeqCst) < 20 {
        assert!(
            std::time::Instant::now() < deadline,
            "entered {} of 20",
            entered.load(std::sync::atomic::Ordering::SeqCst)
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        entered.load(std::sync::atomic::Ordering::SeqCst) > 5,
        "the soft check admits past the limit under concurrency (negative control)"
    );
    gated.release();
    for h in handles {
        h.await.expect("task joins");
    }
}

#[tokio::test]
async fn a_committed_call_frees_the_unused_part_of_its_hold() {
    let subject = Uuid::new_v4();
    let probe = dollar_gateway(Arc::new(crate::store::InMemoryStore::default()), 1);
    let hold = priced_hold(
        &probe,
        &probe.config.read().await.clone(),
        &priced_authed(subject),
    );
    // UsageAdapter charges 2800 micros ($0.0028 at the priced rates);
    // the limit admits one hold plus that actual, not two holds.
    assert!(hold > 2800, "hold {hold} exceeds the actual charge");
    let limit_millis = (hold + 2800).div_ceil(1000);
    let gw = dollar_gateway(
        Arc::new(crate::store::InMemoryStore::default()),
        limit_millis,
    );
    gw.adapters.register_chat(Arc::new(UsageAdapter)).await;

    gw.execute(&priced_authed(subject))
        .await
        .expect("first call fits its hold");
    // If the unused part of the hold (hold − 2800) were not freed, this
    // would refuse: used would still carry the full hold.
    gw.execute(&priced_authed(subject))
        .await
        .expect("second call fits once the first hold settles at actuals");
}

fn unpriced_chain_config() -> GatewayConfig {
    let mut config = priced_gateway_config();
    config.routers.insert("brother".to_string(), router(true));
    let mut bmodel = chat_model("bmodel", "brother", "bfam");
    bmodel.pricing = None;
    config.models.insert("bmodel".to_string(), bmodel);
    config.chains.insert(
        "c".to_string(),
        crate::types::config::FallbackChainConfig {
            id: "c".to_string(),
            capability: Capability::TextChat,
            models: vec![
                crate::types::config::ChainEntry {
                    model: "bmodel".to_string(),
                    router: Some("brother".to_string()),
                    api_model_id: None,
                    priority: 1,
                    plane: Default::default(),
                },
                crate::types::config::ChainEntry {
                    model: "priced".to_string(),
                    router: Some("priced".to_string()),
                    api_model_id: None,
                    priority: 2,
                    plane: Default::default(),
                },
            ],
            fallback_triggers: vec![],
        },
    );
    config
}

#[tokio::test]
async fn a_dollar_capped_call_skips_an_unpriced_candidate() {
    use crate::store::GatewayStore as _;
    let store = Arc::new(crate::store::InMemoryStore::default());
    let mut config = unpriced_chain_config();
    config.constraints.tiers.insert(
        "free".to_string(),
        TierConstraints {
            quota: vec![QuotaLimit {
                unit: MeterUnit::CostUsdMillis,
                window: Window::Day,
                limit: 1_000_000,
            }],
            per_capability: HashMap::new(),
        },
    );
    config.constraints.default = None;
    let gw = gw_from(config).with_store(store.clone());
    let b_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "brother".to_string(),
            hits: b_hits.clone(),
        }))
        .await;
    gw.adapters.register_chat(Arc::new(UsageAdapter)).await;

    // Twice: a withheld candidate stays withheld whatever its health
    // state (cooling or not) — the outcome is the same.
    for _ in 0..2 {
        let mut req = priced_chat_request();
        req.chain = Some("c".to_string());
        req.model = None;
        req.router = None;
        req.session_id = Some(Uuid::new_v4());
        req.auth = Some(AuthContext {
            subject_id: Uuid::new_v4(),
            tier: Some("free".to_string()),
            caller: None,
        });
        let resp = gw.execute(&req).await.expect("priced candidate serves");
        assert_eq!(resp.model.as_deref(), Some("priced"));
        assert_eq!(
            b_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the unpriced candidate is never attempted"
        );
        let call_id = resp.attribution.as_ref().expect("attribution").call_id;
        let traces = store.get_traces_by_call(call_id).await.expect("trace");
        assert_eq!(traces.len(), 1);
        assert!(
            traces[0]
                .trace
                .skipped
                .iter()
                .any(|s| s.model == "bmodel" && s.reason.contains("dollar cap")),
            "B is in the skip list with the cost-cap reason: {:?}",
            traces[0].trace.skipped
        );
    }
}

#[tokio::test]
async fn a_dollar_capped_call_with_nothing_priced_is_gated_with_a_remedy() {
    let mut config = unpriced_chain_config();
    config.chains.get_mut("c").unwrap().models.truncate(1);
    config.constraints.tiers.insert(
        "free".to_string(),
        TierConstraints {
            quota: vec![QuotaLimit {
                unit: MeterUnit::CostUsdMillis,
                window: Window::Day,
                limit: 1_000_000,
            }],
            per_capability: HashMap::new(),
        },
    );
    config.constraints.default = None;
    let gw = gw_from(config).with_store(Arc::new(crate::store::InMemoryStore::default()));
    let b_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "brother".to_string(),
            hits: b_hits.clone(),
        }))
        .await;

    let mut req = priced_chat_request();
    req.chain = Some("c".to_string());
    req.model = None;
    req.router = None;
    req.session_id = Some(Uuid::new_v4());
    req.auth = Some(AuthContext {
        subject_id: Uuid::new_v4(),
        tier: Some("free".to_string()),
        caller: None,
    });
    match gw.execute(&req).await {
        Err(GatewayError::AllGated {
            human_action,
            skipped,
            ..
        }) => {
            assert_eq!(
                human_action,
                Some(crate::types::error::HumanAction::DeclarePricing)
            );
            assert!(
                skipped.iter().any(|s| s.contains("bmodel")),
                "the skip text names the model: {skipped:?}"
            );
        }
        other => panic!("expected AllGated with a remedy, got {other:?}"),
    }
    assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_unpriced_chain_is_still_served_under_a_requests_only_cap() {
    let mut config = unpriced_chain_config();
    config.chains.get_mut("c").unwrap().models.truncate(1);
    config.constraints.tiers.insert(
        "free".to_string(),
        TierConstraints {
            quota: requests_per_day(5),
            per_capability: HashMap::new(),
        },
    );
    config.constraints.default = None;
    let gw = gw_from(config).with_store(Arc::new(crate::store::InMemoryStore::default()));
    let b_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "brother".to_string(),
            hits: b_hits.clone(),
        }))
        .await;

    let mut req = priced_chat_request();
    req.chain = Some("c".to_string());
    req.model = None;
    req.router = None;
    req.session_id = Some(Uuid::new_v4());
    req.auth = Some(AuthContext {
        subject_id: Uuid::new_v4(),
        tier: Some("free".to_string()),
        caller: None,
    });
    gw.execute(&req).await.expect("unpriced chain serves");
    assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_free_model_holds_nothing_against_a_dollar_cap() {
    let mut config = priced_gateway_config();
    let mut free = chat_model("free", "priced", "freefam");
    free.pricing = Some(crate::types::config::ModelPricing {
        input_per_1k: 0.0,
        output_per_1k: 0.0,
        per_request: None,
        cached_input_per_1k: None,
        cache_write_per_1k: None,
    });
    config.models.insert("free".to_string(), free);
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
    let gw = gw_from(config).with_store(Arc::new(crate::store::InMemoryStore::default()));
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "priced".to_string(),
            hits: hits.clone(),
        }))
        .await;

    let mut req = priced_authed(Uuid::new_v4());
    req.model = Some("free".to_string());
    gw.execute(&req).await.expect("a zero hold fits any cap");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_streamed_call_is_held_against_a_dollar_cap_before_its_first_chunk() {
    let gw = dollar_gateway(Arc::new(crate::store::InMemoryStore::default()), 1);
    gw.adapters.register_chat(Arc::new(UsageAdapter)).await;
    let req = priced_authed(Uuid::new_v4());
    match gw.execute_stream(&req).await {
        Err(e) => assert!(
            matches!(e, GatewayError::QuotaExceeded { .. }),
            "refused at reserve, before any stream: {e:?}"
        ),
        Ok(_) => panic!("a hold that does not fit must refuse before the stream opens"),
    }
}

#[tokio::test]
async fn an_unmetered_call_is_charged_its_presumption_against_a_dollar_cap() {
    let subject = Uuid::new_v4();
    let probe = dollar_gateway(Arc::new(crate::store::InMemoryStore::default()), 1);
    let hold = priced_hold(
        &probe,
        &probe.config.read().await.clone(),
        &priced_authed(subject),
    );
    assert!(hold > 0);
    // CountingOkAdapter reports no usage: each served call charges its
    // presumption (the hold figure) instead of a priced actual.
    let gw = dollar_gateway(Arc::new(crate::store::InMemoryStore::default()), 10);
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "priced".to_string(),
            hits: hits.clone(),
        }))
        .await;
    let mut served = 0u64;
    let mut err = None;
    for _ in 0..6 {
        match gw.execute(&priced_authed(subject)).await {
            Ok(_) => served += 1,
            Err(e) => {
                err = Some(e);
                break;
            }
        }
    }
    assert_eq!(served, 10_000 / hold, "each call charged its presumption");
    assert!(
        matches!(err, Some(GatewayError::QuotaExceeded { .. })),
        "then the cap refuses: {err:?}"
    );
}

#[tokio::test]
async fn a_loop_of_timed_out_calls_trips_a_dollar_cap() {
    let subject = Uuid::new_v4();
    let probe = dollar_gateway(Arc::new(crate::store::InMemoryStore::default()), 1);
    let hold = priced_hold(
        &probe,
        &probe.config.read().await.clone(),
        &priced_authed(subject),
    );
    assert!(hold > 0);
    let store = Arc::new(crate::store::InMemoryStore::default());
    let mut timed_out = 0u64;
    let mut refused = None;
    for _ in 0..8 {
        // Fresh gateway per call: a timeout may cool the endpoint, and
        // this test is about the CHARGE, not the lockout.
        let gw = dollar_gateway(store.clone(), 10);
        gw.adapters.register_chat(Arc::new(SlowPricedAdapter)).await;
        let mut req = priced_authed(subject);
        req.timeout_ms = Some(50);
        match gw.execute(&req).await {
            // Exhaustion wraps the attempt's Timeout; its attribution
            // is what the charge rides on.
            Err(GatewayError::AllAttemptsFailed { errors, .. }) if errors.contains("timeout") => {
                timed_out += 1;
            }
            Err(e) => {
                refused = Some(e);
                break;
            }
            Ok(_) => panic!("a 400ms adapter under a 50ms timeout must not answer"),
        }
    }
    assert_eq!(
        timed_out,
        10_000 / hold,
        "each timeout charged its presumption"
    );
    assert!(
        matches!(refused, Some(GatewayError::QuotaExceeded { .. })),
        "then the cap refuses: {refused:?}"
    );
}

#[tokio::test]
async fn a_rate_limited_call_charges_nothing() {
    let subject = Uuid::new_v4();
    let store = Arc::new(crate::store::InMemoryStore::default());
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for _ in 0..10 {
        // Fresh gateway per call (a rate limit locks the endpoint in
        // its own gateway); the shared store accumulates the charges —
        // which must stay zero.
        // A cap wide enough to admit the hold: the point is that the
        // rate-limited calls themselves charge nothing against it.
        let gw = dollar_gateway(store.clone(), 100_000);
        gw.adapters
            .register_chat(Arc::new(CountingRateLimitAdapter { hits: hits.clone() }))
            .await;
        let err = gw
            .execute(&priced_authed(subject))
            .await
            .expect_err("rate limited");
        assert!(
            !matches!(err, GatewayError::QuotaExceeded { .. }),
            "a rate limit is never a quota refusal: {err:?}"
        );
    }
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        10,
        "every call reached the provider: nothing was ever held against the cap"
    );
}

// ---------------------------------------------------------------------------
// gh#241 S15: abandoned calls settle as rows
// ---------------------------------------------------------------------------

/// Yields one chunk, then never yields again — a stream the consumer
/// abandons by dropping it mid-flight.
struct GatedStreamer;

impl crate::adapters::capability::Model for GatedStreamer {
    fn id(&self) -> &str {
        "priced"
    }
}

#[async_trait::async_trait]
impl crate::adapters::capability::ChatModel for GatedStreamer {
    async fn chat(
        &self,
        _cfg: &crate::types::config::RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<crate::types::io::ChatResponse, GatewayError> {
        Ok(crate::types::io::ChatResponse::default())
    }

    async fn chat_stream(
        &self,
        _cfg: &crate::types::config::RouterConfig,
        _req: &crate::types::io::ChatRequest,
    ) -> Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<Item = Result<crate::types::request::StreamChunk, GatewayError>>
                    + Send,
            >,
        >,
        GatewayError,
    > {
        use crate::types::request::StreamChunk;
        use futures::StreamExt as _;
        let first = Ok(StreamChunk {
            content: "hello".to_string(),
            finish_reason: None,
            usage: None,
            tool_calls: Vec::new(),
        });
        Ok(Box::pin(
            futures::stream::iter(vec![first]).chain(futures::stream::pending()),
        ))
    }
}

async fn wait_for_abandoned_row(
    store: &Arc<crate::store::InMemoryStore>,
    session: Uuid,
) -> crate::store::InferenceCall {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let rows = store
            .get_inference_calls_by_session(session)
            .await
            .expect("rows");
        if let Some(row) = rows
            .iter()
            .find(|r| r.error_type.as_deref() == Some("abandoned"))
        {
            return row.clone();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no abandoned row landed (rows: {rows:?})"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn a_stream_dropped_mid_flight_is_recorded_and_charged() {
    use futures::StreamExt as _;
    let subject = Uuid::new_v4();
    let probe = dollar_gateway(Arc::new(crate::store::InMemoryStore::default()), 1);
    let hold = priced_hold(
        &probe,
        &probe.config.read().await.clone(),
        &priced_authed(subject),
    );
    assert!(hold > 0);
    // A cap that admits exactly one hold.
    let store = Arc::new(crate::store::InMemoryStore::default());
    let gw = dollar_gateway(store.clone(), hold.div_ceil(1000));
    gw.adapters.register_chat(Arc::new(GatedStreamer)).await;

    let session = Uuid::new_v4();
    let mut req = priced_authed(subject);
    req.session_id = Some(session);
    let mut stream = gw.execute_stream(&req).await.expect("stream opens");
    let first = stream.next().await.expect("first chunk");
    assert!(matches!(first, StreamEvent::Chunk { .. }));
    drop(stream);

    let row = wait_for_abandoned_row(&store, session).await;
    assert_eq!(row.status, crate::store::CallStatus::Failed);
    assert_eq!(
        row.cost_basis,
        Some(crate::types::cost::CostBasis::Presumed),
        "charged at the presumption, like any unmetered failure"
    );
    // cost_usd stays 0 on a Presumed row with no reported usage (the
    // established Failed(Unknown) shape); the CHARGE is the pin.
    assert_eq!(row.cost_usd, 0.0);
    assert_eq!(
        row.charged_usd_micros,
        Some(hold),
        "the abandoned call is charged its hold figure"
    );

    // The hold is gone (settled by the row), and the charge counts:
    // the next call's hold no longer fits the cap.
    let err = gw
        .execute(&priced_authed(subject))
        .await
        .expect_err("the abandoned charge still counts");
    assert!(
        matches!(err, GatewayError::QuotaExceeded { .. }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn a_cancelled_unary_call_is_recorded_and_charged() {
    let subject = Uuid::new_v4();
    let probe = dollar_gateway(Arc::new(crate::store::InMemoryStore::default()), 1);
    let hold = priced_hold(
        &probe,
        &probe.config.read().await.clone(),
        &priced_authed(subject),
    );
    assert!(hold > 0);
    let store = Arc::new(crate::store::InMemoryStore::default());
    let gw = Arc::new(dollar_gateway(store.clone(), hold.div_ceil(1000)));
    let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let released = Arc::new(std::sync::Mutex::new(false));
    let notify = Arc::new(tokio::sync::Notify::new());
    gw.adapters
        .register_chat(Arc::new(GatedAdapter {
            id: "priced".to_string(),
            entered: entered.clone(),
            released,
            notify,
        }))
        .await;

    let session = Uuid::new_v4();
    let mut req = priced_authed(subject);
    req.session_id = Some(session);
    let task = {
        let gw = gw.clone();
        tokio::spawn(async move { gw.execute(&req).await })
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while entered.load(std::sync::atomic::Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "adapter never entered"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    task.abort();
    let _ = task.await;

    let row = wait_for_abandoned_row(&store, session).await;
    assert_eq!(row.status, crate::store::CallStatus::Failed);
    assert_eq!(row.charged_usd_micros, Some(hold));

    let err = gw
        .execute(&priced_authed(subject))
        .await
        .expect_err("the cancelled call's charge counts");
    assert!(
        matches!(err, GatewayError::QuotaExceeded { .. }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn a_consumer_that_stops_polling_at_done_is_not_recorded_twice() {
    use crate::store::GatewayStore as _;
    let store = Arc::new(crate::store::InMemoryStore::default());
    let gw = dollar_gateway(store.clone(), 100_000);
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: "priced".to_string(),
        }))
        .await;
    let session = Uuid::new_v4();
    let mut req = priced_authed(Uuid::new_v4());
    req.session_id = Some(session);
    let events = collect_stream(&gw, &req).await;
    assert!(matches!(events.last(), Some(StreamEvent::Done { .. })));
    // collect_stream dropped the stream after Done; settlement in
    // Drop must not add a second row.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let rows = store
        .get_inference_calls_by_session(session)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1, "exactly one row: {rows:?}");
    assert_eq!(rows[0].status, crate::store::CallStatus::Success);
}

#[tokio::test]
async fn a_loop_of_dropped_streams_trips_a_dollar_cap() {
    use futures::StreamExt as _;
    let subject = Uuid::new_v4();
    let probe = dollar_gateway(Arc::new(crate::store::InMemoryStore::default()), 1);
    let hold = priced_hold(
        &probe,
        &probe.config.read().await.clone(),
        &priced_authed(subject),
    );
    assert!(hold > 0);
    let store = Arc::new(crate::store::InMemoryStore::default());
    let gw = dollar_gateway(store.clone(), 10);
    gw.adapters.register_chat(Arc::new(GatedStreamer)).await;

    let mut dropped = 0u64;
    let mut refused = None;
    for _ in 0..6 {
        let session = Uuid::new_v4();
        let mut req = priced_authed(subject);
        req.session_id = Some(session);
        match gw.execute_stream(&req).await {
            Ok(mut stream) => {
                let _ = stream.next().await;
                drop(stream);
                // Serialize: let this abandonment settle before the
                // next reservation reads usage.
                let _row = wait_for_abandoned_row(&store, session).await;
                dropped += 1;
            }
            Err(e) => {
                refused = Some(e);
                break;
            }
        }
    }
    assert_eq!(
        dropped,
        10_000 / hold,
        "each dropped stream charged its hold"
    );
    assert!(
        matches!(refused, Some(GatewayError::QuotaExceeded { .. })),
        "then the cap refuses: {refused:?}"
    );
}

// ---------------------------------------------------------------------------
// gh#241 S16: per-caller caps with their own key
// ---------------------------------------------------------------------------

fn authed_with_caller(
    subject: Uuid,
    tier: Option<&str>,
    caller: Option<(Uuid, Vec<QuotaLimit>)>,
) -> InferenceRequest {
    let mut req = priced_chat_request();
    req.session_id = Some(Uuid::new_v4());
    req.auth = Some(AuthContext {
        subject_id: subject,
        tier: tier.map(Into::into),
        caller: caller.map(|(id, limits)| crate::types::request::CallerCaps { id, limits }),
    });
    req
}

#[tokio::test]
async fn a_caller_cap_is_enforced_without_any_tier() {
    let gw = gw_from(priced_gateway_config())
        .with_store(Arc::new(crate::store::InMemoryStore::default()));
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "priced".to_string(),
            hits: hits.clone(),
        }))
        .await;
    let tenant = Uuid::new_v4();
    let caller = Uuid::new_v4();
    let mk = || authed_with_caller(tenant, None, Some((caller, requests_per_day(1))));
    gw.execute(&mk())
        .await
        .expect("first call within caller cap");
    let err = gw.execute(&mk()).await.expect_err("caller cap reached");
    match err {
        GatewayError::QuotaExceeded { subject, .. } => {
            assert_eq!(subject, caller, "the refusal names the caller");
        }
        other => panic!("expected QuotaExceeded, got {other:?}"),
    }
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn two_callers_in_one_tenant_have_independent_caps() {
    let gw = gw_from(priced_gateway_config())
        .with_store(Arc::new(crate::store::InMemoryStore::default()));
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "priced".to_string(),
            hits: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }))
        .await;
    let tenant = Uuid::new_v4();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let mk = |caller: Uuid| authed_with_caller(tenant, None, Some((caller, requests_per_day(1))));
    gw.execute(&mk(a)).await.expect("A first");
    gw.execute(&mk(a)).await.expect_err("A capped");
    gw.execute(&mk(b)).await.expect("B has its own cap");
    gw.execute(&mk(b)).await.expect_err("B capped");
}

#[tokio::test]
async fn a_caller_cap_does_not_loosen_the_tenant_quota() {
    let mut config = priced_gateway_config();
    config.constraints.tiers.insert(
        "free".to_string(),
        TierConstraints {
            quota: requests_per_day(5),
            per_capability: HashMap::new(),
        },
    );
    config.constraints.default = None;
    let gw = gw_from(config).with_store(Arc::new(crate::store::InMemoryStore::default()));
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "priced".to_string(),
            hits: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }))
        .await;
    let tenant = Uuid::new_v4();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let mk = |caller: Uuid| {
        authed_with_caller(tenant, Some("free"), Some((caller, requests_per_day(5))))
    };
    for caller in [a, b, a, b, a] {
        gw.execute(&mk(caller)).await.expect("within tenant quota");
    }
    // Five tenant requests spent; the sixth caller cap (5 each) is
    // nowhere near — the TENANT quota refuses it.
    match gw.execute(&mk(b)).await {
        Err(GatewayError::QuotaExceeded { subject, .. }) => {
            assert_eq!(
                subject, tenant,
                "the tenant quota refused, not a caller cap"
            );
        }
        other => panic!("expected tenant QuotaExceeded, got {other:?}"),
    }
}

#[tokio::test]
async fn a_caller_refusal_names_the_caller_and_releases_the_tenant_hold() {
    let mut config = priced_gateway_config();
    config.constraints.tiers.insert(
        "free".to_string(),
        TierConstraints {
            quota: requests_per_day(1),
            per_capability: HashMap::new(),
        },
    );
    config.constraints.default = None;
    let gw = gw_from(config).with_store(Arc::new(crate::store::InMemoryStore::default()));
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "priced".to_string(),
            hits: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }))
        .await;
    let tenant = Uuid::new_v4();
    let capped_caller = Uuid::new_v4();
    // A caller cap of zero requests: always refused, naming the caller.
    let zero = vec![QuotaLimit {
        unit: MeterUnit::Requests,
        window: Window::Day,
        limit: 0,
    }];
    match gw
        .execute(&authed_with_caller(
            tenant,
            Some("free"),
            Some((capped_caller, zero)),
        ))
        .await
    {
        Err(GatewayError::QuotaExceeded { subject, .. }) => {
            assert_eq!(subject, capped_caller, "the refusal names the caller");
        }
        other => panic!("expected caller QuotaExceeded, got {other:?}"),
    }
    // The tenant hold taken before the caller refusal was released:
    // a caller-free call under the tenant's 1/day quota still fits.
    let mut req = priced_chat_request();
    req.session_id = Some(Uuid::new_v4());
    req.auth = Some(AuthContext {
        subject_id: tenant,
        tier: Some("free".to_string()),
        caller: None,
    });
    gw.execute(&req)
        .await
        .expect("tenant hold was released on the caller refusal");
}

#[tokio::test]
async fn a_row_records_both_the_subject_and_the_caller() {
    use crate::store::GatewayStore as _;
    let store = Arc::new(crate::store::InMemoryStore::default());
    let gw = gw_from(priced_gateway_config()).with_store(store.clone());
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "priced".to_string(),
            hits: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }))
        .await;
    let tenant = Uuid::new_v4();
    let caller = Uuid::new_v4();
    let session = Uuid::new_v4();
    let mut req = authed_with_caller(tenant, None, Some((caller, requests_per_day(5))));
    req.session_id = Some(session);
    gw.execute(&req).await.expect("served");
    let rows = store
        .get_inference_calls_by_session(session)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].subject_id, Some(tenant));
    assert_eq!(rows[0].caller_id, Some(caller));
}

#[tokio::test]
async fn caller_limits_without_a_store_fail_closed() {
    let gw = gw_from(priced_gateway_config());
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "priced".to_string(),
            hits: hits.clone(),
        }))
        .await;
    let req = authed_with_caller(
        Uuid::new_v4(),
        None,
        Some((Uuid::new_v4(), requests_per_day(5))),
    );
    let err = gw.execute(&req).await.expect_err("fail closed");
    assert!(matches!(err, GatewayError::InvalidConfig(_)), "got {err:?}");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn caller_limits_on_a_soft_store_are_refused() {
    let soft: Arc<dyn crate::store::GatewayStore> = Arc::new(SoftOnlyStore(Arc::new(
        crate::store::InMemoryStore::default(),
    )));
    let gw = gw_from(priced_gateway_config()).with_store(soft);
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "priced".to_string(),
            hits: hits.clone(),
        }))
        .await;
    let req = authed_with_caller(
        Uuid::new_v4(),
        None,
        Some((Uuid::new_v4(), requests_per_day(5))),
    );
    let err = gw.execute(&req).await.expect_err("soft store refused");
    assert!(
        matches!(err, GatewayError::InvalidConfig(_)),
        "execute: got {err:?}"
    );
    match gw.execute_stream(&req).await {
        Err(e) => assert!(
            matches!(e, GatewayError::InvalidConfig(_)),
            "execute_stream: got {e:?}"
        ),
        Ok(_) => panic!("execute_stream: caller limits on a soft store must refuse"),
    }
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------------------
// gh#241 S17: require_auth
// ---------------------------------------------------------------------------

fn require_auth_gateway() -> Gateway {
    let mut config = priced_gateway_config();
    config.constraints.require_auth = true;
    gw_from(config)
}

#[tokio::test]
async fn an_anonymous_call_is_refused_when_identity_is_required() {
    let gw = require_auth_gateway();
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "priced".to_string(),
            hits: hits.clone(),
        }))
        .await;
    let req = priced_chat_request(); // no auth
    let err = gw.execute(&req).await.expect_err("anonymous refused");
    assert!(
        matches!(err, GatewayError::InvalidRequest { .. }),
        "execute: got {err:?}"
    );
    assert!(!err.is_retryable());
    match gw.execute_stream(&req).await {
        Err(e) => {
            assert!(
                matches!(e, GatewayError::InvalidRequest { .. }),
                "execute_stream: got {e:?}"
            );
            assert!(!e.is_retryable());
        }
        Ok(_) => panic!("execute_stream: anonymous must refuse"),
    }
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "zero adapter calls"
    );
}

#[tokio::test]
async fn an_anonymous_panel_is_refused_as_a_whole() {
    use crate::types::config::{ConsensusConfig, PanelConfig, PanelSlot, RoleSpec};
    let mut config = priced_gateway_config();
    config.constraints.require_auth = true;
    config.panels.insert(
        "p".to_string(),
        PanelConfig {
            id: "p".to_string(),
            capability: Capability::TextChat,
            distinct_by: crate::types::config::DistinctBy::None,
            strict: false,
            slots: vec![PanelSlot {
                chain: "c".to_string(),
                label: None,
                system_prompt: None,
            }],
        },
    );
    config.consensus.insert(
        "cons".to_string(),
        ConsensusConfig {
            id: "cons".to_string(),
            capability: Capability::TextChat,
            panel: PanelConfig {
                id: "debate".to_string(),
                capability: Capability::TextChat,
                distinct_by: crate::types::config::DistinctBy::None,
                strict: false,
                slots: vec![PanelSlot {
                    chain: "c".to_string(),
                    label: None,
                    system_prompt: None,
                }],
            },
            synthesizer: RoleSpec {
                chain: "c".to_string(),
                system_prompt: None,
            },
            judge: None,
            judge_quorum: None,
        },
    );
    let gw = gw_from(config);
    let panel = gw
        .config
        .read()
        .await
        .panels
        .get("p")
        .cloned()
        .expect("panel p");
    let req = priced_chat_request(); // no auth
    let err = gw
        .execute_panel(&req, &panel)
        .await
        .expect_err("anonymous panel refused as a whole");
    assert!(
        matches!(err, GatewayError::InvalidRequest { .. }),
        "execute_panel: got {err:?}"
    );
    let mut addressed = req.clone();
    addressed.consensus = Some("cons".to_string());
    let err = gw
        .execute_consensus_addressed(&addressed)
        .await
        .expect_err("anonymous addressed consensus refused as a whole");
    assert!(
        matches!(err, GatewayError::InvalidRequest { .. }),
        "execute_consensus_addressed: got {err:?}"
    );
}

#[tokio::test]
async fn an_anonymous_call_is_served_when_identity_is_not_required() {
    let gw = gw_from(priced_gateway_config());
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "priced".to_string(),
            hits: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }))
        .await;
    gw.execute(&priced_chat_request())
        .await
        .expect("anonymous serves by default");
}

#[tokio::test]
async fn an_identified_call_with_no_limits_is_served_under_require_auth() {
    let gw = require_auth_gateway();
    gw.adapters
        .register_chat(Arc::new(CountingOkAdapter {
            id: "priced".to_string(),
            hits: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }))
        .await;
    let mut req = priced_chat_request();
    req.session_id = Some(Uuid::new_v4());
    req.auth = Some(AuthContext {
        subject_id: Uuid::new_v4(),
        tier: None,
        caller: None,
    });
    gw.execute(&req)
        .await
        .expect("identified, unlimited: served — the flag requires identity, not a cap");
}
