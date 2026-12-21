use std::pin::Pin;

use async_trait::async_trait;
use futures::Stream;
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::base::{build_client, error_from_response, resolve_api_key};
use crate::openai_compat;
use kernel::types::config::RouterConfig;
use kernel::types::error::GatewayError;
use kernel::types::io::{ChatRequest, ChatResponse, ImageRequest, ImageResponse};
use kernel::types::request::{ImageResult, StreamChunk};

// ---------------------------------------------------------------------------
// Wire types — image generation (OpenAI-compatible)
//
// The chat / streaming wire types + helpers live in the shared
// `openai_compat` module (this adapter delegates its `ChatModel` methods
// there). Only the image-generation surface keeps its wire types here.
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct ImageGenerateRequest {
    model: String,
    prompt: String,
    n: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ImageGenerateResponse {
    data: Vec<ImageData>,
}

#[derive(Debug, Deserialize)]
struct ImageData {
    url: Option<String>,
    b64_json: Option<String>,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const BASE_URL: &str = "https://api.together.xyz";

fn require_api_key(config: &RouterConfig) -> Result<String, GatewayError> {
    resolve_api_key(config).ok_or_else(|| GatewayError::Authentication {
        adapter: "together".into(),
        message: "missing API key — set the env var specified in api_key_env".into(),
    })
}

fn base_url(config: &RouterConfig) -> &str {
    let url = config.url.trim_end_matches('/');
    if url.is_empty() { BASE_URL } else { url }
}

// ---------------------------------------------------------------------------
// TogetherAdapter
// ---------------------------------------------------------------------------

/// Adapter for Together AI — supports both TextChat and ImageGenerate.
///
/// Uses Bearer-token authentication. OpenAI-compatible API format.
pub struct TogetherAdapter {
    client: Client,
}

impl TogetherAdapter {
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
// Capability traits. Traits + RegisterInto referenced by full path.
// ---------------------------------------------------------------------------

impl kernel::adapters::capability::Model for TogetherAdapter {
    fn uses_router_credential(&self) -> bool {
        true
    }

    fn id(&self) -> &str {
        "together"
    }
}

#[async_trait]
impl kernel::adapters::capability::ChatModel for TogetherAdapter {
    async fn chat(
        &self,
        config: &RouterConfig,
        req: &ChatRequest,
    ) -> Result<ChatResponse, GatewayError> {
        // Together requires a key: a missing one short-circuits to an
        // Authentication error before any request is built. The shared
        // core treats the key as optional (local providers need none), so
        // the contract is enforced here, mirroring the OpenAI adapter.
        require_api_key(config)?;
        openai_compat::chat(&self.client, base_url(config), "together", config, req).await
    }

    async fn chat_stream(
        &self,
        config: &RouterConfig,
        req: &ChatRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamChunk, GatewayError>> + Send>>, GatewayError>
    {
        require_api_key(config)?;
        openai_compat::chat_stream(base_url(config), "together", config, req).await
    }
}

#[async_trait]
impl kernel::adapters::capability::ImageModel for TogetherAdapter {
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
            .ok_or_else(|| crate::base::missing_model_error("together", "image"))?;

        let body = ImageGenerateRequest {
            model,
            prompt: req.prompt.clone(),
            n: req.n,
            size: req.size.clone().or_else(|| Some("1024x1024".to_string())),
        };

        let url = format!("{url_base}/v1/images/generations");
        let mut http_req = self.client.post(&url).json(&body).bearer_auth(&api_key);

        for (k, v) in &config.headers {
            http_req = http_req.header(k.as_str(), v.as_str());
        }

        let response = http_req.send().await?;
        let status = response.status();

        if !status.is_success() {
            return Err(error_from_response("together", response).await);
        }

        let image_resp: ImageGenerateResponse =
            response
                .json()
                .await
                .map_err(|e| GatewayError::ProviderError {
                    adapter: "together".into(),
                    message: format!("failed to parse image response: {e}"),
                    status: Some(status.as_u16()),
                })?;

        let images: Vec<ImageResult> = image_resp
            .data
            .into_iter()
            .map(|d| ImageResult {
                url: d.url,
                b64_json: d.b64_json,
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
impl kernel::adapters::RegisterInto for TogetherAdapter {
    async fn register_into(self: std::sync::Arc<Self>, reg: &kernel::adapters::AdapterRegistry) {
        reg.register_chat(self.clone()).await;
        reg.register_image(self).await;
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use kernel::types::request::{Message, MessageRole};

    #[test]
    fn together_id_and_supports() {
        let adapter = TogetherAdapter::new().unwrap();
        assert_eq!(
            kernel::adapters::capability::Model::id(&adapter),
            "together"
        );
    }

    #[test]
    fn together_capability_model_id() {
        // Typed-trait identity mirrors the legacy `id()` above via full path,
        // using the capability `Model::id`.
        let adapter = TogetherAdapter::new().unwrap();
        assert_eq!(
            kernel::adapters::capability::Model::id(&adapter),
            "together"
        );
    }

    #[test]
    fn build_image_request() {
        let body = ImageGenerateRequest {
            model: "black-forest-labs/FLUX.1-schnell-Free".to_string(),
            prompt: "A sunset over mountains".to_string(),
            n: 1,
            size: Some("1024x1024".to_string()),
        };

        let json = serde_json::to_value(&body).unwrap();

        assert_eq!(json["model"], "black-forest-labs/FLUX.1-schnell-Free");
        assert_eq!(json["prompt"], "A sunset over mountains");
        assert_eq!(json["n"], 1);
        assert_eq!(json["size"], "1024x1024");
    }

    #[test]
    fn parse_image_response() {
        let json = r#"{
            "data": [
                {"url": "https://together.ai/output/image1.png"}
            ]
        }"#;

        let resp: ImageGenerateResponse = serde_json::from_str(json).unwrap();

        assert_eq!(resp.data.len(), 1);
        assert_eq!(
            resp.data[0].url.as_deref(),
            Some("https://together.ai/output/image1.png"),
        );
    }

    #[tokio::test]
    async fn missing_api_key_returns_auth_error() {
        use kernel::adapters::capability::ChatModel;
        let adapter = TogetherAdapter::new().unwrap();
        let config = RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: "https://api.together.xyz/v1".to_string(),
            api_key_env: Some("__NONEXISTENT_TOGETHER_KEY_FOR_TEST__".to_string()),
            api_key: None,
            bearer_token: None,
            enabled: true,
            timeout_ms: None,
            headers: std::collections::HashMap::new(),
        };
        let req = kernel::types::io::ChatRequest {
            model: None,
            messages: vec![Message::text(MessageRole::User, "Hello".to_string())],
            system: None,
            max_tokens: Some(64),
            temperature: None,
            tools: Vec::new(),
            response_format: None,
            tool_choice: None,
            top_p: None,
            stop: Vec::new(),
            seed: None,
            cacheable: false,
            thinking: None,
        };

        let result = adapter.chat(&config, &req).await;
        assert!(result.is_err());

        let err = result.unwrap_err();
        assert!(
            matches!(err, GatewayError::Authentication { .. }),
            "expected Authentication error, got: {err:?}",
        );
    }

    // gh#207: no baked-in fallback models — a call with no `model` is a
    // clear `InvalidRequest` (chat/image classes are distinct). The keyed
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
                assert!(message.contains("together"), "names the adapter: {message}");
                assert!(message.contains("model"), "names the fix: {message}");
            }
            other => panic!("expected InvalidRequest missing-model error, got: {other:?}"),
        }
    }

    fn none_chat() -> ChatRequest {
        ChatRequest {
            model: None,
            messages: vec![Message::text(MessageRole::User, "Hello".to_string())],
            system: None,
            max_tokens: Some(64),
            temperature: None,
            tools: Vec::new(),
            response_format: None,
            tool_choice: None,
            top_p: None,
            stop: Vec::new(),
            seed: None,
            cacheable: false,
            thinking: None,
        }
    }

    #[tokio::test]
    async fn chat_without_model_is_invalid_request() {
        use kernel::adapters::capability::ChatModel;
        let adapter = TogetherAdapter::new().unwrap();
        let err = adapter
            .chat(&keyed_config(), &none_chat())
            .await
            .unwrap_err();
        assert_missing_model(&err);
    }

    #[tokio::test]
    async fn chat_stream_without_model_is_invalid_request() {
        use kernel::adapters::capability::ChatModel;
        let adapter = TogetherAdapter::new().unwrap();
        let err = match adapter.chat_stream(&keyed_config(), &none_chat()).await {
            Err(e) => e,
            Ok(_) => panic!("expected InvalidRequest, got Ok"),
        };
        assert_missing_model(&err);
    }

    #[tokio::test]
    async fn image_without_model_is_invalid_request() {
        use kernel::adapters::capability::ImageModel;
        let adapter = TogetherAdapter::new().unwrap();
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

    #[test]
    fn together_presents_router_credentials() {
        use kernel::adapters::capability::Model as _;
        let adapter = TogetherAdapter::new().expect("a together adapter");
        assert!(
            adapter.uses_router_credential(),
            "this adapter reads the per-call key, so it declares it"
        );
    }
}
