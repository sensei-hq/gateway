//! Capability-typed request/response structs used by the segregated
//! adapter traits. Internal to the gateway crate — the public API still
//! speaks `InferenceRequest`/`InferenceResponse`; the engine translates
//! at the boundary (see `crate::dispatch`).

use super::cost::TokenUsage;
use super::request::{
    AudioFormat, ImageResult, Message, ResponseFormat, ToolCall, ToolChoice, ToolDefinition,
    VideoResult,
};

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
}

#[derive(Debug, Clone, Default)]
pub struct ChatResponse {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Option<TokenUsage>,
    pub model: Option<String>,
    /// `true` = a placeholder/degraded reply (e.g. the no-provider fallback), not a real provider result.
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
