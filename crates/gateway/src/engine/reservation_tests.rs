//! How the engine ends the quota reservation it takes (gh#198): `commit` once
//! the call's ledger row is written — served or failed — and `release` only
//! when the call leaves no row.
//!
//! The doubles and builders come from `super::tests`, where every top-level
//! helper is `pub(super)`. A new engine test module is a file like this one
//! beside `decision_tests.rs`, declared in `engine/mod.rs`.

use super::tests::{
    FakeProbe, FakeStreamer, QuotaCall, RecordingStore, UsageAdapter, chat_request, collect_stream,
    gw_from, priced_chat_request, priced_gateway_config, register_chat_err, requests_per_day,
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
/// and $0.004 per 1k — as the totals a commit carries: $0.0028, which is 3
/// milli-dollars rounded.
fn priced_actuals() -> UsageTotals {
    UsageTotals {
        requests: 1,
        input_tokens: 1000,
        output_tokens: 500,
        total_tokens: 1500,
        cost_usd_millis: 3,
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
