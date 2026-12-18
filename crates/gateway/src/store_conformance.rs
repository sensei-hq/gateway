//! The store conformance suite (gh#241 S20), behind the `conformance`
//! feature.
//!
//! Three functions a consumer runs against its own [`GatewayStore`] from
//! its own test suite. Each panics, naming the contract clause that
//! failed, when the store breaks it:
//!
//! - [`usage_accounting`] — for every store: sub-milli rows accumulate,
//!   `charged_usd_micros` is what is summed, rows without it charge
//!   `ceil(cost_usd)`, and subjects, callers and windows are isolated.
//! - [`hard_caps`] — for stores whose `enforces_hard_caps` is true: the
//!   hard-cap contract clauses 1, 2, 4, 5 and 6 (atomic reserve, the
//!   caller key folds, a row ends its holds, idempotent settlement,
//!   refusal shape).
//! - [`holds_expire`] — clause 3: an un-ended hold counts until its
//!   window passes or the store's TTL does.
//!
//! The module is absent from default builds, so it is neither in
//! production binaries nor inside the coverage gate; enabling the
//! feature in a consumer's dev-dependencies is the whole wiring.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use kernel::types::capability::Capability;
use kernel::types::config::{MeterUnit, QuotaLimit, Window};
use kernel::types::error::GatewayError;
use uuid::Uuid;

use crate::store::{CallStatus, GatewayStore, InferenceCall};

/// One ledger row for the conformance checks: the fields the contracts
/// read, everything else inert.
#[allow(clippy::too_many_arguments)] // one helper, every field is load-bearing below
fn call_row(
    subject: Uuid,
    caller: Option<Uuid>,
    charged_usd_micros: Option<u64>,
    cost_usd: f64,
    input_tokens: u32,
    output_tokens: u32,
    recorded_at: DateTime<Utc>,
    reservations: Vec<Uuid>,
) -> InferenceCall {
    InferenceCall {
        id: Uuid::new_v4(),
        session_id: None,
        project_id: None,
        capability: Capability::TextChat,
        chain_id: None,
        adapter: "conformance".to_string(),
        model: "conformance-model".to_string(),
        api_model_id: None,
        input_tokens: Some(input_tokens),
        output_tokens: Some(output_tokens),
        cost_usd,
        cost_estimated: None,
        duration_ms: 0,
        status: CallStatus::Success,
        error_type: None,
        fallback_sequence: 0,
        recorded_at,
        subject_id: Some(subject),
        tier: None,
        run_id: None,
        credential_source: None,
        caller_id: caller,
        cost_basis: None,
        charged_usd_micros,
        reservations,
    }
}

/// Usage accounting: sub-milli rows accumulate, `charged_usd_micros` is
/// what is summed, rows without it charge `ceil(cost_usd)`, subjects,
/// callers and windows are isolated. For every store.
pub async fn usage_accounting(store: &dyn GatewayStore) {
    let subject = Uuid::new_v4();
    let other = Uuid::new_v4();
    let caller = Uuid::new_v4();
    let now = Utc::now();
    let in_window = now - chrono::Duration::minutes(5);

    let legacy_cost_usd = 0.002;
    let legacy_micros = kernel::types::cost::usd_to_micros_ceil(legacy_cost_usd);

    // Three sub-milli rows (400 micros each — under one $0.001 milli).
    let mut rows: Vec<InferenceCall> = (0..3)
        .map(|_| call_row(subject, None, Some(400), 0.0004, 10, 5, now, Vec::new()))
        .collect();
    rows.push(
        // Charged wins over the legacy column.
        call_row(subject, None, Some(250), 0.99, 0, 0, now, Vec::new()),
    );
    rows.push(
        // No charged figure: the legacy column is charged, ceilinged.
        call_row(subject, None, None, legacy_cost_usd, 0, 0, now, Vec::new()),
    );
    rows.push(
        // Neither: counts as a request, charges nothing.
        call_row(subject, None, None, 0.0, 0, 0, now, Vec::new()),
    );
    rows.push(
        // Charged to the subject AND to its caller (clause 2's fold).
        call_row(
            subject,
            Some(caller),
            Some(100),
            0.0001,
            0,
            0,
            now,
            Vec::new(),
        ),
    );
    rows.push(
        // Another subject's row: must not leak into `subject`.
        call_row(other, None, Some(777), 0.000777, 0, 0, now, Vec::new()),
    );
    rows.push(
        // Outside the window the totals are read over.
        call_row(
            subject,
            None,
            Some(555),
            0.000555,
            0,
            0,
            now - chrono::Duration::days(2),
            Vec::new(),
        ),
    );
    for row in &rows {
        store
            .insert_inference_call(row)
            .await
            .expect("usage_accounting: insert row");
    }

    let totals = store
        .get_usage_since(subject, in_window)
        .await
        .expect("usage_accounting: read subject usage");
    let expected_micros = 3 * 400 + 250 + legacy_micros + 100;
    assert_eq!(
        totals.cost_usd_micros, expected_micros,
        "usage_accounting: sub-milli rows must accumulate in micros and \
         charged_usd_micros (or the legacy ceil) is what is summed"
    );
    assert_eq!(
        totals.requests, 7,
        "usage_accounting: requests count the subject's rows inside the window"
    );
    assert_eq!(
        (totals.input_tokens, totals.output_tokens),
        (30, 15),
        "usage_accounting: token sums follow the same rows"
    );

    let caller_totals = store
        .get_usage_since(caller, in_window)
        .await
        .expect("usage_accounting: read caller usage");
    assert_eq!(
        (caller_totals.requests, caller_totals.cost_usd_micros),
        (1, 100),
        "usage_accounting: a row folds under its caller_id as well as its subject_id"
    );

    let other_totals = store
        .get_usage_since(other, in_window)
        .await
        .expect("usage_accounting: read other-subject usage");
    assert_eq!(
        (other_totals.requests, other_totals.cost_usd_micros),
        (1, 777),
        "usage_accounting: subjects are isolated"
    );
}

fn refusal_shape(err: &GatewayError, key: Uuid, requested: u64, clause: &str) {
    match err {
        GatewayError::QuotaExceeded {
            subject,
            requested: got,
            ..
        } => assert_eq!(
            (*subject, *got),
            (key, requested),
            "{clause}: a refusal carries the key it was called with as \
             subject and the delta as requested"
        ),
        other => panic!("{clause}: a crossed limit refuses with QuotaExceeded, got {other:?}"),
    }
}

/// The hard-cap contract, clauses 1, 2, 4, 5, 6. For stores whose
/// `enforces_hard_caps` is true.
pub async fn hard_caps(store: Arc<dyn GatewayStore>) {
    assert!(
        store.enforces_hard_caps(),
        "hard_caps: precondition — the store must return true from \
         enforces_hard_caps to be checked against the hard-cap contract"
    );

    // Clause 2 (checked first, so a caller-blind store names it): a row
    // charged to a caller counts under the CALLER's key at reserve time.
    {
        let subject = Uuid::new_v4();
        let caller = Uuid::new_v4();
        let limits = vec![QuotaLimit {
            unit: MeterUnit::Requests,
            window: Window::Day,
            limit: 1,
        }];
        let deltas = [(MeterUnit::Requests, Window::Day, 1)];
        store
            .insert_inference_call(&call_row(
                subject,
                Some(caller),
                None,
                0.0,
                0,
                0,
                Utc::now(),
                Vec::new(),
            ))
            .await
            .expect("hard_caps: insert caller row");
        let err = store.reserve(caller, &deltas, &limits).await.expect_err(
            "hard_caps clause 2: a row charged to a caller must count \
                 under the caller's key",
        );
        refusal_shape(&err, caller, 1, "hard_caps clause 6");
        let err = store.reserve(subject, &deltas, &limits).await.expect_err(
            "hard_caps clause 2: the same row must also count under \
                 its subject's key",
        );
        refusal_shape(&err, subject, 1, "hard_caps clause 6");
    }

    // Clauses 1 + 6: reserve is an atomic check-and-hold — ten
    // concurrent reserves against a limit of five admit exactly five.
    {
        let key = Uuid::new_v4();
        let limits = vec![QuotaLimit {
            unit: MeterUnit::Requests,
            window: Window::Day,
            limit: 5,
        }];
        let deltas = [(MeterUnit::Requests, Window::Day, 1)];
        let attempts = (0..10)
            .map(|_| {
                let store = store.clone();
                let limits = limits.clone();
                async move { store.reserve(key, &deltas, &limits).await }
            })
            .collect::<Vec<_>>();
        let results = futures::future::join_all(attempts).await;
        let admitted = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(
            admitted, 5,
            "hard_caps clause 1: concurrent reserves cannot jointly pass a limit"
        );
        for err in results.iter().filter_map(|r| r.as_ref().err()) {
            refusal_shape(err, key, 1, "hard_caps clause 6");
        }
    }

    // Clause 4: inserting a row that names a hold ends it in the same
    // step — hold and row are never both counted.
    {
        let key = Uuid::new_v4();
        let limits = vec![QuotaLimit {
            unit: MeterUnit::Requests,
            window: Window::Day,
            limit: 2,
        }];
        let deltas = [(MeterUnit::Requests, Window::Day, 1)];
        let hold = store
            .reserve(key, &deltas, &limits)
            .await
            .expect("hard_caps clause 4: first hold admitted");
        store
            .insert_inference_call(&call_row(
                key,
                None,
                None,
                0.0,
                0,
                0,
                Utc::now(),
                vec![hold.id],
            ))
            .await
            .expect("hard_caps clause 4: insert settling row");
        // Used is now exactly 1 (the row). If the hold still counted,
        // this reserve would see 2 and refuse.
        store.reserve(key, &deltas, &limits).await.expect(
            "hard_caps clause 4: a row naming its hold ends that hold \
                 in the same atomic step (no double count)",
        );
    }

    // Clause 5: commit and release are idempotent, in either order.
    {
        let key = Uuid::new_v4();
        let limits = vec![QuotaLimit {
            unit: MeterUnit::Requests,
            window: Window::Day,
            limit: 100,
        }];
        let deltas = [(MeterUnit::Requests, Window::Day, 1)];
        let committed = store
            .reserve(key, &deltas, &limits)
            .await
            .expect("hard_caps clause 5: hold admitted");
        let actual = crate::store::UsageTotals {
            requests: 1,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            cost_usd_micros: 0,
        };
        store
            .commit(&committed, &actual)
            .await
            .expect("hard_caps clause 5: commit settles the hold");
        store
            .commit(&committed, &actual)
            .await
            .expect("hard_caps clause 5: commit is idempotent");
        store
            .release(&committed)
            .await
            .expect("hard_caps clause 5: release after commit is a no-op");
        let released = store
            .reserve(key, &deltas, &limits)
            .await
            .expect("hard_caps clause 5: second hold admitted");
        store
            .release(&released)
            .await
            .expect("hard_caps clause 5: release ends the hold");
        store
            .release(&released)
            .await
            .expect("hard_caps clause 5: release is idempotent");
        store
            .commit(&released, &actual)
            .await
            .expect("hard_caps clause 5: commit after release is a no-op");
    }
}

/// Clause 3: an un-ended hold counts, stops counting for a `Day` limit
/// once older than a day while still counting for a `Month` limit, and
/// stops counting past `ttl` when the store was built with one.
/// `backdate` moves the holds of a key into the past; the consumer
/// implements it against its own hold storage (an UPDATE on a holds
/// table — `InMemoryStore::backdate_holds` for the in-memory store).
pub async fn holds_expire<F, Fut>(store: Arc<dyn GatewayStore>, ttl: Option<Duration>, backdate: F)
where
    F: Fn(Uuid, chrono::Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    let day_limit = vec![QuotaLimit {
        unit: MeterUnit::Requests,
        window: Window::Day,
        limit: 1,
    }];
    let day_deltas = [(MeterUnit::Requests, Window::Day, 1)];

    // Day window: two days old ⇒ no longer counts against a Day limit.
    {
        let key = Uuid::new_v4();
        store
            .reserve(key, &day_deltas, &day_limit)
            .await
            .expect("holds_expire clause 3: first hold admitted");
        store
            .reserve(key, &day_deltas, &day_limit)
            .await
            .expect_err("holds_expire clause 3: an un-ended hold counts as used");
        backdate(key, chrono::Duration::days(2)).await;
        store.reserve(key, &day_deltas, &day_limit).await.expect(
            "holds_expire clause 3: a hold older than the Day window \
                 stops counting for a Day limit",
        );
    }

    // Month window: an aged hold still counts against a Month limit.
    // The age must stay inside the TTL when the store has one (past the
    // TTL the hold is gone for every window), so it is half the TTL on a
    // TTL store, two days on a TTL-less one — inside the Month window
    // either way.
    let month_age = match ttl {
        None => chrono::Duration::days(2),
        Some(t) => chrono::Duration::from_std(t / 2).unwrap_or(chrono::Duration::days(2)),
    };
    if !month_age.is_zero() {
        let key = Uuid::new_v4();
        let month_limit = vec![QuotaLimit {
            unit: MeterUnit::Requests,
            window: Window::Month,
            limit: 1,
        }];
        let month_deltas = [(MeterUnit::Requests, Window::Month, 1)];
        store
            .reserve(key, &month_deltas, &month_limit)
            .await
            .expect("holds_expire clause 3: first hold admitted");
        backdate(key, month_age).await;
        store
            .reserve(key, &month_deltas, &month_limit)
            .await
            .expect_err(
                "holds_expire clause 3: an aged hold still counts for a                  Month limit",
            );
    }

    // TTL: past the store's configured hold TTL a hold stops counting
    // even inside its window.
    if let Some(ttl) = ttl {
        let key = Uuid::new_v4();
        store
            .reserve(key, &day_deltas, &day_limit)
            .await
            .expect("holds_expire clause 3: TTL hold admitted");
        let past_ttl = ttl + Duration::from_secs(1);
        let age = chrono::Duration::from_std(past_ttl)
            .expect("holds_expire: ttl + 1s fits a chrono duration");
        backdate(key, age).await;
        store.reserve(key, &day_deltas, &day_limit).await.expect(
            "holds_expire clause 3: a hold past the store TTL stops \
                 counting",
        );
    }
}
