//! Integration tests for the Luma AI Dream Machine video-generation adapter
//! using wiremock.
//!
//! Luma is an async job adapter: `generate_video()` first POSTs a submit request
//! to `{base}/generations` (explicit model `ray-2`, gh#207) authenticated with a bearer
//! `Authorization: Bearer <key>` header, then polls
//! `GET {base}/generations/{id}` until the returned `state` is `"completed"`.
//! Because `JobConfig::default()` uses a 3-second poll interval and
//! `poll_until_complete` only sleeps when a poll returns "still processing"
//! (`state` neither `completed` nor `failed`), every mocked poll endpoint here
//! returns a terminal `completed`/`failed` state on its FIRST response so the
//! tests stay sub-second.
//!
//! A non-success HTTP status on the submit or the poll is mapped like every
//! other adapter's: 401 is `Authentication`, 429 is `RateLimit`, and any other
//! code is a `ProviderError` carrying the status. A generation that ends
//! `"failed"` is not an HTTP failure.

use kernel::types::io::VideoRequest;

use cloud_providers::luma::LumaAdapter;
use kernel::adapters::capability::VideoModel;

use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

mod common;
use common::{STATUS_TABLE, StatusTable, assert_is_provider_error, router_config, status_response};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const SAMPLE_URL: &str = "https://storage.lumalabs.ai/dream-machine/video1.mp4";

fn video_request() -> VideoRequest {
    VideoRequest {
        model: Some("ray-2".into()),
        prompt: "A timelapse of a city skyline at dusk".to_string(),
        duration_secs: Some(5),
        resolution: Some("1080p".to_string()),
    }
}

// ---------------------------------------------------------------------------
// Happy path
// ---------------------------------------------------------------------------

#[tokio::test]
async fn luma_generate_video_happy_path() {
    let server = MockServer::start().await;

    // 1. Submit generation -> returns an id + a non-terminal state.
    Mock::given(method("POST"))
        .and(path("/generations"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "gen-abc-123",
            "state": "queued"
        })))
        .mount(&server)
        .await;

    // 2. Poll -> returns a terminal "completed" state with the asset on the
    //    FIRST call so no 3s poll sleep is incurred.
    Mock::given(method("GET"))
        .and(path("/generations/gen-abc-123"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "gen-abc-123",
            "state": "completed",
            "assets": {"video": SAMPLE_URL},
            "failure_reason": null
        })))
        .mount(&server)
        .await;

    let adapter = LumaAdapter::new().unwrap();
    let config = router_config(&server.uri());
    let request = video_request();

    let response = adapter.generate_video(&config, &request).await.unwrap();

    let videos = response.videos;
    assert_eq!(videos.len(), 1);
    assert_eq!(videos[0].url.as_deref(), Some(SAMPLE_URL));
    // duration_secs on the request was 5 -> surfaced as 5.0 on the result.
    assert!((videos[0].duration_secs.unwrap() - 5.0).abs() < f32::EPSILON);
}

// ---------------------------------------------------------------------------
// HTTP status mapping, submit and poll.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn luma_submit_maps_status_like_every_other_adapter() {
    let mut table = StatusTable::new("luma");
    for status in STATUS_TABLE {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/generations"))
            .respond_with(status_response(status))
            .mount(&server)
            .await;

        table.row(
            "submit",
            status,
            LumaAdapter::new()
                .unwrap()
                .generate_video(&router_config(&server.uri()), &video_request())
                .await,
        );
    }
    table.finish();
}

#[tokio::test]
async fn luma_poll_maps_status_like_submit() {
    let mut table = StatusTable::new("luma");
    for status in STATUS_TABLE {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/generations"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "gen-poll-1",
                "state": "queued"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/generations/gen-poll-1"))
            .respond_with(status_response(status))
            .mount(&server)
            .await;

        table.row(
            "poll",
            status,
            LumaAdapter::new()
                .unwrap()
                .generate_video(&router_config(&server.uri()), &video_request())
                .await,
        );
    }
    table.finish();
}

// ---------------------------------------------------------------------------
// Submit response body that fails to parse -> ProviderError
// ---------------------------------------------------------------------------

#[tokio::test]
async fn luma_submit_unparseable_body_maps_to_provider_error() {
    let server = MockServer::start().await;

    // 200 OK but the body is not a valid LumaGenerationResponse.
    Mock::given(method("POST"))
        .and(path("/generations"))
        .respond_with(ResponseTemplate::new(200).set_body_string("not json at all"))
        .mount(&server)
        .await;

    let adapter = LumaAdapter::new().unwrap();
    let config = router_config(&server.uri());
    let request = video_request();

    let err = adapter.generate_video(&config, &request).await.unwrap_err();
    assert_is_provider_error(&err);
}

// ---------------------------------------------------------------------------
// Poll failure state
// ---------------------------------------------------------------------------

#[tokio::test]
async fn luma_poll_failed_state_maps_to_provider_error() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/generations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "gen-fail-1",
            "state": "queued"
        })))
        .mount(&server)
        .await;

    // First (and only) poll returns a terminal "failed" state carrying a
    // failure_reason, which is surfaced as the ProviderError message.
    Mock::given(method("GET"))
        .and(path("/generations/gen-fail-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "gen-fail-1",
            "state": "failed",
            "assets": null,
            "failure_reason": "content policy violation"
        })))
        .mount(&server)
        .await;

    let adapter = LumaAdapter::new().unwrap();
    let config = router_config(&server.uri());
    let request = video_request();

    let err = adapter.generate_video(&config, &request).await.unwrap_err();
    assert_is_provider_error(&err);
}

// ---------------------------------------------------------------------------
// Completed but no video asset -> a result with a None url
// ---------------------------------------------------------------------------

#[tokio::test]
async fn luma_generate_video_completed_without_assets_returns_none_url() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/generations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "gen-no-asset",
            "state": "queued"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/generations/gen-no-asset"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "gen-no-asset",
            "state": "completed",
            "assets": null,
            "failure_reason": null
        })))
        .mount(&server)
        .await;

    let adapter = LumaAdapter::new().unwrap();
    let config = router_config(&server.uri());
    let request = video_request();

    let response = adapter.generate_video(&config, &request).await.unwrap();
    let videos = response.videos;
    assert_eq!(videos.len(), 1);
    assert!(
        videos[0].url.is_none(),
        "expected no url when assets are absent, got: {:?}",
        videos[0].url,
    );
}
