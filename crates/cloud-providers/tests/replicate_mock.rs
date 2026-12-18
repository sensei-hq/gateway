//! Integration tests for the Replicate adapter's typed capability methods
//! (`generate_video()` / `generate_image()`) using wiremock.
//!
//! `ReplicateAdapter` implements its own two-phase flow (create prediction
//! via POST `/predictions`, then poll GET `/predictions/{id}`). A non-success
//! HTTP status on either leg is mapped like every other adapter's: 401 is
//! `Authentication`, 429 is `RateLimit`, and any other code is a
//! `ProviderError` carrying the status. A prediction that ends "failed" or
//! "canceled" is not an HTTP failure and carries no status.
//!
//! Poll responses always return a *terminal* state ("succeeded" / "failed" /
//! "canceled") on the first poll so the 3-second `JobConfig::default()` poll
//! interval is never reached — tests stay sub-second.

use kernel::types::error::GatewayError;
use kernel::types::io::{ImageRequest, VideoRequest};

use cloud_providers::replicate::ReplicateAdapter;
use kernel::adapters::capability::{ImageModel, VideoModel};

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

mod common;
use common::{
    STATUS_TABLE, StatusTable, assert_authentication_error, router_config,
    router_config_missing_key, status_response,
};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn video_request(model: Option<&str>) -> VideoRequest {
    VideoRequest {
        model: model.map(|m| m.to_string()),
        prompt: "A dog surfing a wave".to_string(),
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

/// A create-prediction POST response — the adapter only reads `id` here.
fn create_body(id: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "status": "starting",
        "output": null,
        "error": null,
    })
}

// ---------------------------------------------------------------------------
// Happy path — video
// ---------------------------------------------------------------------------

#[tokio::test]
async fn replicate_video_succeeds() {
    let server = MockServer::start().await;

    // 1. Create prediction.
    Mock::given(method("POST"))
        .and(path("/predictions"))
        .respond_with(ResponseTemplate::new(201).set_body_json(create_body("pred-vid-1")))
        .mount(&server)
        .await;

    // 2. First (and only) poll returns a terminal "succeeded" state with
    //    an array output — extract_video_url takes the first element.
    let succeeded = serde_json::json!({
        "id": "pred-vid-1",
        "status": "succeeded",
        "output": ["https://replicate.delivery/video1.mp4"],
        "error": null,
    });
    Mock::given(method("GET"))
        .and(path("/predictions/pred-vid-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&succeeded))
        .mount(&server)
        .await;

    let adapter = ReplicateAdapter::new().unwrap();
    let config = router_config(&server.uri());
    let request = video_request(Some("tencent/hunyuan-video"));

    let response = adapter.generate_video(&config, &request).await.unwrap();
    let videos = response.videos;
    assert_eq!(videos.len(), 1);
    assert_eq!(
        videos[0].url.as_deref(),
        Some("https://replicate.delivery/video1.mp4"),
    );
    // duration_secs from the request (5) is echoed back as f32.
    assert_eq!(videos[0].duration_secs, Some(5.0));
}

#[tokio::test]
async fn replicate_video_succeeds_with_string_output() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/predictions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(create_body("pred-vid-2")))
        .mount(&server)
        .await;

    // String output — extract_video_url returns it directly.
    let succeeded = serde_json::json!({
        "id": "pred-vid-2",
        "status": "succeeded",
        "output": "https://replicate.delivery/single.mp4",
        "error": null,
    });
    Mock::given(method("GET"))
        .and(path("/predictions/pred-vid-2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&succeeded))
        .mount(&server)
        .await;

    let adapter = ReplicateAdapter::new().unwrap();
    let config = router_config(&server.uri());
    // Explicit model (gh#207: the adapter no longer supplies one).
    let request = video_request(Some("tencent/hunyuan-video"));

    let response = adapter.generate_video(&config, &request).await.unwrap();
    let videos = response.videos;
    assert_eq!(
        videos[0].url.as_deref(),
        Some("https://replicate.delivery/single.mp4"),
    );
}

// ---------------------------------------------------------------------------
// Happy path — image
// ---------------------------------------------------------------------------

#[tokio::test]
async fn replicate_image_succeeds() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/predictions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(create_body("pred-img-1")))
        .mount(&server)
        .await;

    let succeeded = serde_json::json!({
        "id": "pred-img-1",
        "status": "succeeded",
        "output": [
            "https://replicate.delivery/img1.png",
            "https://replicate.delivery/img2.png"
        ],
        "error": null,
    });
    Mock::given(method("GET"))
        .and(path("/predictions/pred-img-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&succeeded))
        .mount(&server)
        .await;

    let adapter = ReplicateAdapter::new().unwrap();
    let config = router_config(&server.uri());
    // Explicit model (gh#207: the adapter no longer supplies one).
    let request = image_request(Some("black-forest-labs/flux-schnell"));

    let response = adapter.generate_image(&config, &request).await.unwrap();
    let images = response.images;
    assert_eq!(images.len(), 2);
    assert_eq!(
        images[0].url.as_deref(),
        Some("https://replicate.delivery/img1.png"),
    );
    assert_eq!(
        images[1].url.as_deref(),
        Some("https://replicate.delivery/img2.png"),
    );
}

// ---------------------------------------------------------------------------
// HTTP status mapping, create and poll, for both capabilities.
// ---------------------------------------------------------------------------

const VIDEO_MODEL: &str = "tencent/hunyuan-video";
const IMAGE_MODEL: &str = "black-forest-labs/flux-schnell";

#[tokio::test]
async fn replicate_submit_maps_status_like_every_other_adapter() {
    let mut table = StatusTable::new("replicate");
    for status in STATUS_TABLE {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/predictions"))
            .respond_with(status_response(status))
            .mount(&server)
            .await;

        let adapter = ReplicateAdapter::new().unwrap();
        let config = router_config(&server.uri());
        table.row(
            "video submit",
            status,
            adapter
                .generate_video(&config, &video_request(Some(VIDEO_MODEL)))
                .await,
        );
        table.row(
            "image submit",
            status,
            adapter
                .generate_image(&config, &image_request(Some(IMAGE_MODEL)))
                .await,
        );
    }
    table.finish();
}

#[tokio::test]
async fn replicate_poll_maps_status_like_submit() {
    let mut table = StatusTable::new("replicate");
    for status in STATUS_TABLE {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/predictions"))
            .respond_with(ResponseTemplate::new(201).set_body_json(create_body("pred-poll-1")))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/predictions/pred-poll-1"))
            .respond_with(status_response(status))
            .mount(&server)
            .await;

        let adapter = ReplicateAdapter::new().unwrap();
        let config = router_config(&server.uri());
        table.row(
            "video poll",
            status,
            adapter
                .generate_video(&config, &video_request(Some(VIDEO_MODEL)))
                .await,
        );
        table.row(
            "image poll",
            status,
            adapter
                .generate_image(&config, &image_request(Some(IMAGE_MODEL)))
                .await,
        );
    }
    table.finish();
}

// ---------------------------------------------------------------------------
// A prediction that ends in a failure state
// ---------------------------------------------------------------------------

#[tokio::test]
async fn replicate_poll_failed_state_is_provider_error() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/predictions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(create_body("pred-fail-1")))
        .mount(&server)
        .await;

    // Terminal "failed" state — the adapter surfaces `error` as the message.
    let failed = serde_json::json!({
        "id": "pred-fail-1",
        "status": "failed",
        "output": null,
        "error": "model crashed",
    });
    Mock::given(method("GET"))
        .and(path("/predictions/pred-fail-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&failed))
        .mount(&server)
        .await;

    let adapter = ReplicateAdapter::new().unwrap();
    let config = router_config(&server.uri());
    let request = video_request(Some("tencent/hunyuan-video"));

    let err = adapter.generate_video(&config, &request).await.unwrap_err();
    match err {
        GatewayError::ProviderError {
            status, message, ..
        } => {
            assert_eq!(status, None, "a failed prediction carries no HTTP status");
            assert_eq!(message, "model crashed");
        }
        other => panic!("expected ProviderError, got: {other:?}"),
    }
}

#[tokio::test]
async fn replicate_poll_canceled_state_is_provider_error() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/predictions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(create_body("pred-cancel-1")))
        .mount(&server)
        .await;

    // Terminal "canceled" state with no `error` field -> default message.
    let canceled = serde_json::json!({
        "id": "pred-cancel-1",
        "status": "canceled",
        "output": null,
        "error": null,
    });
    Mock::given(method("GET"))
        .and(path("/predictions/pred-cancel-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&canceled))
        .mount(&server)
        .await;

    let adapter = ReplicateAdapter::new().unwrap();
    let config = router_config(&server.uri());
    let request = video_request(Some("tencent/hunyuan-video"));

    let err = adapter.generate_video(&config, &request).await.unwrap_err();
    match err {
        GatewayError::ProviderError {
            status, message, ..
        } => {
            assert_eq!(status, None);
            assert_eq!(message, "prediction failed");
        }
        other => panic!("expected ProviderError, got: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Missing API key -> Authentication, before any request is sent.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn replicate_missing_api_key_is_authentication_error() {
    let server = MockServer::start().await;

    let adapter = ReplicateAdapter::new().unwrap();
    let config = router_config_missing_key(&server.uri());
    let request = video_request(Some("tencent/hunyuan-video"));

    let err = adapter.generate_video(&config, &request).await.unwrap_err();
    assert_authentication_error(&err);
}
