use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::async_job::{JobConfig, JobStatus, poll_until_complete};
use crate::base::{build_client, get_json_bearer, post_json_bearer};
use kernel::types::config::RouterConfig;
use kernel::types::error::GatewayError;
use kernel::types::io::{VideoRequest, VideoResponse};
use kernel::types::request::VideoResult;

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct RunwayTaskRequest {
    model: String,
    #[serde(rename = "taskType")]
    task_type: String,
    #[serde(rename = "textPrompt")]
    text_prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct RunwayTaskResponse {
    id: String,
}

#[derive(Debug, Deserialize)]
struct RunwayTaskStatus {
    status: String,
    output: Option<Vec<String>>,
    failure: Option<String>,
}

impl JobStatus for RunwayTaskStatus {
    fn terminal_outcome(self, adapter: &str) -> Result<Option<Self>, GatewayError> {
        match self.status.as_str() {
            "SUCCEEDED" => Ok(Some(self)),
            "FAILED" => Err(GatewayError::ProviderError {
                adapter: adapter.into(),
                message: self.failure.unwrap_or_else(|| "task failed".to_string()),
                status: None,
            }),
            _ => Ok(None), // PENDING, RUNNING
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const BASE_URL: &str = "https://api.runwayml.com/v1";

fn require_api_key(config: &RouterConfig) -> Result<String, GatewayError> {
    crate::base::require_api_key(config, "runway")
}

fn base_url(config: &RouterConfig) -> &str {
    crate::base::base_url_or(config, BASE_URL)
}

// ---------------------------------------------------------------------------
// RunwayAdapter
// ---------------------------------------------------------------------------

/// Adapter for the Runway ML video generation API.
pub struct RunwayAdapter {
    client: Client,
}

impl RunwayAdapter {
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
// Capability traits (target model — see
// docs/design/adapter-capability-traits.md). Additive; the legacy
//
// ---------------------------------------------------------------------------

impl kernel::adapters::capability::Model for RunwayAdapter {
    fn uses_router_credential(&self) -> bool {
        true
    }

    fn id(&self) -> &str {
        "runway"
    }
}

#[async_trait]
impl kernel::adapters::capability::VideoModel for RunwayAdapter {
    async fn generate_video(
        &self,
        cfg: &RouterConfig,
        req: &VideoRequest,
    ) -> Result<VideoResponse, GatewayError> {
        let api_key = require_api_key(cfg)?;
        let model = req
            .model
            .clone()
            .ok_or_else(|| crate::base::missing_model_error("runway", "video"))?;
        let url_base = base_url(cfg);

        // 1. Submit task
        let body = RunwayTaskRequest {
            model: model.clone(),
            task_type: "text-to-video".to_string(),
            text_prompt: req.prompt.clone(),
            duration: req.duration_secs,
        };

        let submit_url = format!("{url_base}/tasks");
        let task: RunwayTaskResponse =
            post_json_bearer(&self.client, &submit_url, &api_key, "runway", &body).await?;

        // 2. Poll until complete
        let task_id = task.id;
        let poll_url = format!("{url_base}/tasks/{task_id}");
        let job_config = JobConfig::from_config(cfg);
        let client = &self.client;
        let api_key_ref = &api_key;

        let task_status = poll_until_complete(&job_config, || async {
            let status: RunwayTaskStatus =
                get_json_bearer(client, &poll_url, api_key_ref, "runway").await?;
            status.terminal_outcome("runway")
        })
        .await?;

        // 3. Extract video URL
        let video_url = task_status.output.and_then(|urls| urls.into_iter().next());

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
impl kernel::adapters::RegisterInto for RunwayAdapter {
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
    fn runway_id_and_supports() {
        let adapter = RunwayAdapter::new().unwrap();
        assert_eq!(kernel::adapters::capability::Model::id(&adapter), "runway");
    }

    #[test]
    fn runway_capability_model_id() {
        let adapter = RunwayAdapter::new().unwrap();
        // Reference `Model::id` by full path
        // and the capability `Model` trait.
        assert_eq!(kernel::adapters::capability::Model::id(&adapter), "runway");
    }

    #[test]
    fn build_runway_task_request() {
        let body = RunwayTaskRequest {
            model: "gen-4".to_string(),
            task_type: "text-to-video".to_string(),
            text_prompt: "A sunset over the ocean".to_string(),
            duration: Some(5),
        };

        let json = serde_json::to_value(&body).unwrap();

        assert_eq!(json["model"], "gen-4");
        assert_eq!(json["taskType"], "text-to-video");
        assert_eq!(json["textPrompt"], "A sunset over the ocean");
        assert_eq!(json["duration"], 5);
    }

    #[test]
    fn parse_runway_task_response() {
        let json = r#"{"id":"task-abc-123"}"#;
        let resp: RunwayTaskResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.id, "task-abc-123");
    }

    #[test]
    fn parse_runway_status_succeeded() {
        let json = r#"{
            "status": "SUCCEEDED",
            "output": ["https://cdn.runwayml.com/video1.mp4", "https://cdn.runwayml.com/video2.mp4"],
            "failure": null
        }"#;

        let status: RunwayTaskStatus = serde_json::from_str(json).unwrap();

        assert_eq!(status.status, "SUCCEEDED");
        let output = status.output.unwrap();
        assert_eq!(output.len(), 2);
        assert_eq!(output[0], "https://cdn.runwayml.com/video1.mp4");
        assert!(status.failure.is_none());
    }

    // gh#207: no baked-in fallback model — a call with no `model` is a
    // clear `InvalidRequest`. The keyed config passes the auth check so
    // the model check fires pre-network.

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

    #[tokio::test]
    async fn video_without_model_is_invalid_request() {
        use kernel::adapters::capability::VideoModel;
        let adapter = RunwayAdapter::new().unwrap();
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
        match err {
            GatewayError::InvalidRequest { message } => {
                assert!(message.contains("runway"), "names the adapter: {message}");
                assert!(message.contains("model"), "names the fix: {message}");
            }
            other => panic!("expected InvalidRequest missing-model error, got: {other:?}"),
        }
    }

    #[test]
    fn runway_presents_router_credentials() {
        use kernel::adapters::capability::Model as _;
        let adapter = RunwayAdapter::new().expect("a runway adapter");
        assert!(
            adapter.uses_router_credential(),
            "this adapter reads the per-call key, so it declares it"
        );
    }
}
