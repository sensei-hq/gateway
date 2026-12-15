//! Pure wire-format conversion between gateway types and the OpenAI-compatible
//! `/v1/chat/completions` / `/v1/embeddings` JSON shape.
//!
//! Everything here is a total function of its inputs — gateway [`Message`]s
//! and [`ToolDefinition`]s in, OpenAI request JSON out; OpenAI response /
//! SSE stream events in, [`ChatResponse`]-shaped pieces and [`StreamChunk`]s
//! out. None of it touches HTTP, auth, or adapter state (the `Client`,
//! credentials, and `RouterConfig` plumbing, plus the byte-level SSE
//! polling loop, all stay in `super`), which is what makes it
//! unit-testable without a network round-trip.

use super::*;

use serde::{Deserialize, Serialize};

use kernel::types::cost::TokenUsage;
use kernel::types::io::ChatRequest;
use kernel::types::request::{
    MediaAttachment, MediaSource, Message, MessageContent, MessageRole, ReasoningEffort,
    ResponseFormat, StreamingToolCall, ThinkingConfig, ToolChoice, ToolDefinition,
};

// ---------------------------------------------------------------------------
// Wire types — OpenAI chat/embed request/response structs
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub(super) struct ChatCompletionRequest {
    pub(super) model: String,
    pub(super) messages: Vec<ChatMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) top_p: Option<f32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) stop: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) seed: Option<u64>,
    pub(super) stream: bool,
    /// `{include_usage: true}` on streams so the terminal chunk carries
    /// usage (gh#103) — without it `calculate_cost` / budget watches
    /// under-count. Omitted for non-stream requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) stream_options: Option<StreamOptions>,
    /// Tool / function definitions the model may call. Wrapped in
    /// `{type: "function", function: {…}}` per OpenAI's wire shape;
    /// omitted entirely when no tools are configured for this turn.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) tools: Vec<ChatTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tool_choice: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) response_format: Option<ResponseFormatWire>,
    /// Reasoning effort (gh#203): OpenAI's `reasoning_effort` wire knob,
    /// mapped from [`ThinkingConfig::Effort`] — the only thinking mode
    /// this wire shape can express.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reasoning_effort: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub(super) struct StreamOptions {
    pub(super) include_usage: bool,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(super) enum ResponseFormatWire {
    JsonObject {
        #[serde(rename = "type")]
        ty: &'static str,
    },
    JsonSchema {
        #[serde(rename = "type")]
        ty: &'static str,
        json_schema: JsonSchemaBody,
    },
}

#[derive(Debug, Serialize)]
pub(super) struct JsonSchemaBody {
    name: String,
    schema: serde_json::Value,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    strict: bool,
}

/// Gateway `ThinkingConfig` → OpenAI `reasoning_effort` wire value (gh#203).
/// Only [`ThinkingConfig::Effort`] maps; a [`ThinkingConfig::Budget`]
/// has no equivalent here (`None` — the caller records the loss, see
/// [`cache_thinking_loss`]).
pub(super) fn to_reasoning_effort(thinking: &Option<ThinkingConfig>) -> Option<&'static str> {
    match thinking {
        Some(ThinkingConfig::Effort {
            effort: ReasoningEffort::Low,
        }) => Some("low"),
        Some(ThinkingConfig::Effort {
            effort: ReasoningEffort::Medium,
        }) => Some("medium"),
        Some(ThinkingConfig::Effort {
            effort: ReasoningEffort::High,
        }) => Some("high"),
        _ => None,
    }
}

/// Whether the request asked for a cache/thinking mode this wire shape
/// cannot honour (gh#203) — the caller records it on the response's
/// `degraded` flag instead of silently dropping it. `cacheable` alone
/// is never a loss here: OpenAI-compatible endpoints cache eligible
/// prefixes automatically, with no request knob.
pub(super) fn cache_thinking_loss(req: &ChatRequest) -> bool {
    matches!(req.thinking, Some(ThinkingConfig::Budget { .. }))
}

/// Gateway `ResponseFormat` → OpenAI `response_format` wire value.
pub(super) fn to_response_format(f: &ResponseFormat) -> ResponseFormatWire {
    match f {
        ResponseFormat::JsonObject => ResponseFormatWire::JsonObject { ty: "json_object" },
        ResponseFormat::JsonSchema {
            name,
            schema,
            strict,
        } => ResponseFormatWire::JsonSchema {
            ty: "json_schema",
            json_schema: JsonSchemaBody {
                name: name.clone(),
                schema: schema.clone(),
                strict: *strict,
            },
        },
    }
}

/// Gateway `ToolChoice` → OpenAI `tool_choice` wire value (gh#97).
pub(super) fn to_tool_choice(c: &ToolChoice) -> serde_json::Value {
    match c {
        ToolChoice::Auto => serde_json::json!("auto"),
        ToolChoice::None => serde_json::json!("none"),
        ToolChoice::Required => serde_json::json!("required"),
        ToolChoice::Specific(name) => {
            serde_json::json!({"type": "function", "function": {"name": name}})
        }
    }
}

#[derive(Debug, Serialize)]
pub(super) struct ChatTool {
    #[serde(rename = "type")]
    tool_type: &'static str, // always "function" for now
    function: ChatToolFunction,
}

#[derive(Debug, Serialize)]
struct ChatToolFunction {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    parameters: serde_json::Value,
}

#[derive(Debug, Serialize)]
pub(super) struct ChatMessage {
    role: String,
    /// Polymorphic body: a plain string for text-only turns, or an
    /// array of typed content parts (text + image_url) for
    /// multimodal turns. OpenAI also accepts `null` content on
    /// assistant turns that carry only tool calls, so the field is
    /// optional + skip-if-none.
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<ChatContent>,
    /// Tool calls emitted by an assistant turn (mirrored back from a
    /// prior response when continuing the conversation).
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<OpenAiToolCall>>,
    /// Required on `role: "tool"` messages; links the tool result back
    /// to the originating call.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

/// OpenAI's `content` field is polymorphic — string or array of parts.
/// `serde(untagged)` reproduces that shape: text-only turns serialise
/// as a bare JSON string, multimodal turns as an array.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ChatContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

/// One typed entry of a multipart `content` array. Today only `text`
/// and `image_url` are modelled; OpenAI also accepts `input_audio`
/// and `file` entries which can land as separate variants when those
/// capabilities are wired through the gateway.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ContentPart {
    Text { text: String },
    ImageUrl { image_url: ImageUrl },
}

#[derive(Debug, Serialize)]
struct ImageUrl {
    /// HTTPS URL or a `data:` URL with base64-encoded bytes. OpenAI
    /// also supports an optional `detail: "low" | "high" | "auto"`
    /// field — we don't surface it yet on the gateway request side.
    url: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(super) struct OpenAiToolCall {
    id: String,
    #[serde(rename = "type")]
    tool_type: String,
    function: OpenAiToolCallFunction,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct OpenAiToolCallFunction {
    name: String,
    /// JSON-encoded argument object — OpenAI emits this as a string,
    /// not a structured object. We keep that shape and round-trip it
    /// verbatim through [`ToolCall::arguments`].
    arguments: String,
}

#[derive(Debug, Serialize)]
pub(super) struct EmbedRequest {
    pub(super) model: String,
    pub(super) input: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ChatCompletionResponse {
    pub(super) choices: Vec<ChatChoice>,
    pub(super) usage: Option<UsageResponse>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ChatChoice {
    pub(super) message: ChatResponseMessage,
    pub(super) finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ChatResponseMessage {
    pub(super) content: Option<String>,
    /// Tool calls the assistant decided to emit. Absent for plain
    /// text replies; present (and possibly non-empty) when tools were
    /// advertised on the request.
    #[serde(default)]
    pub(super) tool_calls: Option<Vec<OpenAiToolCall>>,
}

#[derive(Debug, Deserialize)]
pub(super) struct UsageResponse {
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
    total_tokens: Option<u32>,
    /// Prompt-cache reads (gh#203), when the provider reports them.
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    /// Reasoning-token breakdown (gh#203), when the provider reports it.
    #[serde(default)]
    completion_tokens_details: Option<CompletionTokensDetails>,
}

#[derive(Debug, Deserialize)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct CompletionTokensDetails {
    #[serde(default)]
    reasoning_tokens: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub(super) struct EmbedResponse {
    pub(super) data: Vec<EmbedData>,
    pub(super) usage: Option<UsageResponse>,
}

#[derive(Debug, Deserialize)]
pub(super) struct EmbedData {
    pub(super) embedding: Vec<f32>,
}

#[derive(Debug, Deserialize)]
struct StreamChatResponse {
    choices: Vec<StreamChoice>,
    usage: Option<UsageResponse>,
}

#[derive(Debug, Deserialize)]
struct StreamChoice {
    delta: StreamDelta,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StreamDelta {
    content: Option<String>,
    /// Tool-call deltas. OpenAI emits one of these objects per
    /// in-progress call, keyed by `index`. The `id` and `function.name`
    /// arrive on the first delta for a given index; subsequent deltas
    /// only carry argument fragments (`function.arguments`).
    #[serde(default)]
    tool_calls: Option<Vec<StreamToolCallDelta>>,
}

#[derive(Debug, Deserialize)]
struct StreamToolCallDelta {
    /// Per-call index — same call across deltas share the same index.
    index: u32,
    #[serde(default)]
    id: Option<String>,
    #[allow(dead_code)]
    #[serde(default, rename = "type")]
    tool_type: Option<String>,
    #[serde(default)]
    function: Option<StreamToolCallFunctionDelta>,
}

#[derive(Debug, Deserialize)]
struct StreamToolCallFunctionDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn role_to_string(role: &MessageRole) -> &'static str {
    match role {
        MessageRole::System => "system",
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::Tool => "tool",
    }
}

pub(super) fn build_chat_messages(
    messages: &[Message],
    system: &Option<String>,
) -> Vec<ChatMessage> {
    let mut out = Vec::new();
    if let Some(sys) = system {
        out.push(ChatMessage {
            role: "system".to_string(),
            content: Some(ChatContent::Text(sys.clone())),
            tool_calls: None,
            tool_call_id: None,
        });
    }
    for m in messages {
        match &m.content {
            MessageContent::ToolResult {
                tool_call_id,
                content,
            } => {
                // Tool results carry the linking id at the OpenAI level
                // and force role=tool regardless of the gateway role
                // (we treat MessageRole::Tool as canonical here).
                out.push(ChatMessage {
                    role: "tool".to_string(),
                    content: Some(ChatContent::Text(content.clone())),
                    tool_calls: None,
                    tool_call_id: Some(tool_call_id.clone()),
                });
            }
            MessageContent::Text { text } => {
                // Assistant turns with tool_calls can have empty / null
                // content; serialize `None` so OpenAI accepts the turn.
                let tool_calls = if m.tool_calls.is_empty() {
                    None
                } else {
                    Some(m.tool_calls.iter().map(to_openai_tool_call).collect())
                };
                let content_field = build_chat_content(text, &m.attachments, tool_calls.is_some());
                out.push(ChatMessage {
                    role: role_to_string(&m.role).to_string(),
                    content: content_field,
                    tool_calls,
                    tool_call_id: None,
                });
            }
        }
    }
    out
}

/// Pick the right `content` shape for a single chat message.
///
/// - No attachments + non-empty text → bare string.
/// - No attachments + empty text + tool_calls present → `None`
///   (assistant tool-call turn with no text body; OpenAI accepts
///   null/omitted content here).
/// - Attachments present → array of typed parts. Text comes first
///   (if non-empty), then one `image_url` part per attachment.
fn build_chat_content(
    text: &str,
    attachments: &[MediaAttachment],
    has_tool_calls: bool,
) -> Option<ChatContent> {
    if attachments.is_empty() {
        if text.is_empty() && has_tool_calls {
            return None;
        }
        return Some(ChatContent::Text(text.to_string()));
    }
    let mut parts: Vec<ContentPart> = Vec::with_capacity(attachments.len() + 1);
    if !text.is_empty() {
        parts.push(ContentPart::Text {
            text: text.to_string(),
        });
    }
    for att in attachments {
        if let Some(part) = attachment_to_part(att) {
            parts.push(part);
        }
    }
    Some(ChatContent::Parts(parts))
}

/// Translate a gateway [`MediaAttachment`] into an OpenAI content
/// part. Base64 sources become a `data:` URL — OpenAI accepts that
/// form everywhere it accepts an `image_url`. URL sources pass
/// through verbatim. Returns `None` for variants we don't yet model.
fn attachment_to_part(att: &MediaAttachment) -> Option<ContentPart> {
    match att {
        MediaAttachment::Image { source, mime_type } => {
            let url = match source {
                MediaSource::Url { url } => url.clone(),
                MediaSource::Base64 { data } => {
                    // OpenAI's image_url accepts a data URL; the MIME
                    // type defaults to `image/jpeg` when unspecified
                    // because the wire shape requires one.
                    let mime = mime_type.as_deref().unwrap_or("image/jpeg");
                    format!("data:{mime};base64,{data}")
                }
            };
            Some(ContentPart::ImageUrl {
                image_url: ImageUrl { url },
            })
        }
    }
}

/// Convert a gateway [`ToolDefinition`] into OpenAI's wire shape
/// (`{type: "function", function: {name, description?, parameters}}`).
pub(super) fn build_tools(tools: &[ToolDefinition]) -> Vec<ChatTool> {
    tools
        .iter()
        .map(|t| ChatTool {
            tool_type: "function",
            function: ChatToolFunction {
                name: t.name.clone(),
                description: t.description.clone(),
                parameters: t.input_schema.clone(),
            },
        })
        .collect()
}

/// Mirror a gateway [`ToolCall`] onto an [`OpenAiToolCall`] so it can be
/// echoed back to the provider when the caller continues a multi-turn
/// tool-calling conversation.
fn to_openai_tool_call(tc: &ToolCall) -> OpenAiToolCall {
    OpenAiToolCall {
        id: tc.id.clone(),
        tool_type: "function".to_string(),
        function: OpenAiToolCallFunction {
            name: tc.name.clone(),
            arguments: tc.arguments.clone(),
        },
    }
}

/// Convert OpenAI's wire [`OpenAiToolCall`] back to a gateway
/// [`ToolCall`]. Non-function tool types (none today, but the API leaves
/// the door open) are filtered upstream by the caller.
pub(super) fn from_openai_tool_call(tc: &OpenAiToolCall) -> ToolCall {
    ToolCall {
        id: tc.id.clone(),
        name: tc.function.name.clone(),
        arguments: tc.function.arguments.clone(),
    }
}

pub(super) fn usage_from_response(usage: &Option<UsageResponse>) -> Option<TokenUsage> {
    usage.as_ref().map(|u| {
        let input = u.prompt_tokens.unwrap_or(0);
        let output = u.completion_tokens.unwrap_or(0);
        let total = u.total_tokens.unwrap_or(input + output);
        TokenUsage {
            input_tokens: input,
            output_tokens: output,
            total_tokens: total,
            // gh#203: prompt-cache reads are a subset of prompt_tokens
            // on this wire shape; no separate cache-write count exists.
            cached_read_tokens: u
                .prompt_tokens_details
                .as_ref()
                .and_then(|d| d.cached_tokens)
                .unwrap_or(0),
            cache_write_tokens: 0,
            reasoning_tokens: u
                .completion_tokens_details
                .as_ref()
                .and_then(|d| d.reasoning_tokens)
                .unwrap_or(0),
        }
    })
}

/// Build the [`ChatCompletionRequest`] both the unary and streaming
/// entry points send — identical field-for-field apart from `stream` /
/// `stream_options`, so the two paths cannot drift (gh#203 extracted
/// this so the reasoning-effort wire test exercises the real builder).
pub(super) fn build_chat_completion_request(
    req: &ChatRequest,
    model: String,
    stream: bool,
) -> ChatCompletionRequest {
    ChatCompletionRequest {
        model,
        messages: build_chat_messages(&req.messages, &req.system),
        max_tokens: req.max_tokens,
        temperature: req.temperature,
        top_p: req.top_p,
        stop: req.stop.clone(),
        seed: req.seed,
        stream,
        // Terminal streamed usage rides the last chunk (gh#103).
        stream_options: stream.then_some(StreamOptions {
            include_usage: true,
        }),
        tools: build_tools(&req.tools),
        tool_choice: req.tool_choice.as_ref().map(to_tool_choice),
        response_format: req.response_format.as_ref().map(to_response_format),
        reasoning_effort: to_reasoning_effort(&req.thinking),
    }
}

// ---------------------------------------------------------------------------
// Streaming SSE state machine
// ---------------------------------------------------------------------------

/// Persistent state for the OpenAI SSE stream pipeline. Lives across
/// HTTP byte chunks so that:
///
/// - SSE lines split across two HTTP chunks reassemble correctly
///   (`line_buf` accumulates a partial trailing line).
/// - Tool-call argument fragments accumulate per `index` until the
///   chunk carrying `finish_reason` arrives, where we drain the
///   accumulators into a final `StreamChunk.tool_calls`.
/// - Errors and emissions are queued in `pending`, so a single byte
///   chunk can produce zero or more gateway chunks.
pub(super) struct OpenAiStreamState {
    pub(super) byte_stream:
        Pin<Box<dyn Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send>>,
    pub(super) line_buf: String,
    pub(super) tool_calls: BTreeMap<u32, StreamingToolCall>,
    pub(super) pending: VecDeque<Result<StreamChunk, GatewayError>>,
    pub(super) eof: bool,
}

/// Drive one byte chunk through the SSE line splitter. Each complete
/// line is handed to [`process_sse_line`]; an incomplete trailing
/// line stays in `line_buf` for the next call.
pub(super) fn process_stream_bytes(state: &mut OpenAiStreamState, bytes: &[u8]) {
    state.line_buf.push_str(&String::from_utf8_lossy(bytes));
    while let Some(newline_pos) = state.line_buf.find('\n') {
        let mut line = state.line_buf.drain(..=newline_pos).collect::<String>();
        line.truncate(line.trim_end().len());
        process_sse_line(state, line.trim());
    }
}

/// Absorb one event's tool-call deltas into the per-index accumulator.
/// `id` + `function.name` arrive on the first delta for a given index;
/// subsequent deltas only carry argument fragments (`function.arguments`),
/// which are appended rather than replaced.
fn absorb_tool_call_deltas(
    tool_calls: &mut BTreeMap<u32, StreamingToolCall>,
    deltas: &[StreamToolCallDelta],
) {
    for d in deltas {
        let acc = tool_calls.entry(d.index).or_default();
        if let Some(id) = &d.id {
            acc.id = Some(id.clone());
        }
        if let Some(func) = &d.function {
            if let Some(name) = &func.name {
                acc.name = Some(name.clone());
            }
            if let Some(args) = &func.arguments {
                acc.push_arguments(args);
            }
        }
    }
}

/// Handle a single SSE `data:` line. Drops empty lines, the
/// `[DONE]` sentinel, and any line that fails to parse — emitting
/// chunks into `state.pending` when a parsed event carries data the
/// caller cares about.
fn process_sse_line(state: &mut OpenAiStreamState, line: &str) {
    if line.is_empty() || line == "data: [DONE]" {
        return;
    }
    let payload = line.strip_prefix("data: ").unwrap_or(line);
    let parsed = match serde_json::from_str::<StreamChatResponse>(payload) {
        Ok(v) => v,
        Err(_) => return,
    };
    let usage = usage_from_response(&parsed.usage);
    let Some(choice) = parsed.choices.first() else {
        return;
    };

    if let Some(deltas) = choice.delta.tool_calls.as_ref() {
        absorb_tool_call_deltas(&mut state.tool_calls, deltas);
    }

    let content = choice.delta.content.clone().unwrap_or_default();

    // If finish_reason arrives, materialise any accumulated calls onto
    // this chunk so the caller sees them alongside the terminal
    // finish_reason. Otherwise we'd lose them — OpenAI doesn't repeat
    // tool_calls on the close.
    let finish_reason = choice.finish_reason.clone();
    let tool_calls = if finish_reason.is_some() {
        std::mem::take(&mut state.tool_calls)
            .into_values()
            .filter_map(StreamingToolCall::finalize)
            .collect()
    } else {
        Vec::new()
    };

    // Empty content + no finish + no usage + no tool_calls is a pure
    // framing event; don't surface it.
    if content.is_empty() && finish_reason.is_none() && usage.is_none() && tool_calls.is_empty() {
        return;
    }

    state.pending.push_back(Ok(StreamChunk {
        content,
        finish_reason,
        usage,
        tool_calls,
    }));
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_chat_request() {
        let messages = vec![Message::text(MessageRole::User, "Hello")];
        let system = Some("You are helpful.".to_string());
        let chat_messages = build_chat_messages(&messages, &system);

        let body = ChatCompletionRequest {
            model: "gpt-4o".to_string(),
            messages: chat_messages,
            max_tokens: Some(1024),
            temperature: Some(0.7),
            top_p: None,
            stop: Vec::new(),
            seed: None,
            stream: false,
            stream_options: None,
            tools: Vec::new(),
            tool_choice: None,
            response_format: None,
            reasoning_effort: None,
        };

        let json = serde_json::to_value(&body).unwrap();

        assert_eq!(json["model"], "gpt-4o");
        assert_eq!(json["stream"], false);
        assert_eq!(json["max_tokens"], 1024);
        assert!(
            json["temperature"].as_f64().unwrap() > 0.69
                && json["temperature"].as_f64().unwrap() < 0.71
        );

        let msgs = json["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[0]["content"], "You are helpful.");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[1]["content"], "Hello");
        // tools omitted when empty
        assert!(json.get("tools").is_none());
        // tool_calls / tool_call_id omitted on plain messages
        assert!(msgs[1].get("tool_calls").is_none());
        assert!(msgs[1].get("tool_call_id").is_none());
    }

    #[test]
    fn reasoning_effort_maps_from_thinking_config() {
        use kernel::types::request::{ReasoningEffort, ThinkingConfig};
        assert_eq!(
            to_reasoning_effort(&Some(ThinkingConfig::Effort {
                effort: ReasoningEffort::Low
            })),
            Some("low")
        );
        assert_eq!(
            to_reasoning_effort(&Some(ThinkingConfig::Effort {
                effort: ReasoningEffort::Medium
            })),
            Some("medium")
        );
        assert_eq!(
            to_reasoning_effort(&Some(ThinkingConfig::Effort {
                effort: ReasoningEffort::High
            })),
            Some("high")
        );
        // A token budget speaks Anthropic-style — the OpenAI wire knob
        // cannot express it.
        assert_eq!(
            to_reasoning_effort(&Some(ThinkingConfig::Budget {
                budget_tokens: 1024
            })),
            None
        );
        assert_eq!(to_reasoning_effort(&None), None);
    }

    #[test]
    fn budget_thinking_records_capability_loss() {
        use kernel::types::io::ChatRequest;
        use kernel::types::request::ThinkingConfig;
        let base = ChatRequest {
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
            thinking: Some(ThinkingConfig::Budget {
                budget_tokens: 1024,
            }),
        };
        assert!(cache_thinking_loss(&base));
        let effort = ChatRequest {
            thinking: Some(ThinkingConfig::Effort {
                effort: kernel::types::request::ReasoningEffort::High,
            }),
            ..base.clone()
        };
        assert!(!cache_thinking_loss(&effort));
        // cacheable alone is no loss — OpenAI caches eligible prefixes
        // automatically.
        let cacheable = ChatRequest {
            cacheable: true,
            thinking: None,
            ..base
        };
        assert!(!cache_thinking_loss(&cacheable));
    }

    #[test]
    fn builder_passes_reasoning_effort_through() {
        use kernel::types::request::{ReasoningEffort, ThinkingConfig};
        let req = ChatRequest {
            model: None,
            messages: vec![Message::text(MessageRole::User, "hi")],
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
            thinking: Some(ThinkingConfig::Effort {
                effort: ReasoningEffort::High,
            }),
        };
        let body = build_chat_completion_request(&req, "gpt-5".to_string(), false);
        let json = serde_json::to_value(&body).unwrap();
        assert_eq!(json["reasoning_effort"], "high");
        assert_eq!(json["stream"], false);

        // Unset ⇒ omitted entirely (byte-stable wire for non-thinking calls).
        let plain = ChatRequest {
            thinking: None,
            ..req
        };
        let json = serde_json::to_value(build_chat_completion_request(
            &plain,
            "gpt-4o".to_string(),
            false,
        ))
        .unwrap();
        assert!(json.get("reasoning_effort").is_none());
    }

    #[test]
    fn build_tools_wraps_each_definition_in_function_envelope() {
        let defs = vec![
            ToolDefinition {
                name: "get_weather".into(),
                description: Some("Look up the weather for a city.".into()),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {"city": {"type": "string"}},
                    "required": ["city"],
                }),
            },
            ToolDefinition {
                name: "ping".into(),
                description: None,
                input_schema: serde_json::json!({"type": "object"}),
            },
        ];
        let json = serde_json::to_value(build_tools(&defs)).unwrap();
        let arr = json.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["type"], "function");
        assert_eq!(arr[0]["function"]["name"], "get_weather");
        assert_eq!(
            arr[0]["function"]["description"],
            "Look up the weather for a city."
        );
        assert_eq!(arr[0]["function"]["parameters"]["type"], "object");
        // description omitted entirely when None
        assert!(arr[1]["function"].get("description").is_none());
    }

    #[test]
    fn build_chat_messages_maps_tool_result_to_role_tool_with_tool_call_id() {
        let msgs = vec![Message::tool_result("call_abc", "{\"weather\":\"sunny\"}")];
        let out = build_chat_messages(&msgs, &None);
        let json = serde_json::to_value(&out).unwrap();
        let arr = json.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["role"], "tool");
        assert_eq!(arr[0]["tool_call_id"], "call_abc");
        assert_eq!(arr[0]["content"], "{\"weather\":\"sunny\"}");
        assert!(arr[0].get("tool_calls").is_none());
    }

    #[test]
    fn build_chat_messages_echoes_assistant_tool_calls_back_to_the_wire() {
        let msg = Message {
            role: MessageRole::Assistant,
            content: MessageContent::Text {
                text: String::new(),
            },
            tool_calls: vec![ToolCall {
                id: "call_1".into(),
                name: "get_weather".into(),
                arguments: "{\"city\":\"Berlin\"}".into(),
            }],
            attachments: vec![],
        };
        let out = build_chat_messages(&[msg], &None);
        let json = serde_json::to_value(&out).unwrap();
        let arr = json.as_array().unwrap();
        assert_eq!(arr[0]["role"], "assistant");
        // Empty text body + non-empty tool_calls → content serialized as null/omitted
        assert!(arr[0].get("content").is_none());
        let calls = arr[0]["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["id"], "call_1");
        assert_eq!(calls[0]["type"], "function");
        assert_eq!(calls[0]["function"]["name"], "get_weather");
        assert_eq!(calls[0]["function"]["arguments"], "{\"city\":\"Berlin\"}");
    }

    #[test]
    fn build_chat_messages_keeps_string_content_when_no_attachments() {
        // Text-only turns must serialise content as a bare string, not
        // an array — OpenAI accepts both but mixing shapes when
        // unnecessary needlessly enlarges every request.
        let msgs = vec![Message::text(MessageRole::User, "hello")];
        let json = serde_json::to_value(build_chat_messages(&msgs, &None)).unwrap();
        assert_eq!(json[0]["content"], "hello");
        assert!(
            json[0]["content"].as_array().is_none(),
            "text-only must stay a string"
        );
    }

    #[test]
    fn build_chat_messages_emits_array_content_when_attachment_present() {
        let msg = Message::text(MessageRole::User, "what's in this?")
            .with_attachment(MediaAttachment::image_url("https://ex.com/cat.jpg"));
        let json = serde_json::to_value(build_chat_messages(&[msg], &None)).unwrap();
        let parts = json[0]["content"].as_array().expect("array form");
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[0]["text"], "what's in this?");
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[1]["image_url"]["url"], "https://ex.com/cat.jpg");
    }

    #[test]
    fn build_chat_messages_omits_empty_text_part_when_only_attachment_present() {
        let mut msg = Message::text(MessageRole::User, "");
        msg.attachments
            .push(MediaAttachment::image_url("https://ex.com/x.png"));
        let json = serde_json::to_value(build_chat_messages(&[msg], &None)).unwrap();
        let parts = json[0]["content"].as_array().unwrap();
        // Empty text would just be noise; the image_url part is the
        // entire body.
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["type"], "image_url");
    }

    #[test]
    fn build_chat_messages_encodes_base64_attachment_as_data_url() {
        // OpenAI accepts base64 only via a `data:<mime>;base64,<data>`
        // URL — same field as the URL case. We synthesise the data
        // URL from the gateway's MediaSource::Base64.
        let msg = Message::text(MessageRole::User, "see this")
            .with_attachment(MediaAttachment::image_base64("Zm9v", "image/png"));
        let json = serde_json::to_value(build_chat_messages(&[msg], &None)).unwrap();
        let parts = json[0]["content"].as_array().unwrap();
        assert_eq!(parts[1]["type"], "image_url");
        let url = parts[1]["image_url"]["url"].as_str().unwrap();
        assert!(url.starts_with("data:image/png;base64,"), "got: {url}");
        assert!(url.ends_with("Zm9v"));
    }

    #[test]
    fn build_chat_messages_defaults_mime_type_for_base64_without_one() {
        // Base64 without a mime type still has to ship something —
        // OpenAI requires a media type in the data URL. We default to
        // image/jpeg, which matches OpenAI's own conservative default
        // for the legacy `image_url` shape.
        let msg = Message::text(MessageRole::User, "x").with_attachment(MediaAttachment::Image {
            source: MediaSource::Base64 {
                data: "AAAA".into(),
            },
            mime_type: None,
        });
        let json = serde_json::to_value(build_chat_messages(&[msg], &None)).unwrap();
        let url = json[0]["content"][1]["image_url"]["url"].as_str().unwrap();
        assert!(url.starts_with("data:image/jpeg;base64,"));
    }

    #[test]
    fn chat_request_includes_tools_when_supplied() {
        let messages = vec![Message::text(MessageRole::User, "What's the weather?")];
        let tools = vec![ToolDefinition {
            name: "get_weather".into(),
            description: Some("Look up the weather.".into()),
            input_schema: serde_json::json!({"type": "object"}),
        }];
        let body = ChatCompletionRequest {
            model: "gpt-4o".to_string(),
            messages: build_chat_messages(&messages, &None),
            max_tokens: None,
            temperature: None,
            top_p: None,
            stop: Vec::new(),
            seed: None,
            stream: false,
            stream_options: None,
            tools: build_tools(&tools),
            tool_choice: None,
            response_format: None,
            reasoning_effort: None,
        };
        let json = serde_json::to_value(&body).unwrap();
        let arr = json["tools"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["function"]["name"], "get_weather");
    }

    #[test]
    fn from_openai_tool_call_strips_function_envelope() {
        let wire = OpenAiToolCall {
            id: "call_1".into(),
            tool_type: "function".into(),
            function: OpenAiToolCallFunction {
                name: "get_weather".into(),
                arguments: "{\"city\":\"Berlin\"}".into(),
            },
        };
        let tc = from_openai_tool_call(&wire);
        assert_eq!(tc.id, "call_1");
        assert_eq!(tc.name, "get_weather");
        assert_eq!(tc.arguments, "{\"city\":\"Berlin\"}");
    }

    #[test]
    fn chat_response_message_deserializes_tool_calls_field() {
        let raw = r#"{
            "content": null,
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": {"name": "get_weather", "arguments": "{\"city\":\"Berlin\"}"}
            }]
        }"#;
        let msg: ChatResponseMessage = serde_json::from_str(raw).unwrap();
        assert!(msg.content.is_none());
        let calls = msg.tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].function.name, "get_weather");
    }

    #[test]
    fn build_embed_request() {
        let body = EmbedRequest {
            model: "text-embedding-3-small".to_string(),
            input: vec!["hello world".to_string(), "foo bar".to_string()],
        };

        let json = serde_json::to_value(&body).unwrap();

        assert_eq!(json["model"], "text-embedding-3-small");
        let input = json["input"].as_array().unwrap();
        assert_eq!(input.len(), 2);
        assert_eq!(input[0], "hello world");
        assert_eq!(input[1], "foo bar");
    }

    #[test]
    fn parse_chat_response() {
        let json = r#"{
            "choices": [{
                "message": {"content": "Hello there!"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 12,
                "completion_tokens": 8,
                "total_tokens": 20
            }
        }"#;

        let resp: ChatCompletionResponse = serde_json::from_str(json).unwrap();

        assert_eq!(resp.choices.len(), 1);
        assert_eq!(
            resp.choices[0].message.content.as_deref(),
            Some("Hello there!"),
        );
        assert_eq!(resp.choices[0].finish_reason.as_deref(), Some("stop"));

        let usage = usage_from_response(&resp.usage).unwrap();
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.output_tokens, 8);
        assert_eq!(usage.total_tokens, 20);
    }

    #[test]
    fn parse_chat_response_carries_cached_and_reasoning_tokens() {
        // gh#203: OpenAI reports prompt-cache reads in
        // prompt_tokens_details.cached_tokens and reasoning in
        // completion_tokens_details.reasoning_tokens.
        let json = r#"{
            "choices": [{
                "message": {"content": "Hello there!"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 1000,
                "completion_tokens": 500,
                "total_tokens": 1500,
                "prompt_tokens_details": {"cached_tokens": 800},
                "completion_tokens_details": {"reasoning_tokens": 150}
            }
        }"#;

        let resp: ChatCompletionResponse = serde_json::from_str(json).unwrap();
        let usage = usage_from_response(&resp.usage).unwrap();
        assert_eq!(usage.input_tokens, 1000);
        assert_eq!(usage.output_tokens, 500);
        assert_eq!(usage.total_tokens, 1500);
        assert_eq!(usage.cached_read_tokens, 800);
        assert_eq!(usage.reasoning_tokens, 150);
        // OpenAI reports no separate cache-write count.
        assert_eq!(usage.cache_write_tokens, 0);
    }

    #[test]
    fn parse_embed_response() {
        let json = r#"{
            "data": [
                {"embedding": [0.1, 0.2, 0.3], "index": 0},
                {"embedding": [0.4, 0.5, 0.6], "index": 1}
            ],
            "usage": {
                "prompt_tokens": 8,
                "total_tokens": 8
            }
        }"#;

        let resp: EmbedResponse = serde_json::from_str(json).unwrap();

        assert_eq!(resp.data.len(), 2);
        assert_eq!(resp.data[0].embedding, vec![0.1, 0.2, 0.3]);
        assert_eq!(resp.data[1].embedding, vec![0.4, 0.5, 0.6]);

        let usage = usage_from_response(&resp.usage).unwrap();
        assert_eq!(usage.input_tokens, 8);
        assert_eq!(usage.total_tokens, 8);
        // completion_tokens absent in embed responses
        assert_eq!(usage.output_tokens, 0);
    }

    #[test]
    fn parse_stream_chunk() {
        let json = r#"{"choices":[{"delta":{"content":"Hi"},"finish_reason":null}]}"#;

        let resp: StreamChatResponse = serde_json::from_str(json).unwrap();

        assert_eq!(resp.choices.len(), 1);
        assert_eq!(resp.choices[0].delta.content.as_deref(), Some("Hi"));
        assert!(resp.choices[0].finish_reason.is_none());
    }

    fn empty_stream_state() -> OpenAiStreamState {
        OpenAiStreamState {
            byte_stream: Box::pin(futures::stream::empty()),
            line_buf: String::new(),
            tool_calls: BTreeMap::new(),
            pending: VecDeque::new(),
            eof: false,
        }
    }

    #[test]
    fn process_sse_line_buffers_text_content_into_chunks() {
        let mut state = empty_stream_state();
        process_sse_line(
            &mut state,
            r#"data: {"choices":[{"delta":{"content":"Hello"},"finish_reason":null}]}"#,
        );
        assert_eq!(state.pending.len(), 1);
        let chunk = state.pending.pop_front().unwrap().unwrap();
        assert_eq!(chunk.content, "Hello");
        assert!(chunk.finish_reason.is_none());
        assert!(chunk.tool_calls.is_empty());
    }

    #[test]
    fn process_sse_line_skips_empty_and_done_sentinels() {
        let mut state = empty_stream_state();
        process_sse_line(&mut state, "");
        process_sse_line(&mut state, "data: [DONE]");
        // Pure-framing chunks (no content, no finish, no usage, no tool_calls)
        // are also dropped.
        process_sse_line(
            &mut state,
            r#"data: {"choices":[{"delta":{},"finish_reason":null}]}"#,
        );
        assert!(state.pending.is_empty());
    }

    #[test]
    fn process_sse_line_accumulates_tool_call_fragments_across_deltas() {
        let mut state = empty_stream_state();
        // First delta: id + name arrive, args start.
        process_sse_line(
            &mut state,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"get_weather","arguments":"{\"ci"}}]},"finish_reason":null}]}"#,
        );
        // Argument fragment continues.
        process_sse_line(
            &mut state,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"ty\":\"Berlin\"}"}}]},"finish_reason":null}]}"#,
        );
        // No chunks emitted yet — finish_reason hasn't arrived.
        assert!(state.pending.is_empty());

        // Final delta with finish_reason="tool_calls" triggers
        // assembly + emission.
        process_sse_line(
            &mut state,
            r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        );
        assert_eq!(state.pending.len(), 1);
        let chunk = state.pending.pop_front().unwrap().unwrap();
        assert_eq!(chunk.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(chunk.tool_calls.len(), 1);
        let call = &chunk.tool_calls[0];
        assert_eq!(call.id, "call_1");
        assert_eq!(call.name, "get_weather");
        // Fragments concatenated into a single valid JSON args string.
        assert_eq!(call.arguments, r#"{"city":"Berlin"}"#);
    }

    #[test]
    fn process_sse_line_handles_multiple_parallel_tool_calls_by_index() {
        let mut state = empty_stream_state();
        process_sse_line(
            &mut state,
            r#"data: {"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"call_a","function":{"name":"f1","arguments":"{}"}},
                {"index":1,"id":"call_b","function":{"name":"f2","arguments":"{}"}}
            ]},"finish_reason":null}]}"#,
        );
        process_sse_line(
            &mut state,
            r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        );
        let chunk = state.pending.pop_front().unwrap().unwrap();
        assert_eq!(chunk.tool_calls.len(), 2);
        // Sorted by index (BTreeMap) — call_a first, call_b second.
        assert_eq!(chunk.tool_calls[0].id, "call_a");
        assert_eq!(chunk.tool_calls[1].id, "call_b");
    }

    #[test]
    fn process_stream_bytes_reassembles_lines_split_across_chunks() {
        let mut state = empty_stream_state();
        // First HTTP byte chunk: half of a data line, no newline.
        process_stream_bytes(&mut state, br#"data: {"choices":[{"delta":{"conten"#);
        assert!(state.pending.is_empty(), "no complete line yet");
        // Second HTTP byte chunk: rest of the line + newline.
        process_stream_bytes(&mut state, b"t\":\"Hi\"},\"finish_reason\":null}]}\n");
        assert_eq!(state.pending.len(), 1);
        let chunk = state.pending.pop_front().unwrap().unwrap();
        assert_eq!(chunk.content, "Hi");
    }
}
