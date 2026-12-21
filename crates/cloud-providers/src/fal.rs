use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::async_job::{JobConfig, poll_until_complete, retry_while_throttled};
use crate::base::{build_client, error_from_response};
use kernel::types::config::RouterConfig;
use kernel::types::error::GatewayError;
use kernel::types::io::{ImageRequest, ImageResponse, VideoRequest, VideoResponse};
use kernel::types::request::{ImageResult, VideoResult};

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct FalVideoRequest {
    prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    aspect_ratio: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FalQueueResponse {
    request_id: String,
}

#[derive(Debug, Deserialize)]
struct FalStatusResponse {
    status: String,
}

#[derive(Debug, Deserialize)]
struct FalResultResponse {
    video: Option<FalVideo>,
}

#[derive(Debug, Deserialize)]
struct FalVideo {
    url: String,
}

// Image-specific wire types

#[derive(Debug, Serialize)]
struct FalImageRequest {
    prompt: String,
}

#[derive(Debug, Deserialize)]
struct FalImageResult {
    images: Vec<FalImage>,
}

#[derive(Debug, Deserialize)]
struct FalImage {
    url: String,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const BASE_URL: &str = "https://queue.fal.run";

fn require_api_key(config: &RouterConfig) -> Result<String, GatewayError> {
    crate::base::require_api_key(config, "fal")
}

fn base_url(config: &RouterConfig) -> &str {
    crate::base::base_url_or(config, BASE_URL)
}

/// Fetch the result of a job whose status poll reported it complete.
///
/// A refused fetch is mapped like the submit and the poll. A throttled one is asked again
/// inside the budget the job `started` under: the job is finished and paid for, and
/// returning the 429 would discard it.
async fn fetch_result(
    client: &Client,
    result_url: &str,
    auth_header: &str,
    job_config: &JobConfig,
    started: std::time::Instant,
) -> Result<reqwest::Response, GatewayError> {
    retry_while_throttled(job_config, started, || async {
        let resp = client
            .get(result_url)
            .header("Authorization", auth_header)
            .send()
            .await?;

        if !resp.status().is_success() {
            return Err(error_from_response("fal", resp).await);
        }
        Ok(resp)
    })
    .await
}

// ---------------------------------------------------------------------------
// FalAdapter
// ---------------------------------------------------------------------------

/// Adapter for the fal.ai unified inference API (video generation).
///
/// fal.ai uses `Authorization: Key {api_key}` instead of Bearer tokens.
pub struct FalAdapter {
    client: Client,
}

impl FalAdapter {
    pub fn new() -> Result<Self, GatewayError> {
        Ok(Self {
            client: crate::base::default_client()?,
        })
    }

    pub fn from_config(config: &RouterConfig) -> Result<Self, GatewayError> {
        Ok(Self {
            client: build_client(config)?,
        })
    }
}

// ---------------------------------------------------------------------------
// Capability traits (see docs/design/adapter-capability-traits.md). Traits +
// RegisterInto are referenced by full path.
// ---------------------------------------------------------------------------

impl kernel::adapters::capability::Model for FalAdapter {
    fn uses_router_credential(&self) -> bool {
        true
    }

    fn id(&self) -> &str {
        "fal"
    }
}

#[async_trait]
impl kernel::adapters::capability::ImageModel for FalAdapter {
    async fn generate_image(
        &self,
        config: &RouterConfig,
        req: &ImageRequest,
    ) -> Result<ImageResponse, GatewayError> {
        let api_key = require_api_key(config)?;
        let model = req
            .model
            .clone()
            .ok_or_else(|| crate::base::missing_model_error("fal", "image"))?;
        let url_base = base_url(config);
        let auth_header = format!("Key {api_key}");

        let body = FalImageRequest {
            prompt: req.prompt.clone(),
        };

        let submit_url = format!("{url_base}/{model}");
        let resp = self
            .client
            .post(&submit_url)
            .json(&body)
            .header("Authorization", &auth_header)
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            return Err(error_from_response("fal", resp).await);
        }

        let queue: FalQueueResponse =
            resp.json().await.map_err(|e| GatewayError::ProviderError {
                adapter: "fal".into(),
                message: format!("failed to parse queue response: {e}"),
                status: Some(status.as_u16()),
            })?;

        let request_id = queue.request_id;
        let status_url = format!("{url_base}/requests/{request_id}/status");
        let job_config = JobConfig::from_config(config);
        let client = &self.client;
        let auth_ref = &auth_header;
        let started = std::time::Instant::now();

        poll_until_complete(&job_config, || async {
            let resp = client
                .get(&status_url)
                .header("Authorization", auth_ref)
                .send()
                .await?;

            if !resp.status().is_success() {
                return Err(error_from_response("fal", resp).await);
            }

            let fal_status: FalStatusResponse =
                resp.json().await.map_err(|e| GatewayError::ProviderError {
                    adapter: "fal".into(),
                    message: format!("failed to parse status response: {e}"),
                    status: None,
                })?;

            match fal_status.status.as_str() {
                "COMPLETED" => Ok(Some(())),
                "FAILED" => Err(GatewayError::ProviderError {
                    adapter: "fal".into(),
                    message: "fal.ai request failed".to_string(),
                    status: None,
                }),
                _ => Ok(None),
            }
        })
        .await?;

        let result_url = format!("{url_base}/requests/{request_id}");
        let resp = fetch_result(client, &result_url, auth_ref, &job_config, started).await?;

        let result: FalImageResult =
            resp.json().await.map_err(|e| GatewayError::ProviderError {
                adapter: "fal".into(),
                message: format!("failed to parse image result: {e}"),
                status: None,
            })?;

        let images: Vec<ImageResult> = result
            .images
            .into_iter()
            .map(|img| ImageResult {
                url: Some(img.url),
                b64_json: None,
                revised_prompt: None,
            })
            .collect();

        Ok(ImageResponse {
            images,
            degraded: false,
        })
    }
}

#[async_trait]
impl kernel::adapters::capability::VideoModel for FalAdapter {
    async fn generate_video(
        &self,
        config: &RouterConfig,
        req: &VideoRequest,
    ) -> Result<VideoResponse, GatewayError> {
        let api_key = require_api_key(config)?;
        let model = req
            .model
            .clone()
            .ok_or_else(|| crate::base::missing_model_error("fal", "video"))?;
        let url_base = base_url(config);
        let auth_header = format!("Key {api_key}");
        let duration_secs = req.duration_secs;

        // 1. Submit to queue
        let body = FalVideoRequest {
            prompt: req.prompt.clone(),
            duration: duration_secs,
            aspect_ratio: None,
        };

        let submit_url = format!("{url_base}/{model}");
        let resp = self
            .client
            .post(&submit_url)
            .json(&body)
            .header("Authorization", &auth_header)
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            return Err(error_from_response("fal", resp).await);
        }

        let queue: FalQueueResponse =
            resp.json().await.map_err(|e| GatewayError::ProviderError {
                adapter: "fal".into(),
                message: format!("failed to parse queue response: {e}"),
                status: Some(status.as_u16()),
            })?;

        // 2. Poll status until COMPLETED
        let request_id = queue.request_id;
        let status_url = format!("{url_base}/requests/{request_id}/status");
        let job_config = JobConfig::from_config(config);
        let client = &self.client;
        let auth_ref = &auth_header;
        let started = std::time::Instant::now();

        poll_until_complete(&job_config, || async {
            let resp = client
                .get(&status_url)
                .header("Authorization", auth_ref)
                .send()
                .await?;

            if !resp.status().is_success() {
                return Err(error_from_response("fal", resp).await);
            }

            let fal_status: FalStatusResponse =
                resp.json().await.map_err(|e| GatewayError::ProviderError {
                    adapter: "fal".into(),
                    message: format!("failed to parse status response: {e}"),
                    status: None,
                })?;

            match fal_status.status.as_str() {
                "COMPLETED" => Ok(Some(())),
                "FAILED" => Err(GatewayError::ProviderError {
                    adapter: "fal".into(),
                    message: "fal.ai request failed".to_string(),
                    status: None,
                }),
                _ => Ok(None), // IN_QUEUE, IN_PROGRESS
            }
        })
        .await?;

        // 3. Fetch result
        let result_url = format!("{url_base}/requests/{request_id}");
        let resp = fetch_result(client, &result_url, auth_ref, &job_config, started).await?;

        let result: FalResultResponse =
            resp.json().await.map_err(|e| GatewayError::ProviderError {
                adapter: "fal".into(),
                message: format!("failed to parse result response: {e}"),
                status: None,
            })?;

        let video_url = result.video.map(|v| v.url);

        Ok(VideoResponse {
            videos: vec![VideoResult {
                url: video_url,
                duration_secs: duration_secs.map(|d| d as f32),
            }],
            degraded: false,
        })
    }
}

#[async_trait]
impl kernel::adapters::RegisterInto for FalAdapter {
    async fn register_into(self: std::sync::Arc<Self>, reg: &kernel::adapters::AdapterRegistry) {
        reg.register_image(self.clone()).await;
        reg.register_video(self).await;
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fal_id_and_supports() {
        let adapter = FalAdapter::new().unwrap();
        assert_eq!(kernel::adapters::capability::Model::id(&adapter), "fal");
    }

    #[test]
    fn fal_capability_model_id() {
        let adapter = FalAdapter::new().unwrap();
        // Reference `Model::id` by full path
        // and the capability `Model` trait.
        assert_eq!(kernel::adapters::capability::Model::id(&adapter), "fal");
    }

    #[test]
    fn build_fal_request() {
        let body = FalVideoRequest {
            prompt: "A cat playing piano".to_string(),
            duration: Some(5),
            aspect_ratio: Some("16:9".to_string()),
        };

        let json = serde_json::to_value(&body).unwrap();

        assert_eq!(json["prompt"], "A cat playing piano");
        assert_eq!(json["duration"], 5);
        assert_eq!(json["aspect_ratio"], "16:9");
    }

    #[test]
    fn parse_fal_queue_response() {
        let json = r#"{"request_id":"req-abc-123"}"#;
        let resp: FalQueueResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.request_id, "req-abc-123");
    }

    #[test]
    fn fal_supports_image_generate() {
        let _adapter = FalAdapter::new().unwrap();
    }

    #[test]
    fn parse_fal_image_result() {
        let json = r#"{"images":[{"url":"https://fal.media/image1.png"}]}"#;
        let result: FalImageResult = serde_json::from_str(json).unwrap();
        assert_eq!(result.images.len(), 1);
        assert_eq!(result.images[0].url, "https://fal.media/image1.png");
    }

    #[test]
    fn parse_fal_status_and_result() {
        // Status response
        let status_json = r#"{"status":"COMPLETED"}"#;
        let status: FalStatusResponse = serde_json::from_str(status_json).unwrap();
        assert_eq!(status.status, "COMPLETED");

        // Result response
        let result_json = r#"{"video":{"url":"https://fal.media/video1.mp4"}}"#;
        let result: FalResultResponse = serde_json::from_str(result_json).unwrap();
        let video = result.video.unwrap();
        assert_eq!(video.url, "https://fal.media/video1.mp4");
    }

    // gh#207: no baked-in fallback models — a call with no `model` is a
    // clear `InvalidRequest` (image/video classes are distinct). The keyed
    // config passes the auth check so the model check fires pre-network.

    fn keyed_config() -> RouterConfig {
        RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: "http://127.0.0.1:9".into(),
            api_key_env: None,
            api_key: Some("test-key".into()),
            bearer_token: None,
            enabled: true,
            timeout_ms: Some(1000),
            headers: std::collections::HashMap::new(),
        }
    }

    fn assert_missing_model(err: &GatewayError) {
        match err {
            GatewayError::InvalidRequest { message } => {
                assert!(message.contains("fal"), "names the adapter: {message}");
                assert!(message.contains("model"), "names the fix: {message}");
            }
            other => panic!("expected InvalidRequest missing-model error, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn image_without_model_is_invalid_request() {
        use kernel::adapters::capability::ImageModel;
        let adapter = FalAdapter::new().unwrap();
        let req = ImageRequest {
            model: None,
            prompt: "A cat".into(),
            size: None,
            quality: None,
            style: None,
            n: 1,
        };
        let err = adapter
            .generate_image(&keyed_config(), &req)
            .await
            .unwrap_err();
        assert_missing_model(&err);
    }

    #[tokio::test]
    async fn video_without_model_is_invalid_request() {
        use kernel::adapters::capability::VideoModel;
        let adapter = FalAdapter::new().unwrap();
        let req = VideoRequest {
            model: None,
            prompt: "A cat".into(),
            duration_secs: Some(5),
            resolution: None,
        };
        let err = adapter
            .generate_video(&keyed_config(), &req)
            .await
            .unwrap_err();
        assert_missing_model(&err);
    }

    #[test]
    fn fal_presents_router_credentials() {
        use kernel::adapters::capability::Model as _;
        let adapter = FalAdapter::new().expect("a fal adapter");
        assert!(
            adapter.uses_router_credential(),
            "this adapter reads the per-call key, so it declares it"
        );
    }
}
