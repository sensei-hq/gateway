//! Integration tests for the Runway ML video-generation adapter using wiremock.
//!
//! Runway is an async job adapter: `generate_video()` first POSTs a submit
//! request to `{base}/tasks` (explicit model `gen-4`, gh#207) authenticated with a bearer
//! token, then polls `GET {base}/tasks/{id}` until the returned `status` is
//! `"SUCCEEDED"`. Because `JobConfig::default()` uses a 3-second poll interval
//! and `poll_until_complete` only sleeps when a poll returns "still processing"
//! (`PENDING`/`RUNNING`), every mocked poll endpoint here returns a terminal
//! status on its FIRST response so the tests stay sub-second.
//!
//! A non-success HTTP status on the submit or the poll is mapped like every
//! other adapter's: 401 is `Authentication`, 429 is `RateLimit`, and any other
//! code is a `ProviderError` carrying the status. A task that ends `"FAILED"`
//! and a poll body that cannot be parsed are not HTTP failures and carry no
//! status.

use kernel::types::io::VideoRequest;

use cloud_providers::runway::RunwayAdapter;
use kernel::adapters::capability::VideoModel;

use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

mod common;
use common::{
    STATUS_TABLE, StatusTable, assert_provider_error_status, router_config, status_response,
};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const SAMPLE_URL: &str = "https://cdn.runwayml.com/output/generated-video.mp4";
const TASK_ID: &str = "task-abc-123";

fn video_request() -> VideoRequest {
    VideoRequest {
        model: Some("gen-4".into()),
        prompt: "A timelapse of a blooming flower".to_string(),
        duration_secs: Some(5),
        resolution: Some("1080p".to_string()),
    }
}

/// Mount the submit endpoint returning a task id.
async fn mount_submit(server: &MockServer, task_id: &str) {
    Mock::given(method("POST"))
        .and(path("/tasks"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "id": task_id })),
        )
        .mount(server)
        .await;
}

/// Submit succeeds, then the poll endpoint answers 200 with `poll`; assert the adapter maps
/// it to a ProviderError with status `None` (the HTTP exchange succeeded, the job or its body
/// did not). The only axis that varies is that poll response — a terminal `"FAILED"` status
/// or an unparseable body.
async fn assert_poll_error(task_id: &str, poll: ResponseTemplate) {
    let server = MockServer::start().await;
    mount_submit(&server, task_id).await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{task_id}")))
        .respond_with(poll)
        .mount(&server)
        .await;

    let err = RunwayAdapter::new()
        .unwrap()
        .generate_video(&router_config(&server.uri()), &video_request())
        .await
        .unwrap_err();
    assert_provider_error_status(&err, None);
}

// ---------------------------------------------------------------------------
// Happy path
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runway_generate_video_happy_path() {
    let server = MockServer::start().await;

    // 1. Submit task -> returns an id.
    mount_submit(&server, TASK_ID).await;

    // 2. Poll -> returns a terminal "SUCCEEDED" status on the FIRST call.
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}")))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "SUCCEEDED",
            "output": [SAMPLE_URL, "https://cdn.runwayml.com/output/second.mp4"],
            "failure": null
        })))
        .mount(&server)
        .await;

    let adapter = RunwayAdapter::new().unwrap();
    let config = router_config(&server.uri());
    let request = video_request();

    let response = adapter.generate_video(&config, &request).await.unwrap();

    let videos = response.videos;
    assert_eq!(videos.len(), 1);
    assert_eq!(videos[0].url.as_deref(), Some(SAMPLE_URL));
    // duration_secs (5u32) is carried through as an f32.
    assert!((videos[0].duration_secs.unwrap() - 5.0).abs() < f32::EPSILON);
}

// ---------------------------------------------------------------------------
// HTTP status mapping, submit and poll.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runway_submit_maps_status_like_every_other_adapter() {
    let mut table = StatusTable::new("runway");
    for status in STATUS_TABLE {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/tasks"))
            .respond_with(status_response(status))
            .mount(&server)
            .await;

        table.row(
            "submit",
            status,
            RunwayAdapter::new()
                .unwrap()
                .generate_video(&router_config(&server.uri()), &video_request())
                .await,
        );
    }
    table.finish();
}

#[tokio::test]
async fn runway_poll_maps_status_like_submit() {
    let mut table = StatusTable::new("runway");
    for status in STATUS_TABLE {
        let server = MockServer::start().await;
        mount_submit(&server, TASK_ID).await;
        Mock::given(method("GET"))
            .and(path(format!("/tasks/{TASK_ID}")))
            .respond_with(status_response(status))
            .mount(&server)
            .await;

        table.row(
            "poll",
            status,
            RunwayAdapter::new()
                .unwrap()
                .generate_video(&router_config(&server.uri()), &video_request())
                .await,
        );
    }
    table.finish();
}

#[tokio::test]
async fn runway_submit_unparseable_body_maps_to_provider_error() {
    let server = MockServer::start().await;

    // Submit succeeds (200) but the body is not a valid RunwayTaskResponse,
    // exercising the JSON-parse error branch on the submit path.
    Mock::given(method("POST"))
        .and(path("/tasks"))
        .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
        .mount(&server)
        .await;

    let adapter = RunwayAdapter::new().unwrap();
    let config = router_config(&server.uri());
    let request = video_request();

    let err = adapter.generate_video(&config, &request).await.unwrap_err();
    assert_provider_error_status(&err, Some(200));
}

// ---------------------------------------------------------------------------
// Poll-phase failures
// ---------------------------------------------------------------------------

/// A terminal `"FAILED"` poll status with a failure message -> ProviderError.
#[tokio::test]
async fn runway_poll_failed_status_maps_to_provider_error() {
    assert_poll_error(
        "task-fail-1",
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "FAILED",
            "output": null,
            "failure": "content policy violation"
        })),
    )
    .await;
}

/// Poll returns 200 but an un-parseable status body.
#[tokio::test]
async fn runway_poll_unparseable_body_maps_to_provider_error() {
    assert_poll_error(
        "task-fail-3",
        ResponseTemplate::new(200).set_body_string("still not json"),
    )
    .await;
}

// ---------------------------------------------------------------------------
// Happy path with no output URL — extraction yields None.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runway_succeeded_without_output_yields_none_url() {
    let server = MockServer::start().await;

    mount_submit(&server, "task-empty").await;

    // Terminal SUCCEEDED but with an empty output list -> url is None.
    Mock::given(method("GET"))
        .and(path("/tasks/task-empty"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "SUCCEEDED",
            "output": [],
            "failure": null
        })))
        .mount(&server)
        .await;

    let adapter = RunwayAdapter::new().unwrap();
    let config = router_config(&server.uri());
    let request = video_request();

    let response = adapter.generate_video(&config, &request).await.unwrap();
    let videos = response.videos;
    assert_eq!(videos.len(), 1);
    assert!(videos[0].url.is_none());
}
