//! Integration tests for the fal.ai adapter's typed capability methods
//! (`generate_video()` / `generate_image()`) using wiremock.
//!
//! These tests spin up an in-process HTTP mock server and verify that
//! `FalAdapter` correctly serialises requests, drives the submit ->
//! poll -> fetch-result async-job flow, and maps error conditions to
//! the exact `GatewayError` variants the adapter produces.
//!
//! Important behavioural notes derived from `src/adapters/fal.rs`:
//!   * fal uses `Authorization: Key {api_key}` (NOT Bearer / x-api-key).
//!   * A non-success HTTP status on any of the three legs (submit,
//!     status poll, result fetch) is mapped like every other adapter's:
//!     401 is `Authentication`, 429 is `RateLimit`, and any other code is
//!     a `ProviderError` carrying the status.
//!   * A 429 on the status poll or the result fetch is waited out when
//!     the wait fits in the job's budget (`timeout_ms`), and returned
//!     only when it does not: the job was accepted and is billed.
//!   * The poll endpoint must return a terminal status
//!     ("COMPLETED"/"FAILED") on the FIRST response, because
//!     `JobConfig::default()` uses a 3-second poll interval and a
//!     non-terminal first poll would sleep 3s before the second call.

use kernel::types::error::GatewayError;
use kernel::types::io::{ImageRequest, VideoRequest};

use cloud_providers::fal::FalAdapter;
use kernel::adapters::capability::{ImageModel, Model, VideoModel};

use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

mod common;
use common::{
    STATUS_TABLE, StatusTable, router_config, router_config_missing_key, status_response,
};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn video_request(model: Option<&str>) -> VideoRequest {
    VideoRequest {
        model: model.map(|m| m.to_string()),
        prompt: "A cat playing piano".to_string(),
        duration_secs: Some(5),
        resolution: None,
    }
}

fn image_request(model: Option<&str>) -> ImageRequest {
    ImageRequest {
        model: model.map(|m| m.to_string()),
        prompt: "A sunset over mountains".to_string(),
        size: None,
        quality: None,
        style: None,
        n: 1,
    }
}

const VIDEO_MODEL: &str = "fal-ai/veo3";
const IMAGE_MODEL: &str = "fal-ai/flux-pro/v1.1";

/// Which of fal's three requests answers with the status under test. The legs before it
/// succeed, so the adapter reaches it.
#[derive(Clone, Copy)]
enum Leg {
    Submit,
    Poll,
    Result,
}

impl Leg {
    fn name(self) -> &'static str {
        match self {
            Leg::Submit => "submit",
            Leg::Poll => "poll",
            Leg::Result => "result",
        }
    }
}

/// A server whose `leg` answers `status` for `model`, with every earlier leg succeeding.
async fn server_failing_at(leg: Leg, model: &str, status: u16) -> MockServer {
    const REQUEST_ID: &str = "req-status-1";
    let server = MockServer::start().await;

    let submit = match leg {
        Leg::Submit => status_response(status),
        Leg::Poll | Leg::Result => {
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"request_id": REQUEST_ID}))
        }
    };
    Mock::given(method("POST"))
        .and(path(format!("/{model}")))
        .respond_with(submit)
        .mount(&server)
        .await;

    let poll = match leg {
        Leg::Poll => status_response(status),
        Leg::Submit | Leg::Result => {
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "COMPLETED"}))
        }
    };
    Mock::given(method("GET"))
        .and(path(format!("/requests/{REQUEST_ID}/status")))
        .respond_with(poll)
        .mount(&server)
        .await;

    // Only reached when the submit and the poll both succeeded, which is `Leg::Result`.
    Mock::given(method("GET"))
        .and(path(format!("/requests/{REQUEST_ID}")))
        .respond_with(status_response(status))
        .mount(&server)
        .await;

    server
}

/// Walk [`STATUS_TABLE`] with `leg` answering each status, for both capabilities.
async fn assert_leg_maps_status(leg: Leg) {
    let mut table = StatusTable::new("fal");
    for status in STATUS_TABLE {
        let server = server_failing_at(leg, VIDEO_MODEL, status).await;
        let config = router_config(&server.uri());
        table.row(
            &format!("video {}", leg.name()),
            status,
            FalAdapter::from_config(&config)
                .unwrap()
                .generate_video(&config, &video_request(Some(VIDEO_MODEL)))
                .await,
        );

        let server = server_failing_at(leg, IMAGE_MODEL, status).await;
        let config = router_config(&server.uri());
        table.row(
            &format!("image {}", leg.name()),
            status,
            FalAdapter::from_config(&config)
                .unwrap()
                .generate_image(&config, &image_request(Some(IMAGE_MODEL)))
                .await,
        );
    }
    table.finish();
}

// ---------------------------------------------------------------------------
// Video happy path — explicit model (fal-ai/veo3, gh#207)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fal_video_generate_happy_path() {
    let server = MockServer::start().await;

    // 1. Submit -> queue response with request_id.
    Mock::given(method("POST"))
        .and(path("/fal-ai/veo3"))
        .and(header("authorization", "Key test-key"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"request_id": "req-video-1"})),
        )
        .mount(&server)
        .await;

    // 2. Poll status -> COMPLETED on the FIRST response (sub-second).
    Mock::given(method("GET"))
        .and(path("/requests/req-video-1/status"))
        .and(header("authorization", "Key test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "COMPLETED"
        })))
        .mount(&server)
        .await;

    // 3. Fetch result -> video url.
    Mock::given(method("GET"))
        .and(path("/requests/req-video-1"))
        .and(header("authorization", "Key test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "video": {"url": "https://fal.media/video1.mp4"}
        })))
        .mount(&server)
        .await;

    let adapter = FalAdapter::from_config(&router_config(&server.uri())).unwrap();
    let config = router_config(&server.uri());
    let request = video_request(Some("fal-ai/veo3"));

    let response = adapter.generate_video(&config, &request).await.unwrap();
    let videos = response.videos;
    assert_eq!(videos.len(), 1);
    assert_eq!(
        videos[0].url.as_deref(),
        Some("https://fal.media/video1.mp4"),
    );
    assert_eq!(videos[0].duration_secs, Some(5.0));
}

// ---------------------------------------------------------------------------
// Image happy path — explicit model (fal-ai/flux-pro/v1.1, gh#207)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fal_image_generate_happy_path() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/fal-ai/flux-pro/v1.1"))
        .and(header("authorization", "Key test-key"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"request_id": "req-image-1"})),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/requests/req-image-1/status"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "COMPLETED"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/requests/req-image-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "images": [{"url": "https://fal.media/image1.png"}]
        })))
        .mount(&server)
        .await;

    let adapter = FalAdapter::from_config(&router_config(&server.uri())).unwrap();
    let config = router_config(&server.uri());
    let request = image_request(Some("fal-ai/flux-pro/v1.1"));

    let response = adapter.generate_image(&config, &request).await.unwrap();
    let images = response.images;
    assert_eq!(images.len(), 1);
    assert_eq!(
        images[0].url.as_deref(),
        Some("https://fal.media/image1.png"),
    );
    assert!(images[0].b64_json.is_none());
}

// ---------------------------------------------------------------------------
// Image happy path — explicit model override (verified via the POST path).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fal_image_generate_custom_model() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/fal-ai/recraft-v3"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"request_id": "req-image-2"})),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/requests/req-image-2/status"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "COMPLETED"})),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/requests/req-image-2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "images": [{"url": "https://fal.media/image2.png"}]
        })))
        .mount(&server)
        .await;

    let adapter = FalAdapter::from_config(&router_config(&server.uri())).unwrap();
    let config = router_config(&server.uri());
    let request = image_request(Some("fal-ai/recraft-v3"));

    // The mock only matches `/fal-ai/recraft-v3`; a wrong model URL would
    // 404 and the call would error — so success proves the override is used.
    let response = adapter.generate_image(&config, &request).await.unwrap();
    assert_eq!(response.images.len(), 1);
}

// ---------------------------------------------------------------------------
// Missing API key -> Authentication error (no submit attempted)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fal_missing_api_key_authentication_error() {
    let server = MockServer::start().await;

    let config = router_config_missing_key(&server.uri());
    let adapter = FalAdapter::from_config(&config).unwrap();
    let request = video_request(Some("fal-ai/veo3"));

    let err = adapter.generate_video(&config, &request).await.unwrap_err();
    assert!(
        matches!(err, GatewayError::Authentication { .. }),
        "expected Authentication error, got: {err:?}",
    );
}

// ---------------------------------------------------------------------------
// HTTP status mapping on each of the three legs, for both capabilities.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fal_submit_maps_status_like_every_other_adapter() {
    assert_leg_maps_status(Leg::Submit).await;
}

#[tokio::test]
async fn fal_poll_maps_status_like_submit() {
    assert_leg_maps_status(Leg::Poll).await;
}

#[tokio::test]
async fn fal_result_maps_status_like_submit() {
    assert_leg_maps_status(Leg::Result).await;
}

// ---------------------------------------------------------------------------
// A throttled poll or result fetch says nothing about the job: it was accepted
// (and by the result fetch, finished). The adapter waits and asks again.
// ---------------------------------------------------------------------------

/// [`router_config`] polling every 20ms, so a throttle that carries no `Retry-After`
/// is waited out quickly.
fn fast_polling_config(url: &str) -> kernel::types::config::RouterConfig {
    let mut config = router_config(url);
    config
        .headers
        .insert("x-poll-interval-ms".to_string(), "20".to_string());
    config
}

/// A server that accepts one job for `model` and answers 429 once on `leg`, then serves
/// it. The submit is expected exactly once: a second one is a second paid job.
async fn server_throttling_once_at(leg: Leg, model: &str, result: serde_json::Value) -> MockServer {
    const REQUEST_ID: &str = "req-throttled-1";
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path(format!("/{model}")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"request_id": REQUEST_ID})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let throttled_path = match leg {
        Leg::Poll => format!("/requests/{REQUEST_ID}/status"),
        Leg::Result => format!("/requests/{REQUEST_ID}"),
        Leg::Submit => panic!("a throttled submit started no job to wait for"),
    };
    // Mounted first, so it answers first; spent after one request.
    Mock::given(method("GET"))
        .and(path(throttled_path))
        .respond_with(ResponseTemplate::new(429).set_body_string("slow down"))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(format!("/requests/{REQUEST_ID}/status")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "COMPLETED"})),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(format!("/requests/{REQUEST_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(result))
        .mount(&server)
        .await;

    server
}

/// Both capabilities return the job after `leg` was throttled once.
async fn assert_a_throttle_is_waited_out_at(leg: Leg) {
    let server = server_throttling_once_at(
        leg,
        VIDEO_MODEL,
        serde_json::json!({"video": {"url": "https://fal.media/throttled.mp4"}}),
    )
    .await;
    let config = fast_polling_config(&server.uri());
    let video = FalAdapter::from_config(&config)
        .unwrap()
        .generate_video(&config, &video_request(Some(VIDEO_MODEL)))
        .await
        .unwrap_or_else(|err| panic!("video {}: the job was abandoned: {err:?}", leg.name()));
    assert_eq!(
        video.videos[0].url.as_deref(),
        Some("https://fal.media/throttled.mp4"),
    );

    let server = server_throttling_once_at(
        leg,
        IMAGE_MODEL,
        serde_json::json!({"images": [{"url": "https://fal.media/throttled.png"}]}),
    )
    .await;
    let config = fast_polling_config(&server.uri());
    let image = FalAdapter::from_config(&config)
        .unwrap()
        .generate_image(&config, &image_request(Some(IMAGE_MODEL)))
        .await
        .unwrap_or_else(|err| panic!("image {}: the job was abandoned: {err:?}", leg.name()));
    assert_eq!(
        image.images[0].url.as_deref(),
        Some("https://fal.media/throttled.png"),
    );
}

#[tokio::test]
async fn fal_waits_out_a_throttled_poll_and_returns_the_job() {
    assert_a_throttle_is_waited_out_at(Leg::Poll).await;
}

#[tokio::test]
async fn fal_waits_out_a_throttled_result_fetch_and_returns_the_finished_job() {
    assert_a_throttle_is_waited_out_at(Leg::Result).await;
}

// ---------------------------------------------------------------------------
// Submit returns a body that isn't a valid queue response -> ProviderError
// ("failed to parse queue response").
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fal_submit_bad_queue_body_maps_to_provider_error() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/fal-ai/veo3"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"not_request_id": "oops"})),
        )
        .mount(&server)
        .await;

    let adapter = FalAdapter::from_config(&router_config(&server.uri())).unwrap();
    let config = router_config(&server.uri());
    let request = video_request(Some("fal-ai/veo3"));

    let err = adapter.generate_video(&config, &request).await.unwrap_err();
    match err {
        GatewayError::ProviderError { message, .. } => {
            assert!(
                message.contains("failed to parse queue response"),
                "unexpected message: {message}",
            );
        }
        other => panic!("expected ProviderError, got: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Poll phase — status "FAILED" -> ProviderError ("fal.ai request failed").
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fal_poll_failed_status_maps_to_provider_error() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/fal-ai/veo3"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"request_id": "req-failed"})),
        )
        .mount(&server)
        .await;

    // First (and only) poll returns terminal FAILED.
    Mock::given(method("GET"))
        .and(path("/requests/req-failed/status"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "FAILED"})),
        )
        .mount(&server)
        .await;

    let adapter = FalAdapter::from_config(&router_config(&server.uri())).unwrap();
    let config = router_config(&server.uri());
    let request = video_request(Some("fal-ai/veo3"));

    let err = adapter.generate_video(&config, &request).await.unwrap_err();
    match err {
        GatewayError::ProviderError { message, .. } => {
            assert_eq!(message, "fal.ai request failed");
        }
        other => panic!("expected ProviderError, got: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Result phase — result body has no `video` field -> a VideoResult whose
// url is None.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fal_video_result_missing_video_yields_none_url() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/fal-ai/veo3"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"request_id": "req-no-video"})),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/requests/req-no-video/status"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"status": "COMPLETED"})),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/requests/req-no-video"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;

    let adapter = FalAdapter::from_config(&router_config(&server.uri())).unwrap();
    let config = router_config(&server.uri());
    let request = video_request(Some("fal-ai/veo3"));

    let response = adapter.generate_video(&config, &request).await.unwrap();
    let videos = response.videos;
    assert_eq!(videos.len(), 1);
    assert!(videos[0].url.is_none());
}

// ---------------------------------------------------------------------------
// Identity check through the capability-trait surface.
// ---------------------------------------------------------------------------

#[test]
fn fal_id() {
    let adapter = FalAdapter::new().unwrap();
    assert_eq!(Model::id(&adapter), "fal");
}
