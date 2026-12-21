use std::pin::Pin;

use async_trait::async_trait;
use futures::Stream;
use reqwest::Client;

use crate::base::build_client;
use crate::openai_compat;
use kernel::types::config::RouterConfig;
use kernel::types::error::GatewayError;
use kernel::types::io::{ChatRequest, ChatResponse, EmbedRequest, EmbedResponse};
use kernel::types::request::StreamChunk;

/// Default base URL — Hugging Face's OpenAI-compatible Inference **router**
/// (multi-provider, serverless, pay-as-you-go). Override via `RouterConfig.url`
/// to target a dedicated HF **Inference Endpoint** (same wire format).
const BASE_URL: &str = "https://router.huggingface.co/v1";

/// Adapter for the Hugging Face Inference router (`router.huggingface.co/v1`) —
/// an OpenAI-compatible endpoint authenticated with a bearer HF token and
/// metered pay-as-you-go. Chat, streaming, tool-calling, and embeddings all
/// ride the shared [`openai_compat`] core.
///
/// Embeddings depend on the target model/provider exposing `/v1/embeddings`;
/// models without it return a provider error at call time.
pub struct HuggingFaceAdapter {
    client: Client,
}

impl HuggingFaceAdapter {
    pub fn new() -> Result<Self, GatewayError> {
        Ok(Self {
            client: crate::base::default_client()?,
        })
    }

    /// Build from config (honours `RouterConfig::timeout_ms`).
    pub fn from_config(config: &RouterConfig) -> Result<Self, GatewayError> {
        Ok(Self {
            client: build_client(config)?,
        })
    }
}

/// Resolve the base URL: operator-supplied `config.url`, else the router default.
fn base_url(config: &RouterConfig) -> &str {
    crate::base::base_url_or(config, BASE_URL)
}

/// HF requires a token — fail before any network I/O when none is present.
fn require_api_key(config: &RouterConfig) -> Result<String, GatewayError> {
    crate::base::require_api_key(config, "huggingface")
}

impl kernel::adapters::capability::Model for HuggingFaceAdapter {
    fn uses_router_credential(&self) -> bool {
        true
    }

    fn id(&self) -> &str {
        "huggingface"
    }
}

#[async_trait]
impl kernel::adapters::capability::ChatModel for HuggingFaceAdapter {
    async fn chat(
        &self,
        config: &RouterConfig,
        req: &ChatRequest,
    ) -> Result<ChatResponse, GatewayError> {
        require_api_key(config)?;
        openai_compat::chat(&self.client, base_url(config), "huggingface", config, req).await
    }

    async fn chat_stream(
        &self,
        config: &RouterConfig,
        req: &ChatRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamChunk, GatewayError>> + Send>>, GatewayError>
    {
        require_api_key(config)?;
        openai_compat::chat_stream(base_url(config), "huggingface", config, req).await
    }
}

#[async_trait]
impl kernel::adapters::capability::EmbedModel for HuggingFaceAdapter {
    async fn embed(
        &self,
        config: &RouterConfig,
        req: &EmbedRequest,
    ) -> Result<EmbedResponse, GatewayError> {
        require_api_key(config)?;
        openai_compat::embed(&self.client, base_url(config), "huggingface", config, req).await
    }
}

#[async_trait]
impl kernel::adapters::RegisterInto for HuggingFaceAdapter {
    async fn register_into(self: std::sync::Arc<Self>, reg: &kernel::adapters::AdapterRegistry) {
        reg.register_chat(self.clone()).await;
        reg.register_embed(self).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(url: &str, key: Option<&str>) -> RouterConfig {
        RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: url.to_string(),
            api_key_env: None,
            api_key: key.map(Into::into),
            bearer_token: None,
            enabled: true,
            timeout_ms: None,
            headers: HashMap::new(),
        }
    }

    #[test]
    fn huggingface_id() {
        let a = HuggingFaceAdapter::new().unwrap();
        assert_eq!(kernel::adapters::capability::Model::id(&a), "huggingface");
    }

    #[test]
    fn base_url_defaults_to_router_and_honours_override() {
        assert_eq!(base_url(&cfg("", None)), BASE_URL);
        assert_eq!(
            base_url(&cfg("https://my-endpoint.hf.space/v1/", None)),
            "https://my-endpoint.hf.space/v1"
        );
    }

    #[tokio::test]
    async fn chat_missing_api_key_returns_auth_error() {
        use kernel::adapters::capability::ChatModel;
        let a = HuggingFaceAdapter::new().unwrap();
        let req = ChatRequest {
            model: Some("meta-llama/Llama-3.3-70B-Instruct".into()),
            messages: Vec::new(),
            system: None,
            max_tokens: None,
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
        let err = a
            .chat(&cfg("http://localhost", None), &req)
            .await
            .unwrap_err();
        assert!(matches!(err, GatewayError::Authentication { .. }));
    }

    #[tokio::test]
    async fn embed_missing_api_key_returns_auth_error() {
        use kernel::adapters::capability::EmbedModel;
        let a = HuggingFaceAdapter::new().unwrap();
        let req = EmbedRequest {
            model: Some("BAAI/bge-small-en-v1.5".into()),
            texts: vec!["hi".into()],
        };
        let err = a
            .embed(&cfg("http://localhost", None), &req)
            .await
            .unwrap_err();
        assert!(matches!(err, GatewayError::Authentication { .. }));
    }

    // gh#207: no baked-in fallback model (HF has no universal default —
    // thousands of models) — a call with no `model` is a clear
    // `InvalidRequest`. A wrong-class default here was the Llama chat id.

    fn keyed_cfg() -> RouterConfig {
        cfg("http://127.0.0.1:9", Some("test-key"))
    }

    fn assert_missing_model(err: &GatewayError) {
        match err {
            GatewayError::InvalidRequest { message } => {
                assert!(
                    message.contains("huggingface"),
                    "names the adapter: {message}"
                );
                assert!(message.contains("model"), "names the fix: {message}");
            }
            other => panic!("expected InvalidRequest missing-model error, got: {other:?}"),
        }
    }

    fn none_chat() -> ChatRequest {
        ChatRequest {
            model: None,
            messages: Vec::new(),
            system: None,
            max_tokens: None,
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
        let a = HuggingFaceAdapter::new().unwrap();
        let err = a.chat(&keyed_cfg(), &none_chat()).await.unwrap_err();
        assert_missing_model(&err);
    }

    #[tokio::test]
    async fn chat_stream_without_model_is_invalid_request() {
        use kernel::adapters::capability::ChatModel;
        let a = HuggingFaceAdapter::new().unwrap();
        let err = match a.chat_stream(&keyed_cfg(), &none_chat()).await {
            Err(e) => e,
            Ok(_) => panic!("expected InvalidRequest, got Ok"),
        };
        assert_missing_model(&err);
    }

    #[tokio::test]
    async fn embed_without_model_is_invalid_request() {
        use kernel::adapters::capability::EmbedModel;
        let a = HuggingFaceAdapter::new().unwrap();
        let req = EmbedRequest {
            model: None,
            texts: vec!["hi".into()],
        };
        let err = a.embed(&keyed_cfg(), &req).await.unwrap_err();
        assert_missing_model(&err);
    }

    #[test]
    fn huggingface_presents_router_credentials() {
        use kernel::adapters::capability::Model as _;
        let adapter = HuggingFaceAdapter::new().expect("a huggingface adapter");
        assert!(
            adapter.uses_router_credential(),
            "this adapter reads the per-call key, so it declares it"
        );
    }
}
