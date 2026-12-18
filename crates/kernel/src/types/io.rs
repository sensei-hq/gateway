//! Capability-typed request/response structs used by the segregated
//! adapter traits. Internal to the gateway crate — the public API still
//! speaks `InferenceRequest`/`InferenceResponse`; the engine translates
//! at the boundary (see `crate::dispatch`).

use serde::{Deserialize, Serialize};

use super::cost::TokenUsage;
use super::request::{
    AudioFormat, ImageResult, Message, ResponseFormat, ThinkingConfig, ToolCall, ToolChoice,
    ToolDefinition, VideoResult,
};

/// Normalised finish reason for a completed chat turn (gh#202).
///
/// Non-streaming responses previously carried no stop information, so a
/// `max_tokens` truncation was indistinguishable from a complete answer.
/// Every vocabulary below is what the streaming path already emits for
/// each provider, folded onto this one set: a non-streaming caller sees
/// the same stop/length/tool_calls/content_filter language the stream
/// chunks carry. An unrecognised provider token maps to [`FinishReason::Other`] —
/// never to [`FinishReason::Stop`], so an unknown stop is never presented as a
/// complete answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// The model finished on its own (or on a stop sequence).
    Stop,
    /// The output hit the token cap and was cut off mid-answer.
    Length,
    /// The turn ended to emit tool calls.
    ToolCalls,
    /// The turn stopped on a content policy filter.
    ContentFilter,
    /// A provider stop token outside the normalised set (or an unknown one).
    Other,
}

impl FinishReason {
    /// Normalise one provider-native stop token onto this set. Matching is
    /// case-insensitive (Gemini's `STOP`/`MAX_TOKENS`, OpenAI's `stop`).
    pub fn from_provider_token(token: &str) -> Self {
        match token.to_ascii_lowercase().as_str() {
            // OpenAI `stop`, Anthropic/Bedrock `end_turn`/`stop_sequence`,
            // Gemini `STOP`.
            "stop" | "end_turn" | "stop_sequence" => Self::Stop,
            // OpenAI `length`, Anthropic/Bedrock `max_tokens`, Gemini `MAX_TOKENS`.
            "length" | "max_tokens" => Self::Length,
            // OpenAI `tool_calls`, Anthropic/Bedrock `tool_use`.
            "tool_calls" | "tool_use" => Self::ToolCalls,
            // OpenAI `content_filter`, Bedrock `content_filtered`, Gemini's
            // policy stops (`SAFETY`/`RECITATION`/`BLOCKLIST`/
            // `PROHIBITED_CONTENT`/`SPII`/`IMAGE_SAFETY`).
            "content_filter" | "content_filtered" | "safety" | "recitation" | "blocklist"
            | "prohibited_content" | "spii" | "image_safety" => Self::ContentFilter,
            // `pause_turn`/`refusal` (Anthropic), `guardrail_intervened`
            // (Bedrock), Gemini's `OTHER`/other candidates, anything new.
            _ => Self::Other,
        }
    }

    /// Classify a whole turn from its raw stop token and whether it ended
    /// with tool calls. Providers whose wire shape has no tool-call token
    /// (Gemini's `STOP` beside function-call parts, Bedrock's `end_turn`
    /// beside tool-use blocks) still classify as [`FinishReason::ToolCalls`] when calls
    /// are present. A missing token is `None` (unreported) unless tool
    /// calls prove the `ToolCalls` ending.
    pub fn classify(token: Option<&str>, has_tool_calls: bool) -> Option<Self> {
        if has_tool_calls {
            return Some(Self::ToolCalls);
        }
        token.map(Self::from_provider_token)
    }

    /// The wire spelling, for journaled/serialized forms that carry the
    /// reason as a plain string (e.g. the orchestrator's turn output).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Length => "length",
            Self::ToolCalls => "tool_calls",
            Self::ContentFilter => "content_filter",
            Self::Other => "other",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub model: Option<String>,
    pub messages: Vec<Message>,
    pub system: Option<String>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub tools: Vec<ToolDefinition>,
    /// Machine-readable output constraint (gh#97).
    pub response_format: Option<ResponseFormat>,
    /// Force / forbid / select tool calling this turn (gh#97).
    pub tool_choice: Option<ToolChoice>,
    /// Nucleus sampling (gh#97).
    pub top_p: Option<f32>,
    /// Stop sequences (gh#97).
    pub stop: Vec<String>,
    /// Deterministic seed (gh#97).
    pub seed: Option<u64>,
    /// Ask the provider to cache this request's prompt prefix (gh#203).
    /// Anthropic wires `cache_control`; providers without an equivalent
    /// ignore it but record the loss on [`ChatResponse::degraded`].
    pub cacheable: bool,
    /// Enable provider reasoning/thinking for this turn (gh#203). Each
    /// adapter wires the mode its provider speaks; an unhonoured mode
    /// is recorded on [`ChatResponse::degraded`].
    pub thinking: Option<ThinkingConfig>,
}

#[derive(Debug, Clone, Default)]
pub struct ChatResponse {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Option<TokenUsage>,
    pub model: Option<String>,
    /// Normalised finish reason (gh#202). `None` when the provider reported
    /// no stop token (e.g. degraded placeholder replies).
    pub finish_reason: Option<FinishReason>,
    /// `true` = a placeholder/degraded reply (e.g. the no-provider fallback), not a real provider result.
    /// Also the recorded capability loss (gh#203): when the request asked for
    /// prompt caching ([`ChatRequest::cacheable`]) or reasoning
    /// ([`ChatRequest::thinking`]) the adapter cannot honour, the reply is
    /// still complete but `degraded` is set so the loss is visible instead
    /// of silently dropped.
    pub degraded: bool,
}

#[derive(Debug, Clone)]
pub struct EmbedRequest {
    pub model: Option<String>,
    pub texts: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct EmbedResponse {
    pub embeddings: Vec<Vec<f32>>,
    pub usage: Option<TokenUsage>,
    /// `true` = a placeholder/degraded reply (e.g. the no-provider fallback), not a real provider result.
    pub degraded: bool,
}

#[derive(Debug, Clone)]
pub struct SttRequest {
    pub model: Option<String>,
    pub audio: Vec<u8>,
    pub language: Option<String>,
    pub format: String,
}

#[derive(Debug, Clone, Default)]
pub struct SttResponse {
    pub transcription: String,
    pub usage: Option<TokenUsage>,
    /// `true` = a placeholder/degraded reply (e.g. the no-provider fallback), not a real provider result.
    pub degraded: bool,
}

#[derive(Debug, Clone)]
pub struct TtsRequest {
    pub model: Option<String>,
    pub text: String,
    pub voice: Option<String>,
    pub speed: Option<f32>,
    pub output_format: AudioFormat,
}

#[derive(Debug, Clone, Default)]
pub struct TtsResponse {
    pub audio: Vec<u8>,
    /// `true` = a placeholder/degraded reply (e.g. the no-provider fallback), not a real provider result.
    pub degraded: bool,
}

#[derive(Debug, Clone)]
pub struct ImageRequest {
    pub model: Option<String>,
    pub prompt: String,
    pub size: Option<String>,
    pub quality: Option<String>,
    pub style: Option<String>,
    pub n: u8,
}

#[derive(Debug, Clone, Default)]
pub struct ImageResponse {
    pub images: Vec<ImageResult>,
    /// `true` = a placeholder/degraded reply (e.g. the no-provider fallback), not a real provider result.
    pub degraded: bool,
}

#[derive(Debug, Clone)]
pub struct VideoRequest {
    pub model: Option<String>,
    pub prompt: String,
    pub duration_secs: Option<u32>,
    pub resolution: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct VideoResponse {
    pub videos: Vec<VideoResult>,
    /// `true` = a placeholder/degraded reply (e.g. the no-provider fallback), not a real provider result.
    pub degraded: bool,
}

#[derive(Debug, Clone)]
pub struct DecisionRequest {
    pub model: Option<String>,
    pub state: super::decision::DecisionContent,
    pub questions: super::decision::DecisionQuestions,
    pub images: Vec<String>,
    pub keep_alive: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default)]
pub struct DecisionResponse {
    pub answers: super::decision::DecisionAnswers,
    pub usage: Option<TokenUsage>,
    pub model: Option<String>,
    /// `true` = a placeholder/degraded reply (e.g. the no-provider fallback), not a real provider result.
    pub degraded: bool,
}

#[derive(Debug, Clone)]
pub struct RerankRequest {
    pub model: Option<String>,
    pub query: String,
    pub documents: Vec<String>,
    pub top_n: Option<usize>,
}

/// One scored candidate in a rerank ranking (gh#208): `index` is the
/// position in the request's `documents`, `score` the model's relevance
/// score (higher = more relevant). The ranking is best-first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RerankedDocument {
    pub index: usize,
    pub score: f64,
}

#[derive(Debug, Clone, Default)]
pub struct RerankResponse {
    pub ranked: Vec<RerankedDocument>,
    pub usage: Option<TokenUsage>,
    /// `true` = a placeholder/degraded reply (e.g. the no-provider fallback), not a real provider result.
    pub degraded: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_response_default_is_empty() {
        let r = ChatResponse::default();
        assert!(r.content.is_none());
        assert!(r.tool_calls.is_empty());
        assert_eq!(r.finish_reason, None);
    }

    #[test]
    fn finish_reason_maps_openai_vocabulary() {
        use FinishReason::*;
        assert_eq!(FinishReason::from_provider_token("stop"), Stop);
        assert_eq!(FinishReason::from_provider_token("length"), Length);
        assert_eq!(FinishReason::from_provider_token("tool_calls"), ToolCalls);
        assert_eq!(
            FinishReason::from_provider_token("content_filter"),
            ContentFilter
        );
    }

    #[test]
    fn finish_reason_maps_anthropic_vocabulary() {
        use FinishReason::*;
        assert_eq!(FinishReason::from_provider_token("end_turn"), Stop);
        assert_eq!(FinishReason::from_provider_token("stop_sequence"), Stop);
        assert_eq!(FinishReason::from_provider_token("max_tokens"), Length);
        assert_eq!(FinishReason::from_provider_token("tool_use"), ToolCalls);
    }

    #[test]
    fn finish_reason_maps_gemini_vocabulary() {
        use FinishReason::*;
        assert_eq!(FinishReason::from_provider_token("STOP"), Stop);
        assert_eq!(FinishReason::from_provider_token("MAX_TOKENS"), Length);
        assert_eq!(FinishReason::from_provider_token("SAFETY"), ContentFilter);
        assert_eq!(
            FinishReason::from_provider_token("RECITATION"),
            ContentFilter
        );
        assert_eq!(
            FinishReason::from_provider_token("BLOCKLIST"),
            ContentFilter
        );
        assert_eq!(
            FinishReason::from_provider_token("PROHIBITED_CONTENT"),
            ContentFilter
        );
        assert_eq!(FinishReason::from_provider_token("SPII"), ContentFilter);
        assert_eq!(
            FinishReason::from_provider_token("IMAGE_SAFETY"),
            ContentFilter
        );
        assert_eq!(FinishReason::from_provider_token("OTHER"), Other);
    }

    #[test]
    fn finish_reason_maps_bedrock_vocabulary() {
        use FinishReason::*;
        assert_eq!(FinishReason::from_provider_token("end_turn"), Stop);
        assert_eq!(FinishReason::from_provider_token("stop_sequence"), Stop);
        assert_eq!(FinishReason::from_provider_token("max_tokens"), Length);
        assert_eq!(FinishReason::from_provider_token("tool_use"), ToolCalls);
        assert_eq!(
            FinishReason::from_provider_token("content_filtered"),
            ContentFilter
        );
    }

    #[test]
    fn finish_reason_unknown_token_is_other_never_stop() {
        // An unrecognised stop token must never collapse to `Stop`: that
        // would present an unknown truncation/filter as a complete answer.
        for token in [
            "",
            "pause_turn",
            "refusal",
            "guardrail_intervened",
            "MALFORMED_FUNCTION_CALL",
            "image_other",
        ] {
            assert_eq!(
                FinishReason::from_provider_token(token),
                FinishReason::Other,
                "token {token:?}"
            );
        }
    }

    #[test]
    fn finish_reason_is_case_insensitive() {
        assert_eq!(
            FinishReason::from_provider_token("Stop"),
            FinishReason::Stop
        );
        assert_eq!(
            FinishReason::from_provider_token("stop"),
            FinishReason::Stop
        );
    }

    #[test]
    fn embed_request_holds_texts() {
        let r = EmbedRequest {
            model: None,
            texts: vec!["a".into(), "b".into()],
        };
        assert_eq!(r.texts.len(), 2);
    }
}
