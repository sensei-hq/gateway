use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::async_job::{JobConfig, poll_until_complete};
use crate::base::build_client;
use kernel::types::config::RouterConfig;
use kernel::types::error::GatewayError;
use kernel::types::io::{ImageRequest, ImageResponse, VideoRequest, VideoResponse};
use kernel::types::request::{ImageResult, VideoResult};

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct ReplicatePredictionRequest {
    model: String,
    input: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct ReplicatePredictionResponse {
    id: String,
    status: String,
    output: Option<serde_json::Value>,
    error: Option<String>,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const BASE_URL: &str = "https://api.replicate.com/v1";
const DEFAULT_MODEL: &str = "tencent/hunyuan-video";

fn require_api_key(config: &RouterConfig) -> Result<String, GatewayError> {
    crate::base::require_api_key(config, "replicate")
}

fn base_url(config: &RouterConfig) -> &str {
    crate::base::base_url_or(config, BASE_URL)
}

/// Extract video URL from Replicate output, which can be a string or array of strings.
fn extract_video_url(output: &serde_json::Value) -> Option<String> {
    // Output can be a single URL string
    if let Some(url) = output.as_str() {
        return Some(url.to_string());
    }
    // Or an array of URLs — take the first
    if let Some(arr) = output.as_array() {
        return arr.first().and_then(|v| v.as_str()).map(|s| s.to_string());
    }
    None
}

// ---------------------------------------------------------------------------
// ReplicateAdapter
// ---------------------------------------------------------------------------

/// Adapter for the Replicate prediction API (video generation).
pub struct ReplicateAdapter {
    client: Client,
}

impl ReplicateAdapter {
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

impl kernel::adapters::capability::Model for ReplicateAdapter {
    fn id(&self) -> &str {
        "replicate"
    }
}

#[async_trait]
impl kernel::adapters::capability::ImageModel for ReplicateAdapter {
    async fn generate_image(
        &self,
        config: &RouterConfig,
        req: &ImageRequest,
    ) -> Result<ImageResponse, GatewayError> {
        let api_key = require_api_key(config)?;
        let url_base = base_url(config);

        let model = req
            .model
            .clone()
            .unwrap_or_else(|| "black-forest-labs/flux-schnell".to_string());

        let input = serde_json::json!({ "prompt": req.prompt });
        let body = ReplicatePredictionRequest {
            model: model.clone(),
            input,
        };

        let submit_url = format!("{url_base}/predictions");
        let resp = self
            .client
            .post(&submit_url)
            .json(&body)
            .bearer_auth(&api_key)
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let body_text = resp.text().await.unwrap_or_default();
            return Err(GatewayError::ProviderError {
                adapter: "replicate".into(),
                message: body_text,
                status: Some(status.as_u16()),
            });
        }

        let prediction: ReplicatePredictionResponse =
            resp.json().await.map_err(|e| GatewayError::ProviderError {
                adapter: "replicate".into(),
                message: format!("failed to parse prediction response: {e}"),
                status: Some(status.as_u16()),
            })?;

        let prediction_id = prediction.id;
        let poll_url = format!("{url_base}/predictions/{prediction_id}");
        let job_config = JobConfig::from_config(config);
        let client = &self.client;
        let api_key_ref = &api_key;

        let final_prediction = poll_until_complete(&job_config, || async {
            let resp = client
                .get(&poll_url)
                .bearer_auth(api_key_ref)
                .send()
                .await?;

            if !resp.status().is_success() {
                let body_text = resp.text().await.unwrap_or_default();
                return Err(GatewayError::ProviderError {
                    adapter: "replicate".into(),
                    message: body_text,
                    status: None,
                });
            }

            let pred: ReplicatePredictionResponse =
                resp.json().await.map_err(|e| GatewayError::ProviderError {
                    adapter: "replicate".into(),
                    message: format!("failed to parse prediction status: {e}"),
                    status: None,
                })?;

            match pred.status.as_str() {
                "succeeded" => Ok(Some(pred)),
                "failed" | "canceled" => Err(GatewayError::ProviderError {
                    adapter: "replicate".into(),
                    message: pred
                        .error
                        .unwrap_or_else(|| "prediction failed".to_string()),
                    status: None,
                }),
                _ => Ok(None),
            }
        })
        .await?;

        // Output is array of URL strings
        let images: Vec<ImageResult> = final_prediction
            .output
            .as_ref()
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(|url| ImageResult {
                        url: Some(url.to_string()),
                        b64_json: None,
                        revised_prompt: None,
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(ImageResponse {
            images,
            degraded: false,
        })
    }
}

#[async_trait]
impl kernel::adapters::capability::VideoModel for ReplicateAdapter {
    async fn generate_video(
        &self,
        config: &RouterConfig,
        req: &VideoRequest,
    ) -> Result<VideoResponse, GatewayError> {
        let api_key = require_api_key(config)?;
        let url_base = base_url(config);

        let model = req
            .model
            .clone()
            .unwrap_or_else(|| DEFAULT_MODEL.to_string());

        // 1. Create prediction
        let mut input = serde_json::json!({ "prompt": req.prompt });
        if let Some(dur) = req.duration_secs {
            input["duration"] = serde_json::json!(dur);
        }

        let body = ReplicatePredictionRequest {
            model: model.clone(),
            input,
        };

        let submit_url = format!("{url_base}/predictions");
        let resp = self
            .client
            .post(&submit_url)
            .json(&body)
            .bearer_auth(&api_key)
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let body_text = resp.text().await.unwrap_or_default();
            return Err(GatewayError::ProviderError {
                adapter: "replicate".into(),
                message: body_text,
                status: Some(status.as_u16()),
            });
        }

        let prediction: ReplicatePredictionResponse =
            resp.json().await.map_err(|e| GatewayError::ProviderError {
                adapter: "replicate".into(),
                message: format!("failed to parse prediction response: {e}"),
                status: Some(status.as_u16()),
            })?;

        // 2. Poll until complete
        let prediction_id = prediction.id;
        let poll_url = format!("{url_base}/predictions/{prediction_id}");
        let job_config = JobConfig::from_config(config);
        let client = &self.client;
        let api_key_ref = &api_key;

        let final_prediction = poll_until_complete(&job_config, || async {
            let resp = client
                .get(&poll_url)
                .bearer_auth(api_key_ref)
                .send()
                .await?;

            if !resp.status().is_success() {
                let body_text = resp.text().await.unwrap_or_default();
                return Err(GatewayError::ProviderError {
                    adapter: "replicate".into(),
                    message: body_text,
                    status: None,
                });
            }

            let pred: ReplicatePredictionResponse =
                resp.json().await.map_err(|e| GatewayError::ProviderError {
                    adapter: "replicate".into(),
                    message: format!("failed to parse prediction status: {e}"),
                    status: None,
                })?;

            match pred.status.as_str() {
                "succeeded" => Ok(Some(pred)),
                "failed" | "canceled" => Err(GatewayError::ProviderError {
                    adapter: "replicate".into(),
                    message: pred
                        .error
                        .unwrap_or_else(|| "prediction failed".to_string()),
                    status: None,
                }),
                _ => Ok(None), // starting, processing
            }
        })
        .await?;

        // 3. Extract video URL from output
        let video_url = final_prediction.output.as_ref().and_then(extract_video_url);

        Ok(VideoResponse {
            videos: vec![VideoResult {
                url: video_url,
                duration_secs: req.duration_secs.map(|d| d as f32),
            }],
            degraded: false,
        })
    }
}

#[async_trait]
impl kernel::adapters::RegisterInto for ReplicateAdapter {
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
    fn replicate_id_and_supports() {
        let adapter = ReplicateAdapter::new().unwrap();
        assert_eq!(
            kernel::adapters::capability::Model::id(&adapter),
            "replicate"
        );
    }

    #[test]
    fn replicate_supports_image_generate() {
        let _adapter = ReplicateAdapter::new().unwrap();
    }

    #[test]
    fn replicate_capability_model_id() {
        let adapter = ReplicateAdapter::new().unwrap();
        // Reference `Model::id` by full path
        // and the capability `Model` trait.
        assert_eq!(
            kernel::adapters::capability::Model::id(&adapter),
            "replicate"
        );
    }

    #[test]
    fn build_replicate_prediction_request() {
        let body = ReplicatePredictionRequest {
            model: "tencent/hunyuan-video".to_string(),
            input: serde_json::json!({"prompt": "A dog surfing a wave"}),
        };

        let json = serde_json::to_value(&body).unwrap();

        assert_eq!(json["model"], "tencent/hunyuan-video");
        assert_eq!(json["input"]["prompt"], "A dog surfing a wave");
    }

    #[test]
    fn parse_replicate_prediction_response() {
        let json = r#"{
            "id": "pred-abc-123",
            "status": "starting",
            "output": null,
            "error": null
        }"#;

        let resp: ReplicatePredictionResponse = serde_json::from_str(json).unwrap();

        assert_eq!(resp.id, "pred-abc-123");
        assert_eq!(resp.status, "starting");
        assert!(resp.output.is_none());
        assert!(resp.error.is_none());
    }

    #[test]
    fn parse_replicate_succeeded_with_output() {
        // Test with string output
        let json = r#"{
            "id": "pred-abc-123",
            "status": "succeeded",
            "output": "https://replicate.delivery/video1.mp4",
            "error": null
        }"#;

        let resp: ReplicatePredictionResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.status, "succeeded");
        let url = extract_video_url(resp.output.as_ref().unwrap()).unwrap();
        assert_eq!(url, "https://replicate.delivery/video1.mp4");

        // Test with array output
        let json_array = r#"{
            "id": "pred-xyz-456",
            "status": "succeeded",
            "output": ["https://replicate.delivery/video1.mp4", "https://replicate.delivery/video2.mp4"],
            "error": null
        }"#;

        let resp2: ReplicatePredictionResponse = serde_json::from_str(json_array).unwrap();
        let url2 = extract_video_url(resp2.output.as_ref().unwrap()).unwrap();
        assert_eq!(url2, "https://replicate.delivery/video1.mp4");
    }

    // gh#207: no baked-in fallback models — a call with no `model` is a
    // clear `InvalidRequest` (image/video classes are distinct). The keyed
    // config passes the auth check so the model check fires pre-network.

    fn keyed_config() -> RouterConfig {
        RouterConfig {
            adapter: None,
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
                assert!(
                    message.contains("replicate"),
                    "names the adapter: {message}"
                );
                assert!(message.contains("model"), "names the fix: {message}");
            }
            other => panic!("expected InvalidRequest missing-model error, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn image_without_model_is_invalid_request() {
        use kernel::adapters::capability::ImageModel;
        let adapter = ReplicateAdapter::new().unwrap();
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
        let adapter = ReplicateAdapter::new().unwrap();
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
}
