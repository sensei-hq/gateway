//! Shared wiremock scaffolding for the cloud-providers adapter mock tests.
//!
//! Each `tests/*_mock.rs` file is a separate integration-test binary that
//! exercises a different provider adapter (fal, flux, kling, luma, runway,
//! replicate, grok, together, …). They all build the same `RouterConfig`
//! shape and repeat the same handful of "mount an error response, then
//! assert the mapped `GatewayError` variant" patterns. This module factors
//! ONLY that truly-identical scaffolding, which includes the status mapping
//! itself: every adapter maps a refused request the same way, and
//! [`StatusTable`] pins it. Provider-specific wire quirks (submit paths,
//! poll bodies, status field names, the auth header) stay in each
//! `*_mock.rs` file where they belong.
//!
//! Not every helper here is used by every consumer, since each `*_mock.rs`
//! file only needs the subset that matches its adapter's behavior.

#![allow(dead_code)]

use std::collections::HashMap;

use kernel::types::config::RouterConfig;
use kernel::types::error::GatewayError;

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The `timeout_ms` of every fixture router, which an async-job adapter also reads as the
/// longest it waits for a job.
const ROUTER_TIMEOUT_MS: u64 = 5000;

/// `RouterConfig` with a literal `api_key` so `resolve_api_key` returns it
/// directly (no env var involved). This exact shape is the default fixture
/// for every provider mock test.
pub fn router_config(url: &str) -> RouterConfig {
    RouterConfig {
        adapter: None,
        plane: Default::default(),
        url: url.to_string(),
        api_key: Some("test-key".into()),
        bearer_token: None,
        api_key_env: None,
        enabled: true,
        timeout_ms: Some(ROUTER_TIMEOUT_MS),
        headers: HashMap::new(),
    }
}

/// `RouterConfig` with neither a literal key nor an env var configured, so
/// `resolve_api_key` returns `None` and adapters should surface
/// `GatewayError::Authentication` before any HTTP call is made.
pub fn router_config_missing_key(url: &str) -> RouterConfig {
    RouterConfig {
        adapter: None,
        plane: Default::default(),
        url: url.to_string(),
        api_key: None,
        bearer_token: None,
        api_key_env: None,
        enabled: true,
        timeout_ms: Some(ROUTER_TIMEOUT_MS),
        headers: HashMap::new(),
    }
}

/// Mount a single-shot `http_method` + `http_path` mock returning `status`
/// with a plain string body. Covers the many "submit/poll returns a 4xx/5xx"
/// error-mapping tests shared across providers, where the response body's
/// content doesn't matter — only the status code being mapped correctly.
pub async fn mount_status(
    server: &MockServer,
    http_method: &'static str,
    http_path: impl Into<String>,
    status: u16,
    body: &str,
) {
    Mock::given(method(http_method))
        .and(path(http_path))
        .respond_with(ResponseTemplate::new(status).set_body_string(body))
        .mount(server)
        .await;
}

/// Same as [`mount_status`], but with a JSON body — for adapters/tests that
/// specifically exercise a JSON error envelope.
pub async fn mount_status_json(
    server: &MockServer,
    http_method: &'static str,
    http_path: impl Into<String>,
    status: u16,
    body: serde_json::Value,
) {
    Mock::given(method(http_method))
        .and(path(http_path))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(server)
        .await;
}

/// The statuses a [`StatusTable`] walks: a plain bad request, the two that have their own
/// `GatewayError` variant (401, 429), the two the lockout classifier reads off a
/// `ProviderError` (402, 403), and a server fault.
pub const STATUS_TABLE: [u16; 6] = [400, 401, 402, 403, 429, 500];

/// What a mocked 429 puts in `Retry-After`, in seconds.
///
/// Longer than [`ROUTER_TIMEOUT_MS`] on purpose. An async-job adapter waits out a
/// throttled poll when the wait fits in the job's budget and returns the `RateLimit` only
/// when it does not, so a shorter value would turn a poll leg's 429 row into a wait and a
/// second poll.
const RETRY_AFTER_SECS: u64 = 7;
const _: () = assert!(RETRY_AFTER_SECS * 1000 > ROUTER_TIMEOUT_MS);

/// The body a mocked non-success response carries, so a row can check it survives as the
/// error message.
fn status_body(status: u16) -> String {
    format!("the provider answered {status}")
}

/// The response a provider gives for one row of [`STATUS_TABLE`]: `status`, a body naming
/// it, and on a 429 a `Retry-After` header.
pub fn status_response(status: u16) -> ResponseTemplate {
    let response = ResponseTemplate::new(status).set_body_string(status_body(status));
    if status == 429 {
        response.insert_header("retry-after", RETRY_AFTER_SECS.to_string())
    } else {
        response
    }
}

/// Why `err` is not what `adapter` should return for `status`, or `None` when it is. The
/// mapping every HTTP adapter shares: 401 is `Authentication`, 429 is `RateLimit` carrying
/// the `Retry-After`, and every other code is a `ProviderError` carrying the status. The
/// response body is the message wherever the variant has one.
fn status_mismatch(err: &GatewayError, adapter: &str, status: u16) -> Option<String> {
    let body = status_body(status);
    let retry_after_ms = RETRY_AFTER_SECS * 1000;
    let (expected, as_expected) = match status {
        401 => (
            "Authentication keeping the body".to_string(),
            matches!(
                err,
                GatewayError::Authentication { adapter: from, message }
                    if from == adapter && *message == body
            ),
        ),
        429 => (
            format!("RateLimit with retry_after_ms {retry_after_ms}"),
            matches!(
                err,
                GatewayError::RateLimit { adapter: from, retry_after_ms: wait }
                    if from == adapter && *wait == Some(retry_after_ms)
            ),
        ),
        code => (
            format!("ProviderError with status {code} keeping the body"),
            matches!(
                err,
                GatewayError::ProviderError { adapter: from, message, status: carried }
                    if from == adapter && *carried == Some(code) && *message == body
            ),
        ),
    };
    (!as_expected).then(|| format!("expected {expected} from '{adapter}', got {err:?}"))
}

/// One adapter's status table. Every row is checked and the mismatches are reported
/// together by [`StatusTable::finish`], so a failing run shows each status that is mapped
/// wrongly and not only the first.
pub struct StatusTable {
    adapter: &'static str,
    rows: usize,
    mismatches: Vec<String>,
}

impl StatusTable {
    pub fn new(adapter: &'static str) -> Self {
        Self {
            adapter,
            rows: 0,
            mismatches: Vec::new(),
        }
    }

    /// Record what the adapter returned when `leg` (the request that was answered, e.g.
    /// "video poll") got `status`.
    pub fn row<T>(&mut self, leg: &str, status: u16, outcome: Result<T, GatewayError>) {
        self.rows += 1;
        let mismatch = match outcome {
            Ok(_) => Some("expected an error, got Ok".to_string()),
            Err(err) => status_mismatch(&err, self.adapter, status),
        };
        if let Some(mismatch) = mismatch {
            self.mismatches.push(format!("{leg} {status}: {mismatch}"));
        }
    }

    /// Fail the test when any row was mapped wrongly, or when no row was recorded.
    #[track_caller]
    pub fn finish(self) {
        assert!(self.rows > 0, "the table recorded no rows");
        assert!(
            self.mismatches.is_empty(),
            "{} of {} rows are mapped wrongly:\n{}",
            self.mismatches.len(),
            self.rows,
            self.mismatches.join("\n"),
        );
    }
}

/// Which `GatewayError` variant a mapped HTTP status is expected to produce, for the
/// one-status-per-test cases of [`assert_http_error`] / the
/// [`http_error_tests!`](crate::http_error_tests) macro. Every adapter maps the same way
/// (401→Authentication, 429→RateLimit, every other code including 403→`ProviderError`
/// carrying the status); the async-job adapters pin all of it in one [`StatusTable`] per leg.
pub enum ErrKind {
    Auth,
    RateLimit,
    /// `ProviderError` carrying exactly this status (`None` = no status attached).
    Provider(Option<u16>),
    /// `ProviderError` with any/unspecified status.
    ProviderAny,
}

/// Assert `err` matches the expected [`ErrKind`].
#[track_caller]
pub fn assert_err_kind(err: &GatewayError, kind: &ErrKind) {
    match kind {
        ErrKind::Auth => assert_authentication_error(err),
        ErrKind::RateLimit => assert_rate_limit_error(err),
        ErrKind::Provider(status) => assert_provider_error_status(err, *status),
        ErrKind::ProviderAny => assert_is_provider_error(err),
    }
}

/// One mounted error response for [`assert_http_error`]: the `method`+`path` to intercept and
/// the `status`+`body` to return. Groups the four "which error to mock" fields so the harness
/// takes a spec rather than a long positional parameter list.
pub struct HttpErrorCase {
    pub method: &'static str,
    pub path: String,
    pub status: u16,
    pub body: &'static str,
}

/// The shared body of every "mount an error status at one endpoint, call the adapter, assert
/// the mapped `GatewayError`" test: start a server, mount `case` (`status` at `method`+`path`),
/// run `call` against a [`router_config`] pointed at it, and assert the error is `kind`. `call`
/// receives the config and returns the adapter's own result (generic over the Ok type, which
/// is discarded — only the error is checked). Drives the [`http_error_tests!`] macro.
pub async fn assert_http_error<T, F, Fut>(case: HttpErrorCase, kind: ErrKind, call: F)
where
    F: FnOnce(RouterConfig) -> Fut,
    Fut: std::future::Future<Output = Result<T, GatewayError>>,
{
    let server = MockServer::start().await;
    mount_status(&server, case.method, case.path, case.status, case.body).await;
    let err = match call(router_config(&server.uri())).await {
        Ok(_) => panic!("expected a GatewayError, got Ok"),
        Err(e) => e,
    };
    assert_err_kind(&err, &kind);
}

/// Generate the standard per-status HTTP-error-mapping tests for a provider adapter from one
/// spec, instead of hand-writing four near-identical `#[tokio::test]`s per provider. Each case
/// keeps its own provider-prefixed function name (e.g. `flux_submit_401_maps_to_authentication`)
/// so a failure still names the provider, and the status→variant mapping is explicit per case
/// (the genuine per-provider difference). `call` is a closure `|RouterConfig| -> impl Future`
/// that builds the adapter + request and invokes the capability under test.
///
/// ```ignore
/// http_error_tests! {
///     call: |cfg| async move { FluxAdapter::new().unwrap().generate_image(&cfg, &image_request()).await },
///     method: "POST",
///     path: format!("/{DEFAULT_MODEL}"),
///     cases: {
///         flux_submit_401_maps_to_authentication => (401, "invalid api key", common::ErrKind::Auth),
///         flux_submit_500_maps_to_provider_error => (500, "boom", common::ErrKind::Provider(Some(500))),
///     }
/// }
/// ```
#[macro_export]
macro_rules! http_error_tests {
    (
        call: $call:expr,
        method: $method:literal,
        path: $path:expr,
        cases: { $( $name:ident => ($status:literal, $body:literal, $kind:expr) ),+ $(,)? }
    ) => {
        $(
            #[tokio::test]
            async fn $name() {
                common::assert_http_error(
                    common::HttpErrorCase {
                        method: $method,
                        path: ($path).into(),
                        status: $status,
                        body: $body,
                    },
                    $kind,
                    $call,
                )
                .await;
            }
        )+
    };
}

/// Assert `err` is `GatewayError::Authentication`.
#[track_caller]
pub fn assert_authentication_error(err: &GatewayError) {
    assert!(
        matches!(err, GatewayError::Authentication { .. }),
        "expected Authentication error, got: {err:?}",
    );
}

/// Assert `err` is `GatewayError::RateLimit`.
#[track_caller]
pub fn assert_rate_limit_error(err: &GatewayError) {
    assert!(
        matches!(err, GatewayError::RateLimit { .. }),
        "expected RateLimit error, got: {err:?}",
    );
}

/// Assert `err` is `GatewayError::ProviderError` (status unconstrained).
#[track_caller]
pub fn assert_is_provider_error(err: &GatewayError) {
    assert!(
        matches!(err, GatewayError::ProviderError { .. }),
        "expected ProviderError, got: {err:?}",
    );
}

/// Assert `err` is `GatewayError::ProviderError` carrying exactly `status`
/// (pass `None` for the poll-phase branches that don't attach one).
#[track_caller]
pub fn assert_provider_error_status(err: &GatewayError, status: Option<u16>) {
    match err {
        GatewayError::ProviderError { status: s, .. } => {
            assert_eq!(*s, status, "unexpected ProviderError status, got: {err:?}");
        }
        other => panic!("expected ProviderError, got: {other:?}"),
    }
}

/// RAII guard that sets an env var for the life of the guard and removes it
/// on drop — even if the test panics partway through. Replaces the
/// hand-paired `unsafe { std::env::set_var(..) }` / `unsafe {
/// std::env::remove_var(..) }` bookends that adapter tests use to exercise
/// the `api_key_env` resolution path without leaking test env vars into
/// other tests.
pub struct EnvVarGuard {
    key: &'static str,
}

impl EnvVarGuard {
    /// Set `key=value` for the current process, returning a guard that
    /// removes it again on drop.
    pub fn set(key: &'static str, value: &str) -> Self {
        // SAFETY: test-only; the mock tests that use this run single env
        // vars that are unique per test (`__TEST_*_KEY_*__`), so concurrent
        // mutation of the *same* key from other threads isn't a concern.
        unsafe {
            std::env::set_var(key, value);
        }
        Self { key }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        // SAFETY: see `set` above.
        unsafe {
            std::env::remove_var(self.key);
        }
    }
}

/// Spawn a single-connection raw-TCP `text/event-stream` server for the
/// streaming-timeout regression tests (gh#194): wiremock can only delay
/// a whole canned body (its `set_delay` delays before the response, not
/// between SSE chunks), so these drive a stream the client must outlive
/// a total timeout on — or stall inside an idle bound.
///
/// Writes the HTTP headers, then each `part` as one chunked-transfer
/// chunk after sleeping that part's `delay` (the first part's delay is
/// typically zero, i.e. the time-to-first-byte). When `terminate` is
/// true the terminating zero chunk is sent and the connection closes.
/// When false the connection then stays open without the terminating
/// chunk or further bytes, so an idle-bound wrapper fires.
///
/// Returns the server origin (`http://127.0.0.1:PORT`) for `RouterConfig.url`.
pub async fn spawn_sse_server(
    parts: Vec<(std::time::Duration, String)>,
    terminate: bool,
) -> String {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind sse mock server");
    let addr = listener.local_addr().expect("sse mock server addr");
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        // Drain the request first: closing a socket with unread received
        // data sends a RST, which the client's body stream would surface
        // as a decode error instead of a clean end-of-stream.
        read_request(&mut socket).await;
        let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        if socket.write_all(headers.as_bytes()).await.is_err() {
            return;
        }
        for (delay, part) in &parts {
            if !delay.is_zero() {
                tokio::time::sleep(*delay).await;
            }
            let chunk = format!("{:x}\r\n{}\r\n", part.len(), part);
            if socket.write_all(chunk.as_bytes()).await.is_err() {
                return;
            }
        }
        if terminate {
            let _ = socket.write_all(b"0\r\n\r\n").await;
            return;
        }
        // Stall: hold the connection open without the terminating chunk
        // or further bytes, so an idle-bound wrapper times out.
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    });
    format!("http://{addr}")
}

/// Read and discard one HTTP request (headers + `Content-Length` body) off
/// `socket`. Best-effort: any failure just returns, since an unread socket
/// only matters if the socket is closed while it still matters.
async fn read_request(socket: &mut tokio::net::TcpStream) {
    use tokio::io::AsyncReadExt;

    let mut buf = Vec::new();
    let mut scratch = [0u8; 4096];
    loop {
        let n = match socket.read(&mut scratch).await {
            Ok(0) => return,
            Ok(n) => n,
            Err(_) => return,
        };
        buf.extend_from_slice(&scratch[..n]);
        if let Some(header_end) = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|pos| pos + 4)
        {
            let content_length = buf[..header_end]
                .windows(15)
                .position(|w| w.eq_ignore_ascii_case(b"\r\ncontent-length:"))
                .map(|pos| {
                    let rest = &buf[pos + 15..header_end];
                    let end = rest
                        .iter()
                        .position(|b| !b.is_ascii_digit())
                        .unwrap_or(rest.len());
                    std::str::from_utf8(&rest[..end])
                        .ok()
                        .and_then(|s| s.trim().parse::<usize>().ok())
                        .unwrap_or(0)
                })
                .unwrap_or(0);
            if buf.len() >= header_end + content_length {
                return;
            }
        }
    }
}
