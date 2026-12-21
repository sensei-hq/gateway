use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use reqwest::Client;
use serde::Deserialize;

use crate::base::{build_client, error_from_response};
use kernel::adapters::capability::{ImageModel, Model};
use kernel::adapters::{AdapterRegistry, RegisterInto};
use kernel::types::config::RouterConfig;
use kernel::types::error::GatewayError;
use kernel::types::io::{ImageRequest, ImageResponse};
use kernel::types::request::ImageResult;

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct StabilityJsonResponse {
    image: String,
    #[allow(dead_code)]
    seed: Option<u64>,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const BASE_URL: &str = "https://api.stability.ai/v2beta";

fn require_api_key(config: &RouterConfig) -> Result<String, GatewayError> {
    crate::base::require_api_key(config, "stability")
}

fn base_url(config: &RouterConfig) -> &str {
    crate::base::base_url_or(config, BASE_URL)
}

fn size_to_aspect_ratio(size: &Option<String>) -> &'static str {
    match size.as_deref() {
        Some("1792x1024") | Some("1024x576") => "16:9",
        Some("1024x1792") | Some("576x1024") => "9:16",
        Some("1024x1024") | None => "1:1",
        _ => "1:1",
    }
}

// ---------------------------------------------------------------------------
// StabilityAdapter
// ---------------------------------------------------------------------------

/// Adapter for Stability AI (Stable Diffusion 3.x) image generation.
///
/// Uses Bearer-token authentication and multipart form uploads.
pub struct StabilityAdapter {
    client: Client,
}

impl StabilityAdapter {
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
// Capability traits (see docs/design/adapter-capability-traits.md).
// Referenced by full path.
// ---------------------------------------------------------------------------

impl Model for StabilityAdapter {
    fn uses_router_credential(&self) -> bool {
        true
    }

    fn id(&self) -> &str {
        "stability"
    }
}

#[async_trait]
impl ImageModel for StabilityAdapter {
    async fn generate_image(
        &self,
        config: &RouterConfig,
        req: &ImageRequest,
    ) -> Result<ImageResponse, GatewayError> {
        let api_key = require_api_key(config)?;
        let model = req
            .model
            .clone()
            .ok_or_else(|| crate::base::missing_model_error("stability", "image"))?;
        let url_base = base_url(config);
        let aspect_ratio = size_to_aspect_ratio(&req.size);

        let form = reqwest::multipart::Form::new()
            .text("prompt", req.prompt.clone())
            .text("model", model.clone())
            .text("output_format", "png")
            .text("aspect_ratio", aspect_ratio.to_string());

        let url = format!("{url_base}/stable-image/generate/sd3");
        let mut http_req = self.client.post(&url).multipart(form).bearer_auth(&api_key);

        for (k, v) in &config.headers {
            http_req = http_req.header(k.as_str(), v.as_str());
        }

        let response = http_req.send().await?;
        let status = response.status();

        if !status.is_success() {
            return Err(error_from_response("stability", response).await);
        }

        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        let b64 = if content_type.starts_with("application/json") {
            let json_resp: StabilityJsonResponse =
                response
                    .json()
                    .await
                    .map_err(|e| GatewayError::ProviderError {
                        adapter: "stability".into(),
                        message: format!("failed to parse stability response: {e}"),
                        status: Some(status.as_u16()),
                    })?;
            json_resp.image
        } else {
            // image/* — raw bytes
            let bytes = response
                .bytes()
                .await
                .map_err(|e| GatewayError::ProviderError {
                    adapter: "stability".into(),
                    message: format!("failed to read image bytes: {e}"),
                    status: None,
                })?;
            STANDARD.encode(&bytes)
        };

        Ok(ImageResponse {
            images: vec![ImageResult {
                b64_json: Some(b64),
                url: None,
                revised_prompt: None,
            }],
            degraded: false,
        })
    }
}

#[async_trait]
impl RegisterInto for StabilityAdapter {
    async fn register_into(self: std::sync::Arc<Self>, reg: &AdapterRegistry) {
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
    fn stability_id_and_supports() {
        let adapter = StabilityAdapter::new().unwrap();
        assert_eq!(
            kernel::adapters::capability::Model::id(&adapter),
            "stability"
        );
    }

    #[test]
    fn map_size_to_aspect_ratio() {
        assert_eq!(size_to_aspect_ratio(&Some("1792x1024".to_string())), "16:9");
        assert_eq!(size_to_aspect_ratio(&Some("1024x576".to_string())), "16:9");
        assert_eq!(size_to_aspect_ratio(&Some("1024x1792".to_string())), "9:16");
        assert_eq!(size_to_aspect_ratio(&Some("576x1024".to_string())), "9:16");
        assert_eq!(size_to_aspect_ratio(&Some("1024x1024".to_string())), "1:1");
        assert_eq!(size_to_aspect_ratio(&None), "1:1");
        assert_eq!(size_to_aspect_ratio(&Some("512x512".to_string())), "1:1");
    }

    #[test]
    fn parse_stability_json_response() {
        let json = r#"{"image":"abc123","seed":42}"#;
        let resp: StabilityJsonResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.image, "abc123");
        assert_eq!(resp.seed, Some(42));
    }

    #[tokio::test]
    async fn generate_image_missing_api_key_returns_auth_error() {
        let adapter = StabilityAdapter::new().unwrap();
        let config = RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: "https://api.stability.ai/v2beta".to_string(),
            api_key_env: Some("__NONEXISTENT_STABILITY_KEY_FOR_TEST__".to_string()),
            api_key: None,
            bearer_token: None,
            enabled: true,
            timeout_ms: None,
            headers: std::collections::HashMap::new(),
        };
        let request = ImageRequest {
            model: None,
            prompt: "A cat".to_string(),
            size: None,
            quality: None,
            style: None,
            n: 1,
        };

        let result = adapter.generate_image(&config, &request).await;
        assert!(result.is_err());

        let err = result.unwrap_err();
        assert!(
            matches!(err, GatewayError::Authentication { .. }),
            "expected Authentication error, got: {err:?}",
        );
    }

    // gh#207: no baked-in fallback model — a call with no `model` is a
    // clear `InvalidRequest`. The keyed config passes the auth check so
    // the model check fires pre-network.

    #[tokio::test]
    async fn image_without_model_is_invalid_request() {
        let adapter = StabilityAdapter::new().unwrap();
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
                assert!(
                    message.contains("stability"),
                    "names the adapter: {message}"
                );
                assert!(message.contains("model"), "names the fix: {message}");
            }
            other => panic!("expected InvalidRequest missing-model error, got: {other:?}"),
        }
    }

    #[test]
    fn stability_presents_router_credentials() {
        use kernel::adapters::capability::Model as _;
        let adapter = StabilityAdapter::new().expect("a stability adapter");
        assert!(
            adapter.uses_router_credential(),
            "this adapter reads the per-call key, so it declares it"
        );
    }
}
