use super::credential::AttemptAuth;
use super::*;
use crate::adapters::ChatModel;
use crate::types::io::ChatRequest;
use crate::types::request::StreamChunk;

impl super::Gateway {
    /// Dispatch one attempt to the adapter registered for `router` + the
    /// request's capability, translating at the [`crate::dispatch`] boundary.
    ///
    /// `None` means no adapter is registered for this router+capability (or the
    /// capability has no dispatch route) — the caller treats it as a no-adapter
    /// miss and falls through to the next candidate. Reserved capabilities
    /// return `Some(Err(Unsupported))`. Exhaustive (no `_`) so a new
    /// `Capability` variant forces a routing decision here at compile time.
    ///
    /// The adapter is called with the config `auth` hands out for it, and an
    /// error leaves through [`AttemptAuth::sanitize`] (gh#240).
    pub(super) async fn dispatch_capability(
        &self,
        request: &InferenceRequest,
        router: &str,
        model: Option<String>,
        auth: &AttemptAuth<'_>,
    ) -> Option<Result<InferenceResponse, GatewayError>> {
        // gh#39: this exhaustive 7-way match intentionally has no `_` arm —
        // it's a compile-time routing guarantee that every `Capability`
        // variant is handled. The qlty complexity smell here is accepted,
        // not contorted into sub-functions.
        let outcome = match request.capability {
            Capability::TextChat | Capability::TextComplete => {
                match self.adapters.chat(router).await {
                    Some(m) => Some(
                        match (to_chat_request(request, model), auth.for_adapter(&*m)) {
                            (Ok(r), Ok(cfg)) => m.chat(cfg, &r).await.map(from_chat_response),
                            (Err(e), _) | (Ok(_), Err(e)) => Err(e),
                        },
                    ),
                    None => None,
                }
            }
            Capability::TextEmbed => match self.adapters.embed(router).await {
                Some(m) => Some(
                    match (to_embed_request(request, model), auth.for_adapter(&*m)) {
                        (Ok(r), Ok(cfg)) => m.embed(cfg, &r).await.map(from_embed_response),
                        (Err(e), _) | (Ok(_), Err(e)) => Err(e),
                    },
                ),
                None => None,
            },
            Capability::AudioTranscribe => match self.adapters.stt(router).await {
                Some(m) => Some(
                    match (to_stt_request(request, model), auth.for_adapter(&*m)) {
                        (Ok(r), Ok(cfg)) => m.transcribe(cfg, &r).await.map(from_stt_response),
                        (Err(e), _) | (Ok(_), Err(e)) => Err(e),
                    },
                ),
                None => None,
            },
            Capability::AudioGenerate => match self.adapters.tts(router).await {
                Some(m) => Some(
                    match (to_tts_request(request, model), auth.for_adapter(&*m)) {
                        (Ok(r), Ok(cfg)) => m.speak(cfg, &r).await.map(from_tts_response),
                        (Err(e), _) | (Ok(_), Err(e)) => Err(e),
                    },
                ),
                None => None,
            },
            Capability::ImageGenerate => match self.adapters.image(router).await {
                Some(m) => Some(
                    match (to_image_request(request, model), auth.for_adapter(&*m)) {
                        (Ok(r), Ok(cfg)) => {
                            m.generate_image(cfg, &r).await.map(from_image_response)
                        }
                        (Err(e), _) | (Ok(_), Err(e)) => Err(e),
                    },
                ),
                None => None,
            },
            Capability::VideoGenerate => match self.adapters.video(router).await {
                Some(m) => Some(
                    match (to_video_request(request, model), auth.for_adapter(&*m)) {
                        (Ok(r), Ok(cfg)) => {
                            m.generate_video(cfg, &r).await.map(from_video_response)
                        }
                        (Err(e), _) | (Ok(_), Err(e)) => Err(e),
                    },
                ),
                None => None,
            },
            Capability::Decision => match self.adapters.decision(router).await {
                Some(m) => Some(
                    match (to_decision_request(request, model), auth.for_adapter(&*m)) {
                        (Ok(r), Ok(cfg)) => m.decide(cfg, &r).await.map(from_decision_response),
                        (Err(e), _) | (Ok(_), Err(e)) => Err(e),
                    },
                ),
                None => None,
            },
            Capability::TextRerank => match self.adapters.rerank(router).await {
                Some(m) => Some(
                    match (to_rerank_request(request, model), auth.for_adapter(&*m)) {
                        (Ok(r), Ok(cfg)) => m.rerank(cfg, &r).await.map(from_rerank_response),
                        (Err(e), _) | (Ok(_), Err(e)) => Err(e),
                    },
                ),
                None => None,
            },
            // Deprecated capabilities (gh#208, see `Capability`) have no
            // payload / trait / dispatch route — surface an honest "not
            // supported" rather than the misleading "no adapter registered".
            Capability::TextModerate | Capability::ImageEdit | Capability::ImageAnalyze => {
                Some(Err(GatewayError::Unsupported {
                    adapter: router.to_string(),
                    what: format!("{:?} (deprecated capability)", request.capability),
                }))
            }
        };
        outcome.map(|result| result.map_err(|e| auth.sanitize(e)))
    }
}

/// Open one attempt's chat stream: the streaming counterpart of
/// [`Gateway::dispatch_capability`], and the only other place the engine calls
/// an adapter. A free function because the stream body that calls it is
/// `'static` and holds no `&Gateway`.
///
/// An error returned before the stream exists leaves through
/// [`AttemptAuth::sanitize`]. An error a chunk carries once the stream is
/// running does not pass through here.
pub(super) async fn dispatch_chat_stream(
    adapter: &dyn ChatModel,
    auth: &AttemptAuth<'_>,
    request: &ChatRequest,
) -> Result<
    std::pin::Pin<Box<dyn futures::Stream<Item = Result<StreamChunk, GatewayError>> + Send>>,
    GatewayError,
> {
    let opened = match auth.for_adapter(adapter) {
        Ok(cfg) => adapter.chat_stream(cfg, request).await,
        Err(e) => Err(e),
    };
    opened.map_err(|e| auth.sanitize(e))
}
