use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::async_job::{JobConfig, poll_until_complete};
use crate::base::{build_client, error_from_response};
use kernel::types::config::RouterConfig;
use kernel::types::error::GatewayError;
use kernel::types::io::{VideoRequest, VideoResponse};
use kernel::types::request::VideoResult;

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct KlingVideoRequest {
    prompt: String,
    model_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    aspect_ratio: Option<String>,
}

#[derive(Debug, Deserialize)]
struct KlingTaskResponse {
    data: KlingTaskData,
}

#[derive(Debug, Deserialize)]
struct KlingTaskData {
    task_id: String,
}

#[derive(Debug, Deserialize)]
struct KlingTaskStatus {
    data: KlingStatusData,
}

#[derive(Debug, Deserialize)]
struct KlingStatusData {
    task_status: String,
    task_result: Option<KlingResult>,
}

#[derive(Debug, Deserialize)]
struct KlingResult {
    videos: Option<Vec<KlingVideo>>,
}

#[derive(Debug, Deserialize)]
struct KlingVideo {
    url: String,
    duration: Option<f32>,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const BASE_URL: &str = "https://api.klingai.com/v1";

fn require_api_key(config: &RouterConfig) -> Result<String, GatewayError> {
    crate::base::require_api_key(config, "kling")
}

fn base_url(config: &RouterConfig) -> &str {
    crate::base::base_url_or(config, BASE_URL)
}

// ---------------------------------------------------------------------------
// KlingAdapter
// ---------------------------------------------------------------------------

/// Adapter for the Kling AI video generation API.
pub struct KlingAdapter {
    client: Client,
}

impl KlingAdapter {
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

impl kernel::adapters::capability::Model for KlingAdapter {
    fn uses_router_credential(&self) -> bool {
        true
    }

    fn id(&self) -> &str {
        "kling"
    }
}

#[async_trait]
impl kernel::adapters::capability::VideoModel for KlingAdapter {
    async fn generate_video(
        &self,
        config: &RouterConfig,
        req: &VideoRequest,
    ) -> Result<VideoResponse, GatewayError> {
        let api_key = require_api_key(config)?;
        let model = req
            .model
            .clone()
            .ok_or_else(|| crate::base::missing_model_error("kling", "video"))?;
        let url_base = base_url(config);

        // Map resolution to aspect ratio if provided
        let aspect_ratio = req.resolution.as_deref().map(|r| match r {
            "1080p" | "720p" | "1920x1080" | "1280x720" => "16:9".to_string(),
            "square" | "1:1" => "1:1".to_string(),
            other => other.to_string(),
        });

        // 1. Submit task
        let body = KlingVideoRequest {
            prompt: req.prompt.clone(),
            model_name: model,
            duration: req.duration_secs.map(|d| d.to_string()),
            aspect_ratio,
        };

        let submit_url = format!("{url_base}/videos/text2video");
        let resp = self
            .client
            .post(&submit_url)
            .json(&body)
            .bearer_auth(&api_key)
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            return Err(error_from_response("kling", resp).await);
        }

        let task: KlingTaskResponse =
            resp.json().await.map_err(|e| GatewayError::ProviderError {
                adapter: "kling".into(),
                message: format!("failed to parse task response: {e}"),
                status: Some(status.as_u16()),
            })?;

        // 2. Poll until complete
        let task_id = task.data.task_id;
        let poll_url = format!("{url_base}/videos/text2video/{task_id}");
        let job_config = JobConfig::from_config(config);
        let client = &self.client;
        let api_key_ref = &api_key;

        let task_status = poll_until_complete(&job_config, || async {
            let resp = client
                .get(&poll_url)
                .bearer_auth(api_key_ref)
                .send()
                .await?;

            if !resp.status().is_success() {
                return Err(error_from_response("kling", resp).await);
            }

            let status: KlingTaskStatus =
                resp.json().await.map_err(|e| GatewayError::ProviderError {
                    adapter: "kling".into(),
                    message: format!("failed to parse task status: {e}"),
                    status: None,
                })?;

            match status.data.task_status.as_str() {
                "succeed" => Ok(Some(status)),
                "failed" => Err(GatewayError::ProviderError {
                    adapter: "kling".into(),
                    message: "video generation task failed".to_string(),
                    status: None,
                }),
                _ => Ok(None), // submitted, processing
            }
        })
        .await?;

        // 3. Extract video URL and duration
        let video = task_status
            .data
            .task_result
            .and_then(|r| r.videos)
            .and_then(|v| v.into_iter().next());

        let (video_url, video_duration) = match video {
            Some(v) => (Some(v.url), v.duration),
            None => (None, None),
        };

        Ok(VideoResponse {
            videos: vec![VideoResult {
                url: video_url,
                duration_secs: video_duration.or(req.duration_secs.map(|d| d as f32)),
            }],
            degraded: false,
        })
    }
}

#[async_trait]
impl kernel::adapters::RegisterInto for KlingAdapter {
    async fn register_into(self: std::sync::Arc<Self>, reg: &kernel::adapters::AdapterRegistry) {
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
    fn kling_id_and_supports() {
        let adapter = KlingAdapter::new().unwrap();
        assert_eq!(kernel::adapters::capability::Model::id(&adapter), "kling");
    }

    #[test]
    fn kling_capability_model_id() {
        let adapter = KlingAdapter::new().unwrap();
        // Reference `Model::id` by full path
        // and the capability `Model` trait.
        assert_eq!(kernel::adapters::capability::Model::id(&adapter), "kling");
    }

    #[test]
    fn build_kling_request() {
        let body = KlingVideoRequest {
            prompt: "A rocket launching into space".to_string(),
            model_name: "kling-v2".to_string(),
            duration: Some("5".to_string()),
            aspect_ratio: Some("16:9".to_string()),
        };

        let json = serde_json::to_value(&body).unwrap();

        assert_eq!(json["prompt"], "A rocket launching into space");
        assert_eq!(json["model_name"], "kling-v2");
        assert_eq!(json["duration"], "5");
        assert_eq!(json["aspect_ratio"], "16:9");
    }

    #[test]
    fn parse_kling_task_response() {
        let json = r#"{"data":{"task_id":"task-xyz-789"}}"#;
        let resp: KlingTaskResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.data.task_id, "task-xyz-789");
    }

    #[test]
    fn parse_kling_status_succeeded() {
        let json = r#"{
            "data": {
                "task_status": "succeed",
                "task_result": {
                    "videos": [
                        {
                            "url": "https://cdn.klingai.com/video1.mp4",
                            "duration": 5.0
                        }
                    ]
                }
            }
        }"#;

        let status: KlingTaskStatus = serde_json::from_str(json).unwrap();

        assert_eq!(status.data.task_status, "succeed");
        let result = status.data.task_result.unwrap();
        let videos = result.videos.unwrap();
        assert_eq!(videos.len(), 1);
        assert_eq!(videos[0].url, "https://cdn.klingai.com/video1.mp4");
        assert!((videos[0].duration.unwrap() - 5.0).abs() < f32::EPSILON);
    }

    // gh#207: no baked-in fallback model — a call with no `model` is a
    // clear `InvalidRequest`. The keyed config passes the auth check so
    // the model check fires pre-network.

    #[tokio::test]
    async fn video_without_model_is_invalid_request() {
        use kernel::adapters::capability::VideoModel;
        let adapter = KlingAdapter::new().unwrap();
        let config = RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: "http://127.0.0.1:9".into(),
            api_key_env: None,
            api_key: Some("test-key".into()),
            bearer_token: None,
            enabled: true,
            timeout_ms: Some(1000),
            headers: std::collections::HashMap::new(),
        };
        let req = VideoRequest {
            model: None,
            prompt: "A cat".into(),
            duration_secs: Some(5),
            resolution: None,
        };
        let err = adapter.generate_video(&config, &req).await.unwrap_err();
        match err {
            GatewayError::InvalidRequest { message } => {
                assert!(message.contains("kling"), "names the adapter: {message}");
                assert!(message.contains("model"), "names the fix: {message}");
            }
            other => panic!("expected InvalidRequest missing-model error, got: {other:?}"),
        }
    }

    #[test]
    fn kling_presents_router_credentials() {
        use kernel::adapters::capability::Model as _;
        let adapter = KlingAdapter::new().expect("a kling adapter");
        assert!(
            adapter.uses_router_credential(),
            "this adapter reads the per-call key, so it declares it"
        );
    }
}
