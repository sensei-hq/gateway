use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::async_job::{JobConfig, poll_until_complete};
use crate::base::{build_client, error_from_response};
use kernel::types::config::RouterConfig;
use kernel::types::error::GatewayError;
use kernel::types::io::{ImageRequest, ImageResponse};
use kernel::types::request::ImageResult;

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct FluxImageRequest {
    prompt: String,
    width: u32,
    height: u32,
}

#[derive(Debug, Deserialize)]
struct FluxSubmitResponse {
    id: String,
}

#[derive(Debug, Deserialize)]
struct FluxPollResponse {
    status: String,
    result: Option<FluxResult>,
}

#[derive(Debug, Deserialize)]
struct FluxResult {
    sample: String,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const BASE_URL: &str = "https://api.bfl.ai/v1";

fn require_api_key(config: &RouterConfig) -> Result<String, GatewayError> {
    crate::base::require_api_key(config, "flux")
}

fn base_url(config: &RouterConfig) -> &str {
    crate::base::base_url_or(config, BASE_URL)
}

/// Parse "WIDTHxHEIGHT" into (width, height), defaulting to (1024, 1024).
fn parse_size(size: &Option<String>) -> (u32, u32) {
    size.as_deref()
        .and_then(|s| {
            let parts: Vec<&str> = s.split('x').collect();
            if parts.len() == 2 {
                let w = parts[0].parse::<u32>().ok()?;
                let h = parts[1].parse::<u32>().ok()?;
                Some((w, h))
            } else {
                None
            }
        })
        .unwrap_or((1024, 1024))
}

// ---------------------------------------------------------------------------
// FluxAdapter
// ---------------------------------------------------------------------------

/// Adapter for Black Forest Labs FLUX image generation.
///
/// Uses `x-key` header for authentication (not Bearer).
/// Async: submits a job, then polls for result.
pub struct FluxAdapter {
    client: Client,
}

impl FluxAdapter {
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

impl kernel::adapters::capability::Model for FluxAdapter {
    fn uses_router_credential(&self) -> bool {
        true
    }

    fn id(&self) -> &str {
        "flux"
    }
}

#[async_trait]
impl kernel::adapters::capability::ImageModel for FluxAdapter {
    async fn generate_image(
        &self,
        config: &RouterConfig,
        req: &ImageRequest,
    ) -> Result<ImageResponse, GatewayError> {
        let api_key = require_api_key(config)?;
        let model = req
            .model
            .clone()
            .ok_or_else(|| crate::base::missing_model_error("flux", "image"))?;
        let url_base = base_url(config);
        let (width, height) = parse_size(&req.size);

        let body = FluxImageRequest {
            prompt: req.prompt.clone(),
            width,
            height,
        };

        // 1. Submit job
        let submit_url = format!("{url_base}/{model}");
        let resp = self
            .client
            .post(&submit_url)
            .json(&body)
            .header("x-key", &api_key)
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            return Err(error_from_response("flux", resp).await);
        }

        let submit_resp: FluxSubmitResponse =
            resp.json().await.map_err(|e| GatewayError::ProviderError {
                adapter: "flux".into(),
                message: format!("failed to parse submit response: {e}"),
                status: Some(status.as_u16()),
            })?;

        // 2. Poll until ready
        let task_id = submit_resp.id;
        let poll_url = format!("{url_base}/get_result?id={task_id}");
        let job_config = JobConfig::from_config(config);
        let client = &self.client;
        let api_key_ref = &api_key;

        let final_result = poll_until_complete(&job_config, || async {
            let resp = client
                .get(&poll_url)
                .header("x-key", api_key_ref)
                .send()
                .await?;

            if !resp.status().is_success() {
                return Err(error_from_response("flux", resp).await);
            }

            let poll_resp: FluxPollResponse =
                resp.json().await.map_err(|e| GatewayError::ProviderError {
                    adapter: "flux".into(),
                    message: format!("failed to parse poll response: {e}"),
                    status: None,
                })?;

            match poll_resp.status.as_str() {
                "Ready" => Ok(Some(poll_resp)),
                "Error" | "Failed" => Err(GatewayError::ProviderError {
                    adapter: "flux".into(),
                    message: "FLUX task failed".to_string(),
                    status: None,
                }),
                _ => Ok(None), // Pending, Processing
            }
        })
        .await?;

        // 3. Extract sample URL
        let sample_url = final_result.result.map(|r| r.sample);

        Ok(ImageResponse {
            images: vec![ImageResult {
                url: sample_url,
                b64_json: None,
                revised_prompt: None,
            }],
            degraded: false,
        })
    }
}

#[async_trait]
impl kernel::adapters::RegisterInto for FluxAdapter {
    async fn register_into(self: std::sync::Arc<Self>, reg: &kernel::adapters::AdapterRegistry) {
        reg.register_image(self).await;
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flux_id_and_supports() {
        let adapter = FluxAdapter::new().unwrap();
        assert_eq!(kernel::adapters::capability::Model::id(&adapter), "flux");
    }

    #[test]
    fn flux_capability_model_id() {
        let adapter = FluxAdapter::new().unwrap();
        // Reference `Model::id` by full path
        // and the capability `Model` trait.
        assert_eq!(kernel::adapters::capability::Model::id(&adapter), "flux");
    }

    #[test]
    fn parse_size_to_dimensions() {
        assert_eq!(parse_size(&Some("1024x768".to_string())), (1024, 768));
        assert_eq!(parse_size(&Some("512x512".to_string())), (512, 512));
        assert_eq!(parse_size(&None), (1024, 1024));
        assert_eq!(parse_size(&Some("invalid".to_string())), (1024, 1024));
    }

    #[test]
    fn parse_flux_submit_response() {
        let json = r#"{"id":"abc-123-task"}"#;
        let resp: FluxSubmitResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.id, "abc-123-task");
    }

    #[test]
    fn parse_flux_result_ready() {
        let json = r#"{"status":"Ready","result":{"sample":"https://bfl.ai/output/image.png"}}"#;
        let resp: FluxPollResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.status, "Ready");
        let result = resp.result.unwrap();
        assert_eq!(result.sample, "https://bfl.ai/output/image.png");
    }

    // gh#207: no baked-in fallback model — a call with no `model` is a
    // clear `InvalidRequest`. The keyed config passes the auth check so
    // the model check fires pre-network.

    #[tokio::test]
    async fn image_without_model_is_invalid_request() {
        use kernel::adapters::capability::ImageModel;
        let adapter = FluxAdapter::new().unwrap();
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
        let req = ImageRequest {
            model: None,
            prompt: "A cat".into(),
            size: None,
            quality: None,
            style: None,
            n: 1,
        };
        let err = adapter.generate_image(&config, &req).await.unwrap_err();
        match err {
            GatewayError::InvalidRequest { message } => {
                assert!(message.contains("flux"), "names the adapter: {message}");
                assert!(message.contains("model"), "names the fix: {message}");
            }
            other => panic!("expected InvalidRequest missing-model error, got: {other:?}"),
        }
    }

    #[test]
    fn flux_presents_router_credentials() {
        use kernel::adapters::capability::Model as _;
        let adapter = FluxAdapter::new().expect("a flux adapter");
        assert!(
            adapter.uses_router_credential(),
            "this adapter reads the per-call key, so it declares it"
        );
    }
}
