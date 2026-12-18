//! Canonical OpenAI-compatible chat / embed / streaming core.
//!
//! Every OpenAI-compatible cloud adapter (openai, ollama, grok,
//! together, huggingface, …) speaks the same `/v1/chat/completions` and
//! `/v1/embeddings` wire format. Rather than re-declare the wire types
//! and request/response plumbing in each adapter, this module owns the
//! full-featured variant once (tools + multimodal + streaming-with-tools)
//! and exposes three `pub(crate)` entry points — `chat`, `chat_stream`,
//! and `embed` — that speak the gateway's typed
//! [`io`](kernel::types::io) request/response structs and encapsulate the
//! HTTP.
//!
//! Adapters keep their own `struct`, `Model::id`, base-url consts, and any
//! non-OpenAI-compat capabilities (image / audio); their
//! `ChatModel`/`EmbedModel` methods become thin delegations to the entry
//! points here. There is no default model: the request must pin one
//! (the gateway injects it from config/chain), else the entry points
//! return `missing_model_error`. See `docs/design/hf-inference-adapter.md` §3.

use std::collections::{BTreeMap, VecDeque};
use std::pin::Pin;

use futures::Stream;
use futures::stream::StreamExt;
use reqwest::Client;

use crate::base::{
    JsonEndpoint, bounded_stream, build_streaming_client, error_from_response, http_json,
    resolve_api_key, resolve_timeout,
};
use kernel::types::config::RouterConfig;
use kernel::types::error::GatewayError;
use kernel::types::io::{ChatRequest, ChatResponse, FinishReason};
use kernel::types::request::{StreamChunk, ToolCall};

mod convert;
use convert::{
    ChatCompletionResponse, EmbedRequest, EmbedResponse, OpenAiStreamState,
    build_chat_completion_request, cache_thinking_loss, from_openai_tool_call,
    process_stream_bytes, usage_from_response,
};

/// Boxed streaming type shared by the capability traits.
pub(crate) type ChunkStream = Pin<Box<dyn Stream<Item = Result<StreamChunk, GatewayError>> + Send>>;

/// Adapter label used in error mapping on the streaming path (the
/// non-streaming path routes errors through [`http_json`], which labels
/// them `"http"`). The concrete adapter id isn't threaded through the
/// shared core, so this is a generic placeholder — no test asserts on it.
const ADAPTER: &str = "openai_compat";

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

/// Non-streaming chat completion against `{base_url}/v1/chat/completions`.
///
/// Model = `req.model` (required: no baked-in fallback, gh#207).
/// `adapter` names the caller in the missing-model error. Auth = bearer
/// from [`resolve_api_key`] (omitted when absent, e.g. local Ollama)
/// plus any `cfg.headers`. Forwards tools + multimodal attachments and
/// parses content + tool_calls + usage back out.
pub(crate) async fn chat(
    client: &Client,
    base_url: &str,
    adapter: &str,
    cfg: &RouterConfig,
    req: &ChatRequest,
) -> Result<ChatResponse, GatewayError> {
    let api_key = resolve_api_key(cfg);
    let model = req
        .model
        .clone()
        .ok_or_else(|| crate::base::missing_model_error(adapter, "chat"))?;

    let body = build_chat_completion_request(req, model.clone(), false);

    let resp: ChatCompletionResponse = http_json(
        client,
        JsonEndpoint {
            base_url,
            path: "/v1/chat/completions",
            api_key: api_key.as_deref(),
            extra_headers: &cfg.headers,
        },
        &body,
    )
    .await?;

    let first = resp.choices.first();
    let content = first.and_then(|c| c.message.content.clone());
    let tool_calls: Vec<ToolCall> = first
        .and_then(|c| c.message.tool_calls.as_ref())
        .map(|tcs| tcs.iter().map(from_openai_tool_call).collect())
        .unwrap_or_default();
    let usage = usage_from_response(&resp.usage);
    // gh#202: normalise the wire `finish_reason` (`stop`/`length`/
    // `tool_calls`/`content_filter`) so non-streaming callers can tell a
    // complete answer from a truncation.
    let finish_reason = FinishReason::classify(
        first.and_then(|c| c.finish_reason.as_deref()),
        !tool_calls.is_empty(),
    );

    Ok(ChatResponse {
        content,
        tool_calls,
        usage,
        model: Some(model),
        finish_reason,
        // gh#203: a requested budget-thinking mode has no wire
        // equivalent here — the reply is complete, but the loss is
        // recorded rather than silently dropped.
        degraded: cache_thinking_loss(req),
    })
}

/// Streaming chat completion. Same request-building as [`chat`] with
/// `stream: true`; parses the SSE `data:` frames into [`StreamChunk`]s,
/// accumulating fragmented tool-call arguments per index and emitting the
/// assembled calls on the terminal `finish_reason` chunk.
///
/// Streams run on a per-call streaming client (gh#194): the resolved
/// `timeout_ms` bounds connect, the wait for the first byte, and the gap
/// between chunks — never the whole stream, which a total deadline would
/// cut mid-generation. The construction-time client callers pass to the
/// unary [`chat`]/[`embed`] entry points stays for those paths.
pub(crate) async fn chat_stream(
    base_url: &str,
    adapter: &str,
    cfg: &RouterConfig,
    req: &ChatRequest,
) -> Result<ChunkStream, GatewayError> {
    let api_key = resolve_api_key(cfg);
    let model = req
        .model
        .clone()
        .ok_or_else(|| crate::base::missing_model_error(adapter, "chat"))?;

    // NOTE (gh#203): streamed chunks carry no capability-loss channel,
    // so a requested budget-thinking mode is unhonoured here without a
    // degraded marker. The unary `chat` path records it.
    let body = build_chat_completion_request(req, model.clone(), true);

    let timeout = resolve_timeout(cfg);
    let client = build_streaming_client(cfg)?;
    let url = format!("{}/v1/chat/completions", base_url.trim_end_matches('/'));
    let mut request = client.post(&url).json(&body);
    if let Some(key) = &api_key {
        request = request.bearer_auth(key);
    }
    for (k, v) in &cfg.headers {
        request = request.header(k.as_str(), v.as_str());
    }

    let response = tokio::time::timeout(timeout, request.send())
        .await
        .map_err(|_| GatewayError::Timeout {
            adapter: ADAPTER.into(),
            model: model.clone(),
            duration_ms: timeout.as_millis() as u64,
        })??;
    let status = response.status();

    if !status.is_success() {
        return Err(error_from_response(ADAPTER, response).await);
    }

    let byte_stream: Pin<Box<dyn Stream<Item = _> + Send>> = Box::pin(response.bytes_stream());
    let initial = OpenAiStreamState {
        byte_stream,
        line_buf: String::new(),
        tool_calls: BTreeMap::new(),
        pending: VecDeque::new(),
        eof: false,
    };

    let stream = futures::stream::unfold(initial, |mut state| async move {
        loop {
            if let Some(item) = state.pending.pop_front() {
                return Some((item, state));
            }
            if state.eof {
                return None;
            }
            match state.byte_stream.next().await {
                Some(Ok(bytes)) => process_stream_bytes(&mut state, &bytes),
                Some(Err(e)) => {
                    state.pending.push_back(Err(GatewayError::ProviderError {
                        adapter: ADAPTER.into(),
                        message: format!("{ADAPTER} stream error: {e}"),
                        status: None,
                    }));
                    state.eof = true;
                }
                None => state.eof = true,
            }
        }
    });

    Ok(bounded_stream(Box::pin(stream), timeout, ADAPTER, &model))
}

/// Batch embeddings against `{base_url}/v1/embeddings`.
///
/// Model = `req.model` (required: no baked-in fallback, gh#207).
/// `adapter` names the caller in the missing-model error. Auth = bearer
/// from [`resolve_api_key`] (omitted when absent) plus any `cfg.headers`.
pub(crate) async fn embed(
    client: &Client,
    base_url: &str,
    adapter: &str,
    cfg: &RouterConfig,
    req: &kernel::types::io::EmbedRequest,
) -> Result<kernel::types::io::EmbedResponse, GatewayError> {
    let api_key = resolve_api_key(cfg);
    let model = req
        .model
        .clone()
        .ok_or_else(|| crate::base::missing_model_error(adapter, "embed"))?;

    let body = EmbedRequest {
        model,
        input: req.texts.clone(),
    };

    let resp: EmbedResponse = http_json(
        client,
        JsonEndpoint {
            base_url,
            path: "/v1/embeddings",
            api_key: api_key.as_deref(),
            extra_headers: &cfg.headers,
        },
        &body,
    )
    .await?;

    let embeddings: Vec<Vec<f32>> = resp.data.into_iter().map(|d| d.embedding).collect();
    let usage = usage_from_response(&resp.usage);

    Ok(kernel::types::io::EmbedResponse {
        embeddings,
        usage,
        degraded: false,
    })
}

/// Generate the standard OpenAI-compatible [`ChatModel`](kernel::adapters::capability::ChatModel)
/// impl for an adapter whose `chat`/`chat_stream` just require an API key then delegate to
/// `chat`/`chat_stream` — the "thin delegation" contract described in
/// this module's header. The adapter must have a `client: reqwest::Client` field.
/// The request must pin a model (gh#207: no baked-in fallback); `$name`
/// names the adapter in the missing-model and missing-key errors.
///
/// - `$adapter` — the adapter type.
/// - `name = $name` — adapter name for the `Authentication` error when the key is missing.
///
/// ```ignore
/// crate::impl_openai_compat_chat!(OpenAIAdapter, name = "openai");
/// ```
#[macro_export]
macro_rules! impl_openai_compat_chat {
    ($adapter:ty, name = $name:literal) => {
        #[async_trait::async_trait]
        impl kernel::adapters::capability::ChatModel for $adapter {
            async fn chat(
                &self,
                config: &kernel::types::config::RouterConfig,
                req: &kernel::types::io::ChatRequest,
            ) -> ::std::result::Result<
                kernel::types::io::ChatResponse,
                kernel::types::error::GatewayError,
            > {
                // Require a key up front (the shared core treats it as optional, since local
                // providers need none); a missing one short-circuits to Authentication.
                $crate::base::require_api_key(config, $name)?;
                $crate::openai_compat::chat(&self.client, &config.url, $name, config, req).await
            }

            async fn chat_stream(
                &self,
                config: &kernel::types::config::RouterConfig,
                req: &kernel::types::io::ChatRequest,
            ) -> ::std::result::Result<
                ::std::pin::Pin<
                    Box<
                        dyn futures::Stream<
                                Item = ::std::result::Result<
                                    kernel::types::request::StreamChunk,
                                    kernel::types::error::GatewayError,
                                >,
                            > + Send,
                    >,
                >,
                kernel::types::error::GatewayError,
            > {
                $crate::base::require_api_key(config, $name)?;
                $crate::openai_compat::chat_stream(&config.url, $name, config, req).await
            }
        }
    };
}
