//! Capability-segregated adapter traits. Each provider implements only
//! the traits for capabilities it supports; the registry stores one map
//! per capability. See `docs/design/adapter-capability-traits.md`.

use std::pin::Pin;

use async_trait::async_trait;
use futures::Stream;

use crate::types::config::RouterConfig;
use crate::types::error::GatewayError;
use crate::types::io::{
    ChatRequest, ChatResponse, DecisionRequest, DecisionResponse, EmbedRequest, EmbedResponse,
    ImageRequest, ImageResponse, RerankRequest, RerankResponse, SttRequest, SttResponse,
    TtsRequest, TtsResponse, VideoRequest, VideoResponse,
};
use crate::types::request::StreamChunk;

/// Identity shared by every adapter regardless of capability.
pub trait Model: Send + Sync {
    fn id(&self) -> &str;
    /// Whether this adapter authenticates with the key on the per-call
    /// `RouterConfig` the engine hands it (resolved from `bearer_token`,
    /// then `api_key`, then `api_key_env`). The engine hands a per-request
    /// credential only to adapters that return `true`, and refuses it for
    /// every other adapter instead of dropping it (gh#240). Defaults to
    /// `false`: an adapter that authenticates another way, or not at all,
    /// needs no override.
    fn uses_router_credential(&self) -> bool {
        false
    }
}

type ChunkStream = Pin<Box<dyn Stream<Item = Result<StreamChunk, GatewayError>> + Send>>;

#[async_trait]
pub trait ChatModel: Model {
    async fn chat(
        &self,
        cfg: &RouterConfig,
        req: &ChatRequest,
    ) -> Result<ChatResponse, GatewayError>;

    /// Opt-in streaming. Providers that stream override this; the rest
    /// inherit `Unsupported`.
    async fn chat_stream(
        &self,
        _cfg: &RouterConfig,
        _req: &ChatRequest,
    ) -> Result<ChunkStream, GatewayError> {
        Err(GatewayError::Unsupported {
            adapter: self.id().to_string(),
            what: "streaming".into(),
        })
    }
}

#[async_trait]
pub trait EmbedModel: Model {
    async fn embed(
        &self,
        cfg: &RouterConfig,
        req: &EmbedRequest,
    ) -> Result<EmbedResponse, GatewayError>;
}

#[async_trait]
pub trait SttModel: Model {
    async fn transcribe(
        &self,
        cfg: &RouterConfig,
        req: &SttRequest,
    ) -> Result<SttResponse, GatewayError>;
}

#[async_trait]
pub trait TtsModel: Model {
    async fn speak(
        &self,
        cfg: &RouterConfig,
        req: &TtsRequest,
    ) -> Result<TtsResponse, GatewayError>;
}

#[async_trait]
pub trait ImageModel: Model {
    async fn generate_image(
        &self,
        cfg: &RouterConfig,
        req: &ImageRequest,
    ) -> Result<ImageResponse, GatewayError>;
}

#[async_trait]
pub trait VideoModel: Model {
    async fn generate_video(
        &self,
        cfg: &RouterConfig,
        req: &VideoRequest,
    ) -> Result<VideoResponse, GatewayError>;
}

/// System One decision models (gh#72): typed questions about one shared state,
/// answered with probabilities. Non-streaming by contract — there is no
/// `decide_stream`, and the engine's streaming path refuses this capability.
#[async_trait]
pub trait DecisionModel: Model {
    async fn decide(
        &self,
        cfg: &RouterConfig,
        req: &DecisionRequest,
    ) -> Result<DecisionResponse, GatewayError>;
}

/// Text reranking models (gh#208): score candidate documents against a
/// query, returned best-first as ranked input indices with relevance
/// scores. Non-streaming by contract — there is no `rerank_stream`, and
/// the engine's streaming path refuses this capability.
#[async_trait]
pub trait RerankModel: Model {
    async fn rerank(
        &self,
        cfg: &RouterConfig,
        req: &RerankRequest,
    ) -> Result<RerankResponse, GatewayError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Plain;
    impl Model for Plain {
        fn id(&self) -> &str {
            "plain"
        }
    }

    struct Declaring;
    impl Model for Declaring {
        fn id(&self) -> &str {
            "declaring"
        }
        fn uses_router_credential(&self) -> bool {
            true
        }
    }

    #[test]
    fn a_model_does_not_present_router_credentials_unless_it_says_so() {
        assert!(
            !Plain.uses_router_credential(),
            "the default is fail-closed: an adapter that ignores the config key \
             must never silently serve a caller-keyed attempt on ambient auth"
        );
        assert!(Declaring.uses_router_credential());
    }
}
