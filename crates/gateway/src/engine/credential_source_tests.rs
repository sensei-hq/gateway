//! Whose credential an attempt presented, as the engine records it (gh#240 S2):
//! on every [`Attempt`] of a unary call, on the trace stored for it, and on the
//! ledger row of a unary or a streamed call.
//!
//! A streamed call builds no `Attempt` and stores no trace, so its ledger row
//! is the only place its source can be read.
//!
//! The doubles and builders come from `super::tests`; see `reservation_tests.rs`.

use super::tests::{
    FakeStreamer, RecordingStore, ab_chain_config, ab_gateway, chat_request, collect_stream,
    register_chat_err, register_stream_err, register_stream_mid_err,
};
use super::*;
use crate::types::config::FallbackTrigger;
use crate::types::credential::CredentialSource::{self, Caller, Operator};
use crate::types::trace::Attempt;

/// The first router of the chain, and the second.
const A: &str = "A";
const B: &str = "B";

/// The key a caller sends with a request.
fn caller_key() -> String {
    format!("sk-{}", "caller-fedcba9876543210")
}

/// A gateway over the chain `[A, B]` that falls over on a provider error and
/// writes its rows and traces to `store`.
fn gateway(store: &Arc<RecordingStore>) -> Gateway {
    ab_gateway(ab_chain_config(vec![FallbackTrigger::ProviderError])).with_store(store.clone())
}

/// A chat request with no credential: every attempt runs on the router's own.
fn on_the_operators_keys() -> InferenceRequest {
    chat_request()
}

/// A chat request carrying the caller's key for `router` and for no other.
fn with_a_key_for(router: &str) -> InferenceRequest {
    let mut request = chat_request();
    request.credentials.insert(router.to_string(), caller_key());
    request
}

fn upstream_fell_over(router: &'static str) -> GatewayError {
    GatewayError::ProviderError {
        adapter: router.to_string(),
        message: "upstream fell over".to_string(),
        status: Some(500),
    }
}

/// `router` serves a unary call and a stream.
async fn serves(gw: &Gateway, router: &str) {
    gw.adapters
        .register_chat(Arc::new(FakeStreamer {
            id: router.to_string(),
        }))
        .await;
}

/// `router` answers a unary call with a 500.
async fn fails(gw: &Gateway, router: &'static str) {
    register_chat_err(gw, router, move || upstream_fell_over(router)).await;
}

/// `router` answers with a 500 before a stream's first chunk.
async fn fails_to_open_a_stream(gw: &Gateway, router: &'static str) {
    register_stream_err(gw, router, move || upstream_fell_over(router)).await;
}

/// `router` sends one chunk of a stream and then a 500.
async fn dies_mid_stream(gw: &Gateway, router: &'static str) {
    register_stream_mid_err(gw, router, move || upstream_fell_over(router)).await;
}

/// The source each attempt recorded, in the order the walk made them.
fn sources(attempts: &[Attempt]) -> Vec<Option<CredentialSource>> {
    attempts.iter().map(|a| a.credential_source).collect()
}

/// The attempts of the one trace `store` holds.
fn stored_attempts(store: &RecordingStore) -> Vec<Attempt> {
    let traces = store.traces();
    assert_eq!(traces.len(), 1, "one call, one trace");
    traces[0].trace.attempts.clone()
}

/// The one ledger row `store` holds for `router`.
fn the_row_for(store: &RecordingStore, router: &str) -> InferenceCall {
    let rows = store.calls_for(router);
    assert_eq!(rows.len(), 1, "one row for router {router}");
    rows[0].clone()
}

#[tokio::test]
async fn a_served_attempt_names_the_caller_credential_it_presented() {
    let store = Arc::new(RecordingStore::default());
    let gw = gateway(&store);
    serves(&gw, A).await;

    let response = gw
        .execute(&with_a_key_for(A))
        .await
        .expect("A serves the call");

    assert_eq!(
        sources(&response.attempts),
        [Some(Caller)],
        "the response says the attempt presented the caller's credential"
    );
    assert_eq!(
        sources(&stored_attempts(&store)),
        [Some(Caller)],
        "and so does the trace stored for the call"
    );
}

#[tokio::test]
async fn an_attempt_on_the_routers_own_key_is_attributed_to_the_operator() {
    // No credential at all, and a credential for a router the walk never reaches.
    for request in [on_the_operators_keys(), with_a_key_for(B)] {
        let store = Arc::new(RecordingStore::default());
        let gw = gateway(&store);
        serves(&gw, A).await;

        let response = gw.execute(&request).await.expect("A serves the call");

        assert_eq!(
            sources(&response.attempts),
            [Some(Operator)],
            "an attempt with no credential for its router ran on the router's own"
        );
        assert_eq!(sources(&stored_attempts(&store)), [Some(Operator)]);
    }
}

#[tokio::test]
async fn a_fallback_from_a_caller_key_to_an_operator_key_is_visible_per_attempt() {
    // The caller's key is for the router that fails, then for the one that serves.
    for (request, walked) in [
        (with_a_key_for(A), [Some(Caller), Some(Operator)]),
        (with_a_key_for(B), [Some(Operator), Some(Caller)]),
    ] {
        let store = Arc::new(RecordingStore::default());
        let gw = gateway(&store);
        fails(&gw, A).await;
        serves(&gw, B).await;

        let response = gw.execute(&request).await.expect("B serves the call");

        assert_eq!(
            sources(&response.attempts),
            walked,
            "each attempt names the credential it presented, not the request's"
        );
        assert_eq!(sources(&stored_attempts(&store)), walked);
    }
}

#[tokio::test]
async fn an_attempt_that_finds_no_adapter_is_attributed_like_any_other() {
    // Unary: nothing is registered for A, so its attempt fails and B serves.
    let store = Arc::new(RecordingStore::default());
    let gw = gateway(&store);
    serves(&gw, B).await;
    let response = gw
        .execute(&with_a_key_for(A))
        .await
        .expect("B serves the call");
    assert_eq!(
        sources(&response.attempts),
        [Some(Caller), Some(Operator)],
        "the attempt that found no adapter names what it was to present"
    );

    // Unary and stream, nothing registered at all: the failed row is B's.
    for (request, last) in [
        (with_a_key_for(B), Caller),
        (with_a_key_for(A), Operator),
        (on_the_operators_keys(), Operator),
    ] {
        let store = Arc::new(RecordingStore::default());
        let gw = gateway(&store);
        gw.execute(&request)
            .await
            .expect_err("no router has an adapter");
        assert_eq!(
            the_row_for(&store, B).credential_source,
            Some(last),
            "the unary failed row carries its last attempt's source"
        );

        let store = Arc::new(RecordingStore::default());
        let gw = gateway(&store);
        collect_stream(&gw, &request).await;
        assert_eq!(
            the_row_for(&store, B).credential_source,
            Some(last),
            "the streamed failed row says what the unary one does"
        );
    }
}

#[tokio::test]
async fn the_ledger_row_records_which_credential_served() {
    // Served by the first router.
    for (request, served_on) in [
        (with_a_key_for(A), Caller),
        (on_the_operators_keys(), Operator),
    ] {
        let store = Arc::new(RecordingStore::default());
        let gw = gateway(&store);
        serves(&gw, A).await;

        gw.execute(&request).await.expect("A serves the call");

        let row = the_row_for(&store, A);
        assert_eq!(row.status, CallStatus::Success);
        assert_eq!(row.credential_source, Some(served_on));
    }

    // Served after a fallback: the row is the serving attempt's, not the first's.
    for (request, served_on) in [(with_a_key_for(A), Operator), (with_a_key_for(B), Caller)] {
        let store = Arc::new(RecordingStore::default());
        let gw = gateway(&store);
        fails(&gw, A).await;
        serves(&gw, B).await;

        gw.execute(&request).await.expect("B serves the call");

        let row = the_row_for(&store, B);
        assert_eq!(row.status, CallStatus::Success);
        assert_eq!(
            row.credential_source,
            Some(served_on),
            "the row names the credential of the attempt that served"
        );
    }

    // Nothing served: the failed row is the last attempt's.
    for (request, last) in [(with_a_key_for(A), Operator), (with_a_key_for(B), Caller)] {
        let store = Arc::new(RecordingStore::default());
        let gw = gateway(&store);
        fails(&gw, A).await;
        fails(&gw, B).await;

        gw.execute(&request).await.expect_err("both routers fail");

        let row = the_row_for(&store, B);
        assert_eq!(row.status, CallStatus::Failed);
        assert_eq!(
            row.credential_source,
            Some(last),
            "a failed row names the credential of the last attempt"
        );
    }
}

#[tokio::test]
async fn a_streamed_ledger_row_records_which_credential_served() {
    // Served.
    for (request, served_on) in [
        (with_a_key_for(A), Caller),
        (on_the_operators_keys(), Operator),
    ] {
        let store = Arc::new(RecordingStore::default());
        let gw = gateway(&store);
        serves(&gw, A).await;

        let events = collect_stream(&gw, &request).await;

        assert!(
            matches!(events.last(), Some(StreamEvent::Done { .. })),
            "the stream is served: {events:?}"
        );
        let row = the_row_for(&store, A);
        assert_eq!(row.status, CallStatus::Success);
        assert_eq!(row.credential_source, Some(served_on));
    }

    // Served after a fallback: the row is the serving attempt's.
    for (request, served_on) in [(with_a_key_for(A), Operator), (with_a_key_for(B), Caller)] {
        let store = Arc::new(RecordingStore::default());
        let gw = gateway(&store);
        fails_to_open_a_stream(&gw, A).await;
        serves(&gw, B).await;

        let events = collect_stream(&gw, &request).await;

        assert!(
            matches!(events.last(), Some(StreamEvent::Done { .. })),
            "B serves the stream: {events:?}"
        );
        assert_eq!(
            the_row_for(&store, B).credential_source,
            Some(served_on),
            "the row names the credential of the attempt that served"
        );
    }

    // Failed after the first chunk.
    for (request, presented) in [
        (with_a_key_for(A), Caller),
        (on_the_operators_keys(), Operator),
    ] {
        let store = Arc::new(RecordingStore::default());
        let gw = gateway(&store);
        dies_mid_stream(&gw, A).await;

        let events = collect_stream(&gw, &request).await;

        assert!(
            matches!(events.last(), Some(StreamEvent::Error { .. })),
            "the stream dies after its first chunk: {events:?}"
        );
        let row = the_row_for(&store, A);
        assert_eq!(row.status, CallStatus::Failed);
        assert_eq!(row.credential_source, Some(presented));
    }

    // No candidate opened a stream: the failed row is the last attempt's.
    for (request, last) in [(with_a_key_for(A), Operator), (with_a_key_for(B), Caller)] {
        let store = Arc::new(RecordingStore::default());
        let gw = gateway(&store);
        fails_to_open_a_stream(&gw, A).await;
        fails_to_open_a_stream(&gw, B).await;

        let events = collect_stream(&gw, &request).await;

        assert!(
            matches!(events.last(), Some(StreamEvent::Error { .. })),
            "no router opens a stream: {events:?}"
        );
        let row = the_row_for(&store, B);
        assert_eq!(row.status, CallStatus::Failed);
        assert_eq!(
            row.credential_source,
            Some(last),
            "a failed row names the credential of the last attempt"
        );
    }
}
