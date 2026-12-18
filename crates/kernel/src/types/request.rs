use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::capability::Capability;
use super::cost::{Attribution, Cost, CostEstimate, TokenUsage};
use super::credential::CredentialPolicy;
use super::io::FinishReason;
use super::trace::{Attempt, RoutingDecision};

// ---------------------------------------------------------------------------
// Base64 serde helpers for audio byte fields
// ---------------------------------------------------------------------------

mod base64_serde {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(data: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(data))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        STANDARD.decode(&s).map_err(serde::de::Error::custom)
    }
}

mod option_base64_serde {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(data: &Option<Vec<u8>>, s: S) -> Result<S::Ok, S::Error> {
        match data {
            Some(bytes) => s.serialize_str(&STANDARD.encode(bytes)),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<u8>>, D::Error> {
        let opt: Option<String> = Option::deserialize(d)?;
        match opt {
            Some(s) => STANDARD
                .decode(&s)
                .map(Some)
                .map_err(serde::de::Error::custom),
            None => Ok(None),
        }
    }
}

// ---------------------------------------------------------------------------
// Audio types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioFormat {
    Mp3,
    Wav,
    Opus,
    Pcm,
    Flac,
}

impl std::fmt::Display for AudioFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AudioFormat::Mp3 => write!(f, "mp3"),
            AudioFormat::Wav => write!(f, "wav"),
            AudioFormat::Opus => write!(f, "opus"),
            AudioFormat::Pcm => write!(f, "pcm"),
            AudioFormat::Flac => write!(f, "flac"),
        }
    }
}

fn default_audio_format() -> String {
    "wav".into()
}

fn default_tts_format() -> AudioFormat {
    AudioFormat::Mp3
}

fn default_image_count() -> u8 {
    1
}

// ---------------------------------------------------------------------------
// Messages / Payloads
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
}

/// Content body of a single chat message.
///
/// `Text` carries an ordinary string (user prompt, assistant reply,
/// system instruction). `ToolResult` carries the caller's response to
/// a prior tool call and links it back via `tool_call_id`. The
/// surrounding [`Message`] still carries the assistant's tool call
/// emissions in the separate `tool_calls` field, so a single struct
/// can model both "assistant said X" and "assistant called tool T".
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageContent {
    Text {
        text: String,
    },
    ToolResult {
        tool_call_id: String,
        content: String,
    },
}

impl MessageContent {
    /// View the body as plain text. Returns the text for `Text`, the
    /// result body for `ToolResult`. Adapters that don't yet model
    /// tool calling natively can use this everywhere.
    pub fn as_text(&self) -> &str {
        match self {
            MessageContent::Text { text } => text.as_str(),
            MessageContent::ToolResult { content, .. } => content.as_str(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: MessageRole,
    pub content: MessageContent,
    /// Tool calls emitted by an assistant turn. Empty for any other
    /// role; non-empty implies `role == Assistant`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// Media attachments — images today, future audio / document /
    /// video. Adapters that don't yet model multimodal input drop the
    /// list silently; ones that do (OpenAI / Anthropic / Gemini /
    /// Bedrock) translate each entry into the provider-native shape
    /// alongside the message's text content.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<MediaAttachment>,
}

impl Message {
    /// Build a plain text message — user, assistant, or system.
    pub fn text(role: MessageRole, text: impl Into<String>) -> Self {
        Self {
            role,
            content: MessageContent::Text { text: text.into() },
            tool_calls: Vec::new(),
            attachments: Vec::new(),
        }
    }

    /// Build a tool-result message linked to a prior [`ToolCall`].
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::Tool,
            content: MessageContent::ToolResult {
                tool_call_id: tool_call_id.into(),
                content: content.into(),
            },
            tool_calls: Vec::new(),
            attachments: Vec::new(),
        }
    }

    /// Attach a single media item to the message and return self.
    /// Convenience for the common one-image case:
    /// `Message::text(User, "what's this?").with_attachment(image)`.
    pub fn with_attachment(mut self, attachment: MediaAttachment) -> Self {
        self.attachments.push(attachment);
        self
    }

    /// View the message body as plain text — shorthand for
    /// `self.content.as_text()`.
    pub fn as_text(&self) -> &str {
        self.content.as_text()
    }
}

/// A function/tool the model may call.
///
/// `input_schema` is a JSON Schema document describing the call's
/// argument object (typically `{type: "object", properties: {...},
/// required: [...]}`). We pass it through verbatim to every provider
/// — OpenAI/Anthropic/Gemini/Bedrock all accept JSON Schema, with
/// only minor wrapping differences handled by the adapters.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolDefinition {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub input_schema: serde_json::Value,
}

/// A tool call emitted by the model. `arguments` is the call's
/// argument object encoded as a JSON string — matches OpenAI's wire
/// shape directly; adapters whose providers emit a native JSON object
/// (Anthropic, Gemini, Bedrock) serialize it on the way out.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// A non-text item attached to a [`Message`]. Today only `Image` is
/// modelled; future variants will cover audio, documents, and video
/// for providers that accept them inline (Gemini's `inline_data`
/// supports all three; OpenAI / Anthropic / Bedrock add coverage
/// piecemeal).
///
/// Attachments are kept on a separate field from
/// [`MessageContent`] so single-text messages stay simple. The
/// per-adapter translation interleaves text + attachments into the
/// provider's native multi-part content shape — text comes first,
/// attachments after. Adapters that don't yet model multimodal
/// drop the list silently.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MediaAttachment {
    Image {
        source: MediaSource,
        /// MIME type — `image/jpeg`, `image/png`, `image/webp`,
        /// `image/gif`. Required by Anthropic and Bedrock on inline
        /// (base64) sources; optional for URL sources where the
        /// provider can infer from the response's Content-Type.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
}

/// How a [`MediaAttachment`] payload is delivered. `Url` works
/// everywhere that supports image input; `Base64` is what providers
/// require for local files that aren't reachable from their network.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MediaSource {
    /// HTTPS URL the provider fetches on its side. OpenAI / Gemini
    /// accept this directly; Anthropic supports it via a `url`
    /// source type since 2024.
    Url { url: String },
    /// Inline base64-encoded bytes. Required for local files; all
    /// providers support this shape.
    Base64 { data: String },
}

impl MediaAttachment {
    /// Convenience: build an inline image attachment from a base64
    /// payload + MIME type.
    pub fn image_base64(data: impl Into<String>, mime_type: impl Into<String>) -> Self {
        MediaAttachment::Image {
            source: MediaSource::Base64 { data: data.into() },
            mime_type: Some(mime_type.into()),
        }
    }

    /// Convenience: build an image attachment from a URL the
    /// provider fetches itself.
    pub fn image_url(url: impl Into<String>) -> Self {
        MediaAttachment::Image {
            source: MediaSource::Url { url: url.into() },
            mime_type: None,
        }
    }
}

/// Whether the model must call a tool this turn (gh#97).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    /// Let the model decide (the default when absent).
    Auto,
    /// Never call a tool this turn.
    None,
    /// Must call some tool this turn.
    Required,
    /// Must call this named tool this turn.
    Specific(String),
}

/// Machine-readable output constraint for a chat turn (gh#97).
/// Reasoning effort knob for providers with an effort enum (gh#203):
/// OpenAI's `reasoning_effort` (`"low"` / `"medium"` / `"high"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
}

/// Provider reasoning/thinking request for a chat turn (gh#203).
///
/// One mode per request: the caller names the API style, and each
/// adapter wires the mode its provider speaks (Anthropic extended
/// thinking uses `Budget`; OpenAI uses `Effort`; Gemini `thinkingBudget`
/// uses `Budget`). An adapter that cannot honour the requested mode, or
/// a request's [`Payload::Chat::cacheable`] where it has no equivalent,
/// is parsed without effect but recorded on the response's `degraded`
/// flag — never silently dropped (see [`super::io::ChatResponse`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ThinkingConfig {
    /// Token budget for a thinking block (Anthropic `budget_tokens`,
    /// Gemini `thinkingBudget`).
    Budget { budget_tokens: u32 },
    /// Discrete effort level (OpenAI `reasoning_effort`).
    Effort { effort: ReasoningEffort },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseFormat {
    /// The reply must validate against this JSON Schema document. `name`
    /// labels the schema on providers that require it; `strict` asks for
    /// strict validation where the provider supports it.
    JsonSchema {
        name: String,
        schema: serde_json::Value,
        #[serde(default)]
        strict: bool,
    },
    /// The reply must be a JSON object (no schema).
    JsonObject,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Payload {
    Chat {
        messages: Vec<Message>,
        #[serde(skip_serializing_if = "Option::is_none")]
        system: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_tokens: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        temperature: Option<f32>,
        /// Tool definitions the model may call. Empty disables
        /// tool calling for this turn even if the underlying
        /// provider would otherwise advertise tools.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tools: Vec<ToolDefinition>,
        /// Constrain the reply to a JSON Schema / JSON object (gh#97).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_format: Option<ResponseFormat>,
        /// Force / forbid / select tool calling this turn (gh#97).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_choice: Option<ToolChoice>,
        /// Nucleus sampling (gh#97). `None` ⇒ provider default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        top_p: Option<f32>,
        /// Stop sequences (gh#97). Empty ⇒ none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        stop: Vec<String>,
        /// Deterministic seed (gh#97). `None` ⇒ provider default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seed: Option<u64>,
        /// Ask the provider to cache this request's prompt prefix (gh#203).
        /// Anthropic wires `cache_control` on the first message; providers
        /// that cache automatically (OpenAI) or have no equivalent record
        /// the loss on the response's `degraded` flag instead of caching.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cacheable: bool,
        /// Enable provider reasoning/thinking for this turn (gh#203).
        /// Each adapter wires the mode its provider speaks; an unhonoured
        /// mode is recorded on the response's `degraded` flag.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking: Option<ThinkingConfig>,
    },
    Embed {
        texts: Vec<String>,
    },
    /// Text reranking (gh#208): score candidate documents against a query
    /// and return them best-first. The adapter answers with ranked input
    /// indices + scores (see [`super::io::RerankResponse`]); `top_n` caps
    /// the returned ranking when set.
    Rerank {
        query: String,
        documents: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        top_n: Option<usize>,
    },
    Stt {
        /// Raw audio bytes, base64-encoded for serde.
        #[serde(with = "base64_serde")]
        audio: Vec<u8>,
        #[serde(skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        /// Audio format: "mp3", "wav", "webm", "m4a".
        #[serde(default = "default_audio_format")]
        format: String,
    },
    Tts {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        voice: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        speed: Option<f32>,
        #[serde(default = "default_tts_format")]
        output_format: AudioFormat,
    },
    ImageGenerate {
        prompt: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        size: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        quality: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        style: Option<String>,
        #[serde(default = "default_image_count")]
        n: u8,
    },
    VideoGenerate {
        prompt: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_secs: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        resolution: Option<String>,
    },
    /// System One decision call (gh#72): typed questions about one shared
    /// `state`, answered with probabilities. See [`super::decision`].
    Decision {
        state: super::decision::DecisionContent,
        questions: super::decision::DecisionQuestions,
        /// Base64-encoded images shared by every question, in order. Bare
        /// base64 only — no URLs or data URLs. Vision decision models only.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<String>,
        /// Ollama's model keep-alive: a duration string (`"5m"`) or seconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keep_alive: Option<serde_json::Value>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub b64_json: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revised_prompt: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f32>,
}

/// Resolved caller identity for metering/quota (AUTH). The consumer authenticates
/// the caller (OAuth/Kavach), resolves their team + tier, and attaches this —
/// opaque ids only, never tokens. See docs/design/subscription-quota-auth.md.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthContext {
    /// Subject (team/tenant) the call is metered + quota-checked against.
    pub subject_id: Uuid,
    /// Subscription tier label; selects the configured `TierConstraints`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    /// Per-caller caps (gh#241 S16): when set, usage also folds under
    /// `caller.id` and `caller.limits` are reserved against it
    /// alongside — never instead of — the subject's tier quota.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<CallerCaps>,
}

/// A consumer's per-caller metering key and caps (gh#241 S16).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerCaps {
    /// The caller's own key: rows fold under it as well as under the
    /// subject's, and `limits` are checked against it.
    pub id: Uuid,
    /// This caller's own limits, in the same units/windows as tier quota.
    pub limits: Vec<super::config::QuotaLimit>,
}

/// serde default for [`InferenceRequest::allow_fallback`]: an absent field
/// means "walk the chain" (the historical behaviour).
fn default_true() -> bool {
    true
}

/// Per-request provider-routing preferences (SP-ROUTE-1).
///
/// Every knob is optional; an entirely absent `RoutingPreferences` means "use
/// the default" — price-weighted, uptime-aware selection within equal-priority
/// groups (`gateway::strategy::GroupedWeightedStrategy`), which is a no-op on
/// any chain whose admitted candidates have distinct priorities.
///
/// # Order of operations
///
/// Filtering first, then ordering:
///
/// ```text
/// only / ignore  →  sort (or the weighted default)  →  order
/// ```
///
/// [`only`](Self::only) and [`ignore`](Self::ignore) have **no precedence
/// relative to each other** — both are pure predicates over a single candidate,
/// so admission is the commutative conjunction `only_ok && !ignore_match`. What
/// is true, and what the tests pin, is that satisfying `only` does not exempt a
/// candidate from `ignore`.
///
/// [`order`](Self::order) and [`sort`](Self::sort) genuinely *are*
/// sequence-dependent: `order` wins for the candidates it names, and `sort` (or
/// the default weighting) orders the unnamed tail that follows them. Combining
/// them is legal and composable, not an error.
///
/// # Determinism
///
/// With distinct chain priorities routing is deterministic and identical to
/// prior releases. Give two chain entries the **same** priority and they become
/// a load-balanced pool: two *fresh* runs may pick different models. Orchestrator
/// resume is unaffected (a completed model call replays from its journal memo and
/// never re-enters selection). See
/// `docs/features/routing/provider-preferences.md` for the two ways a tie can
/// arise unintentionally.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct RoutingPreferences {
    /// Replace the default weighted ordering with a deterministic sort.
    /// See [`SortKey`] — `Price` overrides `priority` outright, while the two
    /// metric sorts move only the candidates they have measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<SortKey>,
    /// Allowlist. AND across non-empty axes (see [`CandidateSet`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<CandidateSet>,
    /// Denylist. OR across non-empty axes (see [`CandidateSet`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignore: Option<CandidateSet>,
    /// Explicit try-order, layered on top of whichever strategy ran. A stable
    /// re-rank by matched-ref index — it never FILTERS; `only`/`ignore` are the
    /// knobs that restrict.
    ///
    /// **First matching ref wins.** A candidate takes the rank of the FIRST
    /// [`CandidateRef`] it matches, not the last, so
    /// `[{model: "charlie"}, {router: "north"}]` reads *"charlie, then the rest
    /// of north"*: charlie matches both refs, takes rank 0, and keeps its lead
    /// over the other north candidates at rank 1. Candidates matching no entry
    /// rank last and follow as fallbacks.
    ///
    /// **Two inert forms**, neither an error:
    ///
    /// - `Some(vec![])` — no ref to match, so every candidate ranks last and the
    ///   strategy's order survives intact.
    /// - `Some(vec![CandidateRef::default()])` — an all-wildcard ref matches
    ///   *every* candidate, so all of them tie at rank 0 and the strategy's
    ///   relative order is preserved.
    ///
    /// The second carries a trap: **a default (all-wildcard) ref placed first
    /// shadows every later ref**, because first-match-wins hands every candidate
    /// rank 0 before any subsequent ref is consulted.
    /// `[CandidateRef::default(), CandidateRef { model: Some("charlie"), .. }]`
    /// does not promote charlie.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<Vec<CandidateRef>>,
    /// A **measured** try-order, supplied by the caller from evidence the gateway
    /// does not hold: which model scores best on this kind of task.
    ///
    /// The gateway never invents one, never stores one and never fills a default
    /// in: `None` is the whole of the previous behaviour, byte for byte. When it
    /// is present it is applied by the SAME stable re-rank `order` uses, after
    /// the strategy has ordered the admitted candidates — so it is a preference
    /// over survivors, not an admission rule.
    ///
    /// # Why it is not just `order`
    ///
    /// `order` is an operator's authored sequence. A ranking is a *claim* with
    /// provenance: the category it was measured for, the artifact revision, when
    /// it was generated. Keeping them apart means the trace can say whether a
    /// call's sequence was authored or measured, and means a caller cannot pass
    /// two orderings and have one silently win — the pair is rejected (see
    /// `Gateway`'s entry points).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ranking: Option<Ranking>,
}

/// A caller-supplied, measured preference over the candidates that survive
/// admission (see [`RoutingPreferences::ranking`]).
///
/// **It never filters and never resurrects.** `only`, `ignore` and the gates
/// decide who is admitted; a ranking only permutes them. A candidate skipped for
/// a closed breaker, a cooldown, a lockout, an exhausted budget or a context
/// window stays skipped however highly it is ranked — otherwise a ranking would
/// be a way to bypass every gate in the pipeline by simply naming a dead model.
///
/// **Unmatched refs are inert.** An artifact's roster drifts from a tenant's
/// availability by design, so a ref naming a model this deployment does not have
/// is recorded in the trace and otherwise ignored, never an error.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct Ranking {
    /// What this order was measured for, e.g. `"planner.select"`. Free-form:
    /// the gateway only records it.
    pub category: String,
    /// Best first. The same [`CandidateRef`] grammar and first-match-wins rule
    /// as [`RoutingPreferences::order`].
    pub preferred: Vec<CandidateRef>,
    /// Where it came from. Recorded, never consulted for ordering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<RankingSource>,
}

/// Provenance for a [`Ranking`]: enough to re-derive where an order came from
/// after the fact, and nothing the ordering itself reads.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct RankingSource {
    /// The artifact or table the rows live in, e.g.
    /// `"torii:catalog.model_rankings"`.
    pub artifact: String,
    /// The artifact's monotonic revision, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// Unix seconds the artifact was generated, when it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_at: Option<i64>,
}

/// Which deterministic ordering replaces the weighted default
/// ([`RoutingPreferences::sort`]).
///
/// `Price` and the two metric sorts behave differently on purpose, and the
/// difference is worth knowing before reading a `RoutingDecision`:
///
/// - `Price` sorts **every** candidate and therefore **overrides the operator's
///   authored `priority` entirely**. That is what an explicit sort means — load
///   balancing switches off and the router tries candidates strictly in the
///   named order.
/// - `Latency` / `Throughput` sort only the **measured subset**, within the
///   indices that subset already occupies. Unmeasured candidates never move, so
///   a cold process returns exactly priority order and a partially-observed
///   chain is a monotone interpolation between the two. "Measured" means at
///   least `ResilienceConfig::min_samples` live observations *of that metric*.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortKey {
    /// Ascending estimated cost across the whole chain, free first, ties broken
    /// by authored priority. Overrides `priority`. An unpriced model is free; a
    /// non-finite estimate sorts LAST, not first — an unusable price is not a
    /// price, and treating it as free would let a broken figure win the cheapest
    /// slot.
    Price,
    /// Ascending — fastest (lowest mean latency) measured candidate first.
    Latency,
    /// Descending — highest mean tokens/sec measured candidate first.
    Throughput,
}

/// A set of candidates named on either axis, used by both
/// [`RoutingPreferences::only`] and [`RoutingPreferences::ignore`].
///
/// The two axes are SEPARATE because the endpoint key `"{router}:{model}"`
/// cannot be parsed back — model ids contain colons (`"ollama:gemma3:27b"`).
/// There is therefore no flat `provider:model` selector namespace; name the two
/// parts separately.
///
/// **An EMPTY list is "don't care" on that axis — not "match nothing".**
/// `only: {routers: ["anthropic"]}` admits every anthropic candidate whatever
/// its model.
///
/// # The two knobs read this type differently
///
/// - **`only` is AND across non-empty axes.** A candidate is admitted iff it
///   satisfies *every* non-empty list.
/// - **`ignore` is OR across non-empty axes.** A candidate is excluded iff it is
///   named on *any* axis.
///
/// The asymmetry is deliberate — it is how an operator says these aloud. "Only
/// these routers and only these models" is a conjunction; "ignore this router
/// and that model" is a disjunction. An AND-ed `ignore` would exclude only the
/// single named *pair*, which nobody means.
///
/// | preference | candidate | admitted? |
/// |---|---|---|
/// | `only: {routers: [anthropic], models: [claude-haiku]}` | `anthropic:claude-haiku` | yes |
/// | same | `anthropic:claude-opus` | no — the model axis binds |
/// | same | `bedrock:claude-haiku` | no — the router axis binds |
/// | `only: {routers: [anthropic]}` | `anthropic:anything` | yes — empty axis is don't-care |
/// | `ignore: {routers: [ollama], models: [claude-opus]}` | `ollama:gemma3:27b` | no — router match |
/// | same | `anthropic:claude-opus` | no — model match |
/// | same | `anthropic:claude-haiku` | yes — neither axis matched |
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct CandidateSet {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
}

/// One position in an explicit sequence ([`RoutingPreferences::order`]).
///
/// A ref matches a candidate iff every **present** field equals the candidate's;
/// an ABSENT field is a wildcard. So `{router: "anthropic"}` means "every
/// anthropic candidate, here", and `CandidateRef::default()` (both fields
/// absent) matches everything.
///
/// **A router-only ref lifts every model on that router across priority tiers.**
/// `order: [{router: "anthropic"}]` puts *all* anthropic candidates ahead of
/// everything else regardless of their authored `priority`. That is correct and
/// caller-explicit — but it is precisely the cross-group reordering
/// `GroupedWeightedStrategy` refuses to do on its own, which only ever reorders
/// WITHIN a priority group. Reach for it deliberately.
///
/// See [`RoutingPreferences::order`] for first-match-wins and the two inert
/// forms.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct CandidateRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub router: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Clone, Deserialize)]
pub struct InferenceRequest {
    pub capability: Capability,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub router: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chain: Option<String>,
    pub payload: Payload,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<f64>,
    /// Caller identity for metering/quota. `None` ⇒ unauthenticated (recorded
    /// without a subject; no quota enforced).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthContext>,
    /// Address a named fan-out panel from `GatewayConfig::panels` (gh#19).
    /// Consumed by `Gateway::execute_panel_addressed`; the single-response
    /// `execute` ignores it. `None` ⇒ not a panel request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel: Option<String>,
    /// Address a named consensus workflow from `GatewayConfig::consensus`
    /// (gh#19). Consumed by `Gateway::execute_consensus_addressed`. `None` ⇒
    /// not a consensus request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consensus: Option<String>,
    /// When `false`, only the **primary** candidate is attempted — the engine
    /// will not step down the fallback chain on error. Lets a consumer honor a
    /// workspace "automatic fallback" policy that is switched off. Defaults to
    /// `true` (absent ⇒ walk the chain, preserving prior behaviour).
    #[serde(default = "default_true")]
    pub allow_fallback: bool,
    /// Per-call provider credentials (router id → key), opaque to the engine.
    /// An entry for the dispatched router replaces that router's own credential
    /// for that attempt, unary or streamed: it lands in `RouterConfig.bearer_token`
    /// on a bearer-marked router, else in `RouterConfig.api_key`, and the config
    /// the adapter is called with for that attempt has the router's other key
    /// slots (`api_key`, `api_key_env`) empty. The tenant-aware consumer resolves
    /// the caller's key and fills this per request, so the engine stays
    /// tenant-agnostic. Redacted in `Debug`.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub credentials: HashMap<String, String>,
    /// What to do for a candidate whose router has no entry in `credentials`
    /// (gh#240). The default keeps the pre-gh#240 behaviour: the router's own
    /// credential serves the attempt.
    #[serde(
        default,
        skip_serializing_if = "CredentialPolicy::is_operator_fallback"
    )]
    pub credential_policy: CredentialPolicy,
    /// Per-request provider-routing preferences (SP-ROUTE-1). `None` ⇒ the
    /// default strategy; the wire format is byte-identical to before this slice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<RoutingPreferences>,
    /// Caller-supplied correlation id (gh#106): used verbatim as the
    /// `ExecutionTrace::request_id` when set, so a gateway call links back to
    /// the orchestrator run / effect that made it. `None` ⇒ the engine
    /// generates one per dispatch (tracing still logs it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation_id: Option<String>,
    /// Per-request deadline (gh#96), in milliseconds. When `Some(d)`, the
    /// engine bounds each candidate attempt on the non-streaming `execute`
    /// path with `tokio::time::timeout(d)` — an attempt that overruns ends
    /// as [`crate::types::error::GatewayError::Timeout`] and walks the fallback chain like any
    /// other timeout. `None` ⇒ no per-request bound; the router's
    /// `timeout_ms` (and the adapter client's default) still apply inside
    /// the adapter. This is how one router serves mixed deadlines — e.g. a
    /// slow local model on a long call alongside fast chains on the same
    /// router. Streaming attempts are not bounded by this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Attribution for the recorded inference-call ledger row (gh#208):
    /// the session this call belongs to, when the caller groups calls into
    /// one. The engine copies it onto every terminal row it records (success
    /// or failure) and onto streamed rows, so
    /// `GatewayStore::get_inference_calls_by_session` can return them. `None`
    /// ⇒ unattributed; the row is recorded with `session_id: None` and the
    /// session-keyed read never returns it. Absent on the wire ⇒ `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<Uuid>,
    /// Attribution for the recorded ledger row (gh#208): the project this
    /// call belongs to. Copied onto every terminal row like
    /// [`Self::session_id`]; `None` ⇒ unattributed. Absent on the wire ⇒
    /// `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<Uuid>,
}

impl InferenceRequest {
    /// Inherit `request`'s per-caller credentials and credential policy
    /// (gh#240 S8), and nothing else: compound paths (addressed consensus
    /// legs) present the caller's credential, while `auth`, `budget`,
    /// `session_id`, `project_id`, `correlation_id`, `timeout_ms` and
    /// `routing` stay this request's own.
    pub fn inherit_caller_credentials(&mut self, request: &InferenceRequest) {
        self.credentials = request.credentials.clone();
        self.credential_policy = request.credential_policy;
    }
}

/// Manual `Serialize` (gh#240 S6): mirrors the derive's output exactly —
/// same field order, same `skip_serializing_if` conditions — with one
/// refusal: a request carrying per-request credentials cannot be serialized
/// at all. Credentials are bearer secrets; serializing one would put the
/// secret on a wire, a disk journal, or a metrics payload, and the refusal
/// is structural (a custom serde error at the `credentials` arm), not a
/// convention consumers must remember. Deserialization is unchanged, so a
/// credential-free wire request still loads (`credentials` defaults empty).
/// `WireRequest` wraps this type, so it refuses identically.
impl Serialize for InferenceRequest {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::{Error as _, SerializeStruct as _};

        let len = 3
            + usize::from(self.model.is_some())
            + usize::from(self.router.is_some())
            + usize::from(self.chain.is_some())
            + usize::from(self.budget.is_some())
            + usize::from(self.auth.is_some())
            + usize::from(self.panel.is_some())
            + usize::from(self.consensus.is_some())
            + usize::from(!self.credentials.is_empty())
            + usize::from(!self.credential_policy.is_operator_fallback())
            + usize::from(self.routing.is_some())
            + usize::from(self.correlation_id.is_some())
            + usize::from(self.timeout_ms.is_some())
            + usize::from(self.session_id.is_some())
            + usize::from(self.project_id.is_some());

        let mut state = serializer.serialize_struct("InferenceRequest", len)?;
        state.serialize_field("capability", &self.capability)?;
        if self.model.is_some() {
            state.serialize_field("model", &self.model)?;
        }
        if self.router.is_some() {
            state.serialize_field("router", &self.router)?;
        }
        if self.chain.is_some() {
            state.serialize_field("chain", &self.chain)?;
        }
        state.serialize_field("payload", &self.payload)?;
        if self.budget.is_some() {
            state.serialize_field("budget", &self.budget)?;
        }
        if self.auth.is_some() {
            state.serialize_field("auth", &self.auth)?;
        }
        if self.panel.is_some() {
            state.serialize_field("panel", &self.panel)?;
        }
        if self.consensus.is_some() {
            state.serialize_field("consensus", &self.consensus)?;
        }
        state.serialize_field("allow_fallback", &self.allow_fallback)?;
        if !self.credentials.is_empty() {
            return Err(S::Error::custom(
                "`credentials` is not serializable: InferenceRequest carries per-request credentials",
            ));
        }
        if !self.credential_policy.is_operator_fallback() {
            state.serialize_field("credential_policy", &self.credential_policy)?;
        }
        if self.routing.is_some() {
            state.serialize_field("routing", &self.routing)?;
        }
        if self.correlation_id.is_some() {
            state.serialize_field("correlation_id", &self.correlation_id)?;
        }
        if self.timeout_ms.is_some() {
            state.serialize_field("timeout_ms", &self.timeout_ms)?;
        }
        if self.session_id.is_some() {
            state.serialize_field("session_id", &self.session_id)?;
        }
        if self.project_id.is_some() {
            state.serialize_field("project_id", &self.project_id)?;
        }
        state.end()
    }
}

/// Custom `Debug` that never prints credential secret values — `credentials`
/// renders as the sorted set of router names it overrides (values redacted),
/// mirroring `RouterConfig`'s key-hiding Debug. All other fields are verbatim.
impl std::fmt::Debug for InferenceRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InferenceRequest")
            .field("capability", &self.capability)
            .field("model", &self.model)
            .field("router", &self.router)
            .field("chain", &self.chain)
            .field("payload", &self.payload)
            .field("budget", &self.budget)
            .field("auth", &self.auth)
            .field("panel", &self.panel)
            .field("consensus", &self.consensus)
            .field("routing", &self.routing)
            .field("correlation_id", &self.correlation_id)
            .field("timeout_ms", &self.timeout_ms)
            .field("session_id", &self.session_id)
            .field("project_id", &self.project_id)
            .field("allow_fallback", &self.allow_fallback)
            .field(
                "credentials",
                &self
                    .credentials
                    .keys()
                    .collect::<std::collections::BTreeSet<_>>(),
            )
            .field("credential_policy", &self.credential_policy)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InferenceResponse {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embeddings: Option<Vec<Vec<f32>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcription: Option<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "option_base64_serde",
        default
    )]
    pub audio: Option<Vec<u8>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<ImageResult>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub videos: Option<Vec<VideoResult>>,
    /// Decision answers keyed by question name ([`Capability::Decision`]).
    /// Each answer's `confidence` is probability concentration, not correctness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decisions: Option<super::decision::DecisionAnswers>,
    /// Reranked candidate documents, best first ([`Capability::TextRerank`],
    /// gh#208). Each entry names the candidate by its input index with the
    /// model's relevance score. `None` for every non-rerank capability;
    /// absent from wire JSON written before the field existed (deserializes
    /// defaulted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reranked: Option<Vec<super::io::RerankedDocument>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    /// Tool calls emitted by the assistant for this turn. Empty when
    /// the model returned plain text. Caller is expected to dispatch
    /// each call and feed the results back via a follow-up request
    /// containing one [`Message::tool_result`] per call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_cost: Option<CostEstimate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_cost: Option<Cost>,
    /// Normalised finish reason for chat turns (gh#202): lets a non-streaming
    /// caller tell a complete answer (`stop`) from a token-cap truncation
    /// (`length`) or a policy stop (`content_filter`). `None` when the
    /// provider reported no stop token, and absent from wire JSON written
    /// before the field existed (deserializes defaulted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<FinishReason>,
    pub attempts: Vec<Attempt>,
    /// Why the candidates were tried in the order they were (SP-ROUTE-1 AC10).
    ///
    /// The mirror of [`InferenceRequest::routing`]: that field is what the
    /// caller ASKED for, this one is what the router actually did with it. `None`
    /// when no strategy ran — a direct router+model request orders nothing.
    ///
    /// Carried on the response AND on the [`ExecutionTrace`] the engine
    /// persists beside the call row (System One §9.6), because the two are read
    /// by different audiences: a store-less embedder has only the response in
    /// hand, while a recorded trace is where the explanation is durable per call
    /// — and, for a run, the only place its category and ranking revision can be
    /// read back at all.
    ///
    /// **Not available on the streaming path.** `Gateway::execute_stream`
    /// selects with the full preferences — `only`/`ignore` filtering and every
    /// ordering knob apply — but returns a stream of `StreamEvent`s rather than
    /// an `InferenceResponse`, so a streamed request has no explanation to read.
    /// A known gap, not an oversight.
    ///
    /// `default` is belt-and-braces — serde already resolves a missing
    /// `Option<T>` field to `None`.
    ///
    /// Boxed on purpose (gh#208): `RoutingDecision` is 168 B, and an
    /// `InferenceResponse` rides nested futures (executor drive → loop →
    /// node → dispatch → gateway) on the current-thread runtime, where every
    /// byte per response lands on the 2-MiB test-thread stack at thousands
    /// of nested frames. `Box` keeps the decision off the stack; wire JSON
    /// is identical.
    ///
    /// [`ExecutionTrace`]: super::trace::ExecutionTrace
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<Box<RoutingDecision>>,
    /// `Some` on every `Ok` returned by `Gateway::execute` (gh#241
    /// S6b). `None` only on values built outside the engine or
    /// deserialized from JSON written before this field existed.
    /// Boxed for the same stack-size reason as `routing`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<Box<Attribution>>,
}

#[derive(Debug, Clone)]
pub struct StreamChunk {
    pub content: String,
    pub finish_reason: Option<String>,
    pub usage: Option<TokenUsage>,
    /// Tool calls that finalised on this chunk. Empty on every
    /// chunk until the stream resolves them — adapters accumulate
    /// fragmented argument JSON internally (via
    /// [`StreamingToolCall`]) and emit the assembled calls in the
    /// terminal chunk that carries `finish_reason`.
    pub tool_calls: Vec<ToolCall>,
}

/// Per-call accumulator used by the streaming layer in each
/// adapter. OpenAI emits `tool_calls` deltas keyed by index;
/// Anthropic emits `content_block_delta` events with
/// `input_json_delta` fragments; Bedrock streams `ToolUseBlockDelta`
/// with partial JSON. All three share the same problem — name + id
/// arrive once on the opening event and argument JSON arrives as a
/// sequence of string fragments that the caller would have to
/// concatenate. The accumulator captures that intermediate state.
#[derive(Debug, Default, Clone)]
pub struct StreamingToolCall {
    pub id: Option<String>,
    pub name: Option<String>,
    pub arguments_buffer: String,
}

impl StreamingToolCall {
    /// Build a fresh accumulator pre-populated with id + name, as
    /// they're emitted on the opening event of every provider's
    /// streaming tool-call format.
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: Some(id.into()),
            name: Some(name.into()),
            arguments_buffer: String::new(),
        }
    }

    /// Append a partial JSON-arguments fragment to the buffer.
    pub fn push_arguments(&mut self, fragment: &str) {
        self.arguments_buffer.push_str(fragment);
    }

    /// Materialise a complete [`ToolCall`] when both `id` and `name`
    /// have arrived. Returns `None` if either is still missing —
    /// safer than emitting half-formed calls.
    pub fn finalize(self) -> Option<ToolCall> {
        let id = self.id?;
        let name = self.name?;
        let arguments = if self.arguments_buffer.is_empty() {
            "{}".to_string()
        } else {
            self.arguments_buffer
        };
        Some(ToolCall {
            id,
            name,
            arguments,
        })
    }
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    Chunk {
        content: String,
        /// Tool calls observed in this delta (gh#103). Empty for plain
        /// text deltas; the streaming adapters fill these in as
        /// `tool_calls` deltas arrive, with raw `arguments` fragments when
        /// the provider streams them incrementally.
        tool_calls: Vec<ToolCall>,
        /// Provider finish reason for this delta when it carries one
        /// (`"tool_calls"`, `"stop"`, `"length"`, …). `None` for deltas
        /// that predate the field or carry no reason.
        finish_reason: Option<String>,
    },
    ProviderSwitch {
        from_adapter: String,
        from_model: String,
        to_adapter: String,
        to_model: String,
        reason: String,
    },
    Done {
        model: String,
        /// The finished call's attribution (gh#241 S8): usage, priced
        /// cost and basis, and the charge — replacing the ambiguous
        /// zero-means-unknown `tokens`/`cost` scalars. Boxed to match
        /// the `InferenceResponse::routing` precedent.
        attribution: Box<Attribution>,
        /// Why these candidates came out in this order — the same
        /// [`RoutingDecision`] `execute` puts on [`InferenceResponse::routing`].
        /// `None` when no strategy ordered anything (a tier-1 direct request).
        ///
        /// [`RoutingDecision`]: crate::types::trace::RoutingDecision
        /// [`InferenceResponse::routing`]: InferenceResponse::routing
        routing: Option<crate::types::trace::RoutingDecision>,
    },
    Error {
        code: String,
        message: String,
        /// Wall-clock instant after which a durable pause may resume, mirroring
        /// [`crate::types::error::GatewayError::AllGated`]. `Some` only when the
        /// terminal error is an all-gated exhaustion whose gates are timed;
        /// `None` for every other error (plain provider failure, mid-stream
        /// fault, terminal all-gated needing human action).
        resume_after: Option<chrono::DateTime<chrono::Utc>>,
        /// The failed call's attribution (gh#241 S9), mirroring
        /// [`GatewayError::attribution()`](crate::types::error::GatewayError::attribution):
        /// `Some` exactly when a failed ledger row was built for this
        /// call; `None` when no attempt was made (gate rejection,
        /// no candidates) — never a fabricated zero.
        attribution: Option<Box<Attribution>>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_credential_values_but_shows_routers() {
        let mut req = InferenceRequest {
            capability: Capability::TextChat,
            model: None,
            router: None,
            chain: None,
            payload: Payload::Chat {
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
            },
            budget: None,
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: true,
            credentials: HashMap::new(),
            credential_policy: Default::default(),
            routing: None,
            correlation_id: None,
            timeout_ms: None,
            session_id: None,
            project_id: None,
        };
        req.credentials
            .insert("openai".to_string(), "sk-super-secret-value".to_string());
        let dbg = format!("{req:?}");
        assert!(
            !dbg.contains("sk-super-secret-value"),
            "credential value must not appear in Debug: {dbg}"
        );
        assert!(
            dbg.contains("openai"),
            "router name should appear so the override is debuggable: {dbg}"
        );
    }

    /// The hand-written `Debug` impl claims (in its doc comment) that every
    /// field but `credentials` prints verbatim. Enumerate the field names so a
    /// dropped `.field(...)` call — including on the NEXT field someone adds —
    /// fails this test rather than silently shrinking the impl.
    #[test]
    fn debug_prints_every_field() {
        let req = InferenceRequest {
            capability: Capability::TextChat,
            model: None,
            router: None,
            chain: None,
            payload: Payload::Chat {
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
            },
            budget: None,
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: true,
            credentials: HashMap::new(),
            credential_policy: Default::default(),
            routing: Some(RoutingPreferences {
                sort: Some(SortKey::Latency),
                ..Default::default()
            }),
            correlation_id: None,
            timeout_ms: None,
            session_id: None,
            project_id: None,
        };
        let dbg = format!("{req:?}");
        for field in [
            "capability",
            "model",
            "router",
            "chain",
            "payload",
            "budget",
            "auth",
            "panel",
            "consensus",
            "routing",
            "correlation_id",
            "allow_fallback",
            "credentials",
            "credential_policy",
        ] {
            // Match on the `debug_struct` separator (`"field: "`), not the bare
            // name — a bare-name match is satisfied by an unrelated field whose
            // own name contains this one as a substring (`"route"` inside
            // `"router: None"`; `"router"`/`"model"` inside `"routers: [...]"` /
            // `"models: [...]"`), so it would pass even with the `.field(...)`
            // call for THIS field deleted.
            assert!(
                dbg.contains(&format!("{field}: ")),
                "hand-written Debug dropped `{field}`: {dbg}"
            );
        }
        assert!(
            dbg.contains("Latency"),
            "routing value must be visible: {dbg}"
        );
    }

    #[test]
    fn credential_policy_defaults_to_operator_fallback_and_is_absent_from_the_wire() {
        let req = InferenceRequest {
            capability: Capability::TextChat,
            model: None,
            router: None,
            chain: None,
            payload: Payload::Chat {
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
            },
            budget: None,
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: true,
            credentials: HashMap::new(),
            credential_policy: Default::default(),
            routing: None,
            correlation_id: None,
            timeout_ms: None,
            session_id: None,
            project_id: None,
        };
        assert_eq!(req.credential_policy, CredentialPolicy::OperatorFallback);
        let wire = serde_json::to_string(&req).unwrap();
        assert!(
            !wire.contains("credential_policy"),
            "the default policy must not change the wire shape: {wire}"
        );
        let back: InferenceRequest = serde_json::from_str(&wire).unwrap();
        assert_eq!(back.credential_policy, CredentialPolicy::OperatorFallback);
    }

    fn pin_request() -> InferenceRequest {
        InferenceRequest {
            capability: Capability::TextChat,
            model: Some("claude-sonnet".to_string()),
            router: None,
            chain: None,
            payload: Payload::Chat {
                messages: vec![Message::text(MessageRole::User, "Hello")],
                system: Some("You are helpful.".to_string()),
                max_tokens: Some(1024),
                temperature: Some(0.7),
                tools: Vec::new(),
                response_format: None,
                tool_choice: None,
                top_p: None,
                stop: Vec::new(),
                seed: None,
                cacheable: false,
                thinking: None,
            },
            budget: Some(1.0),
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: true,
            credentials: Default::default(),
            credential_policy: Default::default(),
            routing: None,
            correlation_id: None,
            timeout_ms: None,
            session_id: None,
            project_id: None,
        }
    }

    #[test]
    fn serializing_a_request_with_credentials_is_refused() {
        let mut request = pin_request();
        request
            .credentials
            .insert("openai".to_string(), "sk-live-secret-value".to_string());
        let err = serde_json::to_string(&request).expect_err("credentials refuse serialization");
        assert!(
            err.to_string()
                .contains("`credentials` is not serializable: InferenceRequest carries per-request credentials"),
            "refusal names the reason: {err}"
        );
        assert!(
            !err.to_string().contains("sk-live-secret-value"),
            "the refusal never echoes the credential: {err}"
        );
    }

    #[test]
    fn serializing_a_request_without_credentials_is_unchanged() {
        let wire = serde_json::to_string(&pin_request()).unwrap();
        assert_eq!(
            wire,
            r#"{"capability":"text_chat","model":"claude-sonnet","payload":{"type":"chat","messages":[{"role":"user","content":{"type":"text","text":"Hello"}}],"system":"You are helpful.","max_tokens":1024,"temperature":0.7},"budget":1.0,"allow_fallback":true}"#,
            "the manual Serialize impl mirrors the derive output byte for byte"
        );
    }

    #[test]
    fn inherit_caller_credentials_copies_credentials_and_policy_and_nothing_else() {
        let mut source = pin_request();
        source
            .credentials
            .insert("openai".to_string(), "sk-live-secret-value".to_string());
        source.credential_policy = CredentialPolicy::CallerOnly;
        source.budget = Some(9.0);
        source.timeout_ms = Some(1234);
        source.correlation_id = Some("corr-source".to_string());
        source.session_id = Some(uuid::Uuid::new_v4());
        source.project_id = Some(uuid::Uuid::new_v4());

        let mut target = pin_request();
        target.budget = Some(1.0);
        target.timeout_ms = None;
        target.correlation_id = Some("corr-target".to_string());
        let (budget, correlation) = (target.budget, target.correlation_id.clone());

        target.inherit_caller_credentials(&source);

        assert_eq!(target.credentials, source.credentials);
        assert_eq!(target.credential_policy, CredentialPolicy::CallerOnly);
        // Nothing else is inherited.
        assert_eq!(target.budget, budget);
        assert_eq!(target.timeout_ms, None);
        assert_eq!(target.correlation_id, correlation);
        assert_eq!(target.session_id, None);
        assert_eq!(target.project_id, None);
        assert!(target.auth.is_none(), "auth is not inherited");
        assert_eq!(target.routing, None);
    }

    #[test]
    fn serializing_a_caller_only_request_without_credentials_is_unimpeded() {
        let mut request = pin_request();
        request.credential_policy = CredentialPolicy::CallerOnly;
        let wire =
            serde_json::to_string(&request).expect("no credentials: policy alone serializes");
        assert!(
            wire.contains(r#""credential_policy":"caller_only""#),
            "the policy travels without credentials: {wire}"
        );
    }

    #[test]
    fn chat_request_serde() {
        let request = InferenceRequest {
            capability: Capability::TextChat,
            model: Some("claude-sonnet".to_string()),
            router: None,
            chain: None,
            payload: Payload::Chat {
                messages: vec![Message::text(MessageRole::User, "Hello")],
                system: Some("You are helpful.".to_string()),
                max_tokens: Some(1024),
                temperature: Some(0.7),
                tools: Vec::new(),
                response_format: None,
                tool_choice: None,
                top_p: None,
                stop: Vec::new(),
                seed: None,
                cacheable: false,
                thinking: None,
            },
            budget: Some(1.0),
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: true,
            credentials: Default::default(),
            credential_policy: Default::default(),
            routing: None,
            correlation_id: None,
            timeout_ms: None,
            session_id: None,
            project_id: None,
        };

        let json = serde_json::to_string(&request).unwrap();
        let deserialized: InferenceRequest = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.capability, Capability::TextChat);
        assert_eq!(deserialized.model, Some("claude-sonnet".to_string()));
        if let Payload::Chat {
            messages, system, ..
        } = &deserialized.payload
        {
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].role, MessageRole::User);
            assert_eq!(messages[0].as_text(), "Hello");
            assert_eq!(system.as_deref(), Some("You are helpful."));
        } else {
            panic!("Expected Chat payload");
        }
    }

    #[test]
    fn embed_request_serde() {
        let request = InferenceRequest {
            capability: Capability::TextEmbed,
            model: None,
            router: None,
            chain: None,
            payload: Payload::Embed {
                texts: vec!["hello world".to_string()],
            },
            budget: None,
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: true,
            credentials: Default::default(),
            credential_policy: Default::default(),
            routing: None,
            correlation_id: None,
            timeout_ms: None,
            session_id: None,
            project_id: None,
        };

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains(r#""type":"embed""#));

        let deserialized: InferenceRequest = serde_json::from_str(&json).unwrap();
        if let Payload::Embed { texts } = &deserialized.payload {
            assert_eq!(texts.len(), 1);
            assert_eq!(texts[0], "hello world");
        } else {
            panic!("Expected Embed payload");
        }
    }

    #[test]
    fn rerank_request_serde() {
        let request = InferenceRequest {
            capability: Capability::TextRerank,
            model: None,
            router: None,
            chain: None,
            payload: Payload::Rerank {
                query: "cats".to_string(),
                documents: vec!["dogs".to_string(), "cats".to_string()],
                top_n: Some(1),
            },
            budget: None,
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: true,
            credentials: Default::default(),
            credential_policy: Default::default(),
            routing: None,
            correlation_id: None,
            timeout_ms: None,
            session_id: None,
            project_id: None,
        };

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains(r#""type":"rerank""#));

        let deserialized: InferenceRequest = serde_json::from_str(&json).unwrap();
        if let Payload::Rerank {
            query,
            documents,
            top_n,
        } = &deserialized.payload
        {
            assert_eq!(query, "cats");
            assert_eq!(documents.len(), 2);
            assert_eq!(*top_n, Some(1));
        } else {
            panic!("Expected Rerank payload");
        }
    }

    #[test]
    fn response_deserializes_without_finish_reason() {
        // Wire JSON written before `finish_reason` existed must still
        // deserialize, with the new field defaulted to `None`.
        let json = r#"{"success":true,"content":"hi","attempts":[]}"#;
        let deserialized: InferenceResponse = serde_json::from_str(json).unwrap();
        assert_eq!(deserialized.finish_reason, None);
    }

    #[test]
    fn response_round_trips_finish_reason() {
        let json = r#"{"success":true,"content":"hi","attempts":[],"finish_reason":"length"}"#;
        let deserialized: InferenceResponse = serde_json::from_str(json).unwrap();
        assert_eq!(
            deserialized.finish_reason,
            Some(crate::types::io::FinishReason::Length)
        );
        let reserialized = serde_json::to_string(&deserialized).unwrap();
        assert!(reserialized.contains(r#""finish_reason":"length""#));
    }

    #[test]
    fn response_with_attempts() {
        let response = InferenceResponse {
            attribution: None,
            success: true,
            content: Some("Hello!".to_string()),
            embeddings: None,
            transcription: None,
            audio: None,
            images: None,
            videos: None,
            decisions: None,
            reranked: None,
            model: Some("claude-sonnet".to_string()),
            usage: Some(TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                total_tokens: 15,
                cached_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            }),
            tool_calls: Vec::new(),
            estimated_cost: None,
            actual_cost: None,
            finish_reason: None,
            attempts: vec![],
            routing: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        let deserialized: InferenceResponse = serde_json::from_str(&json).unwrap();

        assert!(deserialized.success);
        assert_eq!(deserialized.content, Some("Hello!".to_string()));
        assert!(deserialized.attempts.is_empty());
    }

    fn bare_response() -> InferenceResponse {
        InferenceResponse {
            success: true,
            content: None,
            embeddings: None,
            transcription: None,
            audio: None,
            images: None,
            videos: None,
            decisions: None,
            reranked: None,
            model: None,
            usage: None,
            tool_calls: Vec::new(),
            estimated_cost: None,
            actual_cost: None,
            finish_reason: None,
            attempts: Vec::new(),
            routing: None,
            attribution: None,
        }
    }

    #[test]
    fn a_response_without_attribution_serialises_as_before() {
        let value = serde_json::to_value(bare_response()).expect("serialises");
        assert!(
            value.get("attribution").is_none(),
            "no attribution key when absent: {value}"
        );
    }

    #[test]
    fn a_response_written_before_attribution_still_deserialises() {
        let mut value = serde_json::to_value(bare_response()).expect("serialises");
        value.as_object_mut().expect("object").remove("attribution");
        let back: InferenceResponse =
            serde_json::from_value(value).expect("pre-attribution JSON deserialises");
        assert!(back.attribution.is_none());
    }

    /// A POPULATED routing decision survives the response's serde round-trip.
    ///
    /// Every other response test here sets `routing: None`, which exercises
    /// only the `skip_serializing_if` path — so the nested `Option<f64>`s that
    /// carry the whole explanation were never serialized at all. `reliability`
    /// is the field that matters: `Some(0.0)` coming back as `None` (or the
    /// reverse) inverts the measured-and-dead versus never-measured
    /// distinction, and both directions are present below on purpose.
    #[test]
    fn response_round_trips_a_populated_routing_decision() {
        use super::super::trace::RoutedCandidate;
        let decision = RoutingDecision {
            strategy: "grouped_weighted".to_string(),
            degraded: false,
            ranking: None,
            order: vec![
                RoutedCandidate {
                    endpoint: "anthropic:claude-haiku".to_string(),
                    priority: 1,
                    cost: Some(0.5),
                    reliability: Some(0.0),
                    weight: Some(0.0),
                },
                RoutedCandidate {
                    endpoint: "ollama:gemma3:27b".to_string(),
                    priority: 2,
                    cost: None,
                    reliability: None,
                    weight: None,
                },
            ],
        };
        let response = InferenceResponse {
            attribution: None,
            success: true,
            content: Some("Hello!".to_string()),
            embeddings: None,
            transcription: None,
            audio: None,
            images: None,
            videos: None,
            decisions: None,
            reranked: None,
            model: None,
            usage: None,
            tool_calls: Vec::new(),
            estimated_cost: None,
            actual_cost: None,
            finish_reason: None,
            attempts: vec![],
            routing: Some(Box::new(decision.clone())),
        };

        let json = serde_json::to_string(&response).unwrap();
        let deserialized: InferenceResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(
            deserialized.routing.as_deref(),
            Some(&decision),
            "a whole-value comparison: a per-field check would let the two \
             `Option<f64>`s collapse into each other unnoticed"
        );
        // The endpoint carrying a colon in its MODEL name is not an accident —
        // `"{router}:{model}"` is not uniquely splittable, so nothing may try.
        assert!(json.contains("ollama:gemma3:27b"));
    }

    #[test]
    fn message_text_helper_builds_text_content() {
        let m = Message::text(MessageRole::User, "hello");
        assert_eq!(m.role, MessageRole::User);
        assert_eq!(m.as_text(), "hello");
        assert!(m.tool_calls.is_empty());
        assert!(
            m.attachments.is_empty(),
            "default attachments must be empty"
        );
        match m.content {
            MessageContent::Text { text } => assert_eq!(text, "hello"),
            _ => panic!("expected Text content"),
        }
    }

    #[test]
    fn message_with_attachment_appends_to_attachments_list() {
        let m = Message::text(MessageRole::User, "what's in this?")
            .with_attachment(MediaAttachment::image_url("https://ex.com/cat.jpg"));
        assert_eq!(m.attachments.len(), 1);
        match &m.attachments[0] {
            MediaAttachment::Image { source, mime_type } => {
                assert!(mime_type.is_none(), "url source defaults to None mime type");
                match source {
                    MediaSource::Url { url } => assert_eq!(url, "https://ex.com/cat.jpg"),
                    _ => panic!("expected Url source"),
                }
            }
        }
    }

    #[test]
    fn media_attachment_image_base64_sets_inline_source_and_mime_type() {
        let a = MediaAttachment::image_base64("AAAA", "image/png");
        match a {
            MediaAttachment::Image { source, mime_type } => {
                assert_eq!(mime_type.as_deref(), Some("image/png"));
                match source {
                    MediaSource::Base64 { data } => assert_eq!(data, "AAAA"),
                    _ => panic!("expected Base64 source"),
                }
            }
        }
    }

    #[test]
    fn media_attachment_round_trips_through_serde_as_tagged_enum() {
        let url = MediaAttachment::image_url("https://ex.com/x.png");
        let json = serde_json::to_value(&url).unwrap();
        assert_eq!(json["type"], "image");
        assert_eq!(json["source"]["kind"], "url");
        assert_eq!(json["source"]["url"], "https://ex.com/x.png");

        let inline = MediaAttachment::image_base64("Zm9v", "image/jpeg");
        let json = serde_json::to_value(&inline).unwrap();
        assert_eq!(json["type"], "image");
        assert_eq!(json["source"]["kind"], "base64");
        assert_eq!(json["source"]["data"], "Zm9v");
        assert_eq!(json["mime_type"], "image/jpeg");
    }

    #[test]
    fn message_attachments_omitted_from_json_when_empty() {
        let m = Message::text(MessageRole::User, "hi");
        let json = serde_json::to_value(&m).unwrap();
        assert!(
            json.get("attachments").is_none(),
            "empty attachments should be skipped in the wire shape",
        );
    }

    #[test]
    fn message_attachments_serialize_when_present() {
        let m = Message::text(MessageRole::User, "hi")
            .with_attachment(MediaAttachment::image_url("https://ex.com/a.png"));
        let json = serde_json::to_value(&m).unwrap();
        let arr = json["attachments"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["type"], "image");
    }

    #[test]
    fn message_tool_result_helper_carries_call_id_and_role() {
        let m = Message::tool_result("call_abc", "{\"weather\":\"sunny\"}");
        assert_eq!(m.role, MessageRole::Tool);
        match &m.content {
            MessageContent::ToolResult {
                tool_call_id,
                content,
            } => {
                assert_eq!(tool_call_id, "call_abc");
                assert_eq!(content, "{\"weather\":\"sunny\"}");
            }
            _ => panic!("expected ToolResult content"),
        }
        // as_text exposes the result body for adapters that only
        // understand plain text.
        assert_eq!(m.as_text(), "{\"weather\":\"sunny\"}");
    }

    #[test]
    fn message_content_round_trips_through_serde_as_tagged_enum() {
        let text = Message::text(MessageRole::User, "hi");
        let json = serde_json::to_value(&text).unwrap();
        assert_eq!(json["content"]["type"], "text");
        assert_eq!(json["content"]["text"], "hi");

        let result = Message::tool_result("call_1", "body");
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["content"]["type"], "tool_result");
        assert_eq!(json["content"]["tool_call_id"], "call_1");
        assert_eq!(json["content"]["content"], "body");

        // Round-trip
        let deserialized: Message = serde_json::from_value(json).unwrap();
        assert_eq!(deserialized.role, MessageRole::Tool);
        assert_eq!(deserialized.as_text(), "body");
    }

    #[test]
    fn assistant_message_carries_tool_calls_alongside_content() {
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
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["tool_calls"][0]["id"], "call_1");
        assert_eq!(json["tool_calls"][0]["name"], "get_weather");
        let deserialized: Message = serde_json::from_value(json).unwrap();
        assert_eq!(deserialized.tool_calls.len(), 1);
        assert_eq!(
            deserialized.tool_calls[0].arguments,
            "{\"city\":\"Berlin\"}"
        );
    }

    #[test]
    fn tool_definition_round_trips_with_json_schema_pass_through() {
        let def = ToolDefinition {
            name: "get_weather".into(),
            description: Some("Look up the weather for a city.".into()),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "city": {"type": "string"}
                },
                "required": ["city"]
            }),
        };
        let json = serde_json::to_value(&def).unwrap();
        let back: ToolDefinition = serde_json::from_value(json).unwrap();
        assert_eq!(back, def);
    }

    #[test]
    fn chat_payload_tools_field_omitted_from_json_when_empty() {
        let payload = Payload::Chat {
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
            thinking: None,
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert!(json.get("tools").is_none(), "empty tools should be omitted");
    }

    #[test]
    fn chat_payload_tools_field_serializes_when_present() {
        let payload = Payload::Chat {
            messages: vec![Message::text(MessageRole::User, "hi")],
            system: None,
            max_tokens: None,
            temperature: None,
            tools: vec![ToolDefinition {
                name: "ping".into(),
                description: None,
                input_schema: serde_json::json!({"type": "object"}),
            }],
            response_format: None,
            tool_choice: None,
            top_p: None,
            stop: Vec::new(),
            seed: None,
            cacheable: false,
            thinking: None,
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["tools"][0]["name"], "ping");
    }

    #[test]
    fn chat_payload_deserializes_without_cache_thinking() {
        // Pre-#203 wire JSON has no cacheable/thinking fields; they must
        // default (false / None) rather than fail.
        let json = r#"{"type":"chat","messages":[]}"#;
        let payload: Payload = serde_json::from_str(json).unwrap();
        let Payload::Chat {
            cacheable,
            thinking,
            ..
        } = payload
        else {
            panic!("expected chat payload");
        };
        assert!(!cacheable);
        assert_eq!(thinking, None);
    }

    #[test]
    fn chat_payload_cache_thinking_roundtrips() {
        let payload = Payload::Chat {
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
            cacheable: true,
            thinking: Some(ThinkingConfig::Budget {
                budget_tokens: 4096,
            }),
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["cacheable"], true);
        assert_eq!(json["thinking"]["type"], "budget");
        assert_eq!(json["thinking"]["budget_tokens"], 4096);
        let back: Payload = serde_json::from_value(json).unwrap();
        let Payload::Chat {
            cacheable,
            thinking,
            ..
        } = back
        else {
            panic!("expected chat payload");
        };
        assert!(cacheable);
        assert_eq!(
            thinking,
            Some(ThinkingConfig::Budget {
                budget_tokens: 4096
            })
        );
    }

    #[test]
    fn thinking_effort_roundtrips() {
        let cfg = ThinkingConfig::Effort {
            effort: ReasoningEffort::High,
        };
        let json = serde_json::to_value(&cfg).unwrap();
        assert_eq!(json["type"], "effort");
        assert_eq!(json["effort"], "high");
        let back: ThinkingConfig = serde_json::from_value(json).unwrap();
        assert_eq!(back, cfg);
    }

    #[test]
    fn chat_payload_cache_thinking_omitted_when_unset() {
        let payload = Payload::Chat {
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
            thinking: None,
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert!(
            json.get("cacheable").is_none(),
            "unset cacheable should be omitted"
        );
        assert!(
            json.get("thinking").is_none(),
            "unset thinking should be omitted"
        );
    }

    #[test]
    fn stt_request_serde() {
        let audio_bytes = vec![0xFF, 0xD8, 0x00, 0x10, 0x4A, 0x46];
        let request = InferenceRequest {
            capability: Capability::AudioTranscribe,
            model: Some("whisper-1".to_string()),
            router: None,
            chain: None,
            payload: Payload::Stt {
                audio: audio_bytes.clone(),
                language: Some("en".to_string()),
                format: "wav".to_string(),
            },
            budget: None,
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: true,
            credentials: Default::default(),
            credential_policy: Default::default(),
            routing: None,
            correlation_id: None,
            timeout_ms: None,
            session_id: None,
            project_id: None,
        };

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains(r#""type":"stt""#));

        let deserialized: InferenceRequest = serde_json::from_str(&json).unwrap();
        if let Payload::Stt {
            audio,
            language,
            format,
        } = &deserialized.payload
        {
            assert_eq!(audio, &audio_bytes);
            assert_eq!(language.as_deref(), Some("en"));
            assert_eq!(format, "wav");
        } else {
            panic!("Expected Stt payload");
        }
    }

    #[test]
    fn tts_request_serde() {
        let request = InferenceRequest {
            capability: Capability::AudioGenerate,
            model: Some("tts-1".to_string()),
            router: None,
            chain: None,
            payload: Payload::Tts {
                text: "Hello world".to_string(),
                voice: Some("alloy".to_string()),
                speed: Some(1.0),
                output_format: AudioFormat::Mp3,
            },
            budget: None,
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: true,
            credentials: Default::default(),
            credential_policy: Default::default(),
            routing: None,
            correlation_id: None,
            timeout_ms: None,
            session_id: None,
            project_id: None,
        };

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains(r#""type":"tts""#));

        let deserialized: InferenceRequest = serde_json::from_str(&json).unwrap();
        if let Payload::Tts {
            text,
            voice,
            speed,
            output_format,
        } = &deserialized.payload
        {
            assert_eq!(text, "Hello world");
            assert_eq!(voice.as_deref(), Some("alloy"));
            assert!((speed.unwrap() - 1.0).abs() < f32::EPSILON);
            assert_eq!(*output_format, AudioFormat::Mp3);
        } else {
            panic!("Expected Tts payload");
        }
    }

    #[test]
    fn audio_format_serde() {
        let formats = vec![
            (AudioFormat::Mp3, "\"mp3\""),
            (AudioFormat::Wav, "\"wav\""),
            (AudioFormat::Opus, "\"opus\""),
            (AudioFormat::Pcm, "\"pcm\""),
            (AudioFormat::Flac, "\"flac\""),
        ];

        for (format, expected_json) in formats {
            let json = serde_json::to_string(&format).unwrap();
            assert_eq!(json, expected_json);

            let deserialized: AudioFormat = serde_json::from_str(&json).unwrap();
            assert_eq!(deserialized, format);
        }
    }

    #[test]
    fn response_with_transcription_serde() {
        let response = InferenceResponse {
            attribution: None,
            success: true,
            content: None,
            embeddings: None,
            transcription: Some("Hello world".to_string()),
            audio: None,
            images: None,
            videos: None,
            decisions: None,
            reranked: None,
            model: Some("whisper-1".to_string()),
            usage: None,
            tool_calls: Vec::new(),
            estimated_cost: None,
            actual_cost: None,
            finish_reason: None,
            attempts: vec![],
            routing: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains(r#""transcription":"Hello world""#));

        let deserialized: InferenceResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.transcription.as_deref(), Some("Hello world"),);
        assert!(deserialized.audio.is_none());
    }

    #[test]
    fn response_with_audio_serde() {
        let audio_bytes = vec![0xFF, 0xFB, 0x90, 0x00];
        let response = InferenceResponse {
            attribution: None,
            success: true,
            content: None,
            embeddings: None,
            transcription: None,
            audio: Some(audio_bytes.clone()),
            images: None,
            videos: None,
            decisions: None,
            reranked: None,
            model: Some("tts-1".to_string()),
            usage: None,
            tool_calls: Vec::new(),
            estimated_cost: None,
            actual_cost: None,
            finish_reason: None,
            attempts: vec![],
            routing: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        // Audio should be base64-encoded
        assert!(json.contains("\"audio\""));

        let deserialized: InferenceResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.audio, Some(audio_bytes));
        assert!(deserialized.transcription.is_none());
    }

    #[test]
    fn image_generate_request_serde() {
        let request = InferenceRequest {
            capability: Capability::ImageGenerate,
            model: Some("dall-e-3".to_string()),
            router: None,
            chain: None,
            payload: Payload::ImageGenerate {
                prompt: "A sunset over mountains".to_string(),
                size: Some("1024x1024".to_string()),
                quality: Some("hd".to_string()),
                style: Some("natural".to_string()),
                n: 2,
            },
            budget: None,
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: true,
            credentials: Default::default(),
            credential_policy: Default::default(),
            routing: None,
            correlation_id: None,
            timeout_ms: None,
            session_id: None,
            project_id: None,
        };

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains(r#""type":"image_generate""#));

        let deserialized: InferenceRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.capability, Capability::ImageGenerate);
        if let Payload::ImageGenerate {
            prompt,
            size,
            quality,
            style,
            n,
        } = &deserialized.payload
        {
            assert_eq!(prompt, "A sunset over mountains");
            assert_eq!(size.as_deref(), Some("1024x1024"));
            assert_eq!(quality.as_deref(), Some("hd"));
            assert_eq!(style.as_deref(), Some("natural"));
            assert_eq!(*n, 2);
        } else {
            panic!("Expected ImageGenerate payload");
        }
    }

    #[test]
    fn image_result_serde() {
        let result = ImageResult {
            url: Some("https://example.com/image.png".to_string()),
            b64_json: None,
            revised_prompt: Some("A beautiful sunset over snow-capped mountains".to_string()),
        };

        let json = serde_json::to_string(&result).unwrap();
        let deserialized: ImageResult = serde_json::from_str(&json).unwrap();

        assert_eq!(
            deserialized.url.as_deref(),
            Some("https://example.com/image.png"),
        );
        assert!(deserialized.b64_json.is_none());
        assert_eq!(
            deserialized.revised_prompt.as_deref(),
            Some("A beautiful sunset over snow-capped mountains"),
        );
    }

    #[test]
    fn response_with_images_serde() {
        let response = InferenceResponse {
            attribution: None,
            success: true,
            content: None,
            embeddings: None,
            transcription: None,
            audio: None,
            images: Some(vec![ImageResult {
                url: Some("https://example.com/img.png".to_string()),
                b64_json: None,
                revised_prompt: None,
            }]),
            videos: None,
            decisions: None,
            reranked: None,
            model: Some("dall-e-3".to_string()),
            usage: None,
            tool_calls: Vec::new(),
            estimated_cost: None,
            actual_cost: None,
            finish_reason: None,
            attempts: vec![],
            routing: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("\"images\""));

        let deserialized: InferenceResponse = serde_json::from_str(&json).unwrap();
        assert!(deserialized.images.is_some());
        let images = deserialized.images.unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(
            images[0].url.as_deref(),
            Some("https://example.com/img.png"),
        );
    }

    #[test]
    fn image_generate_defaults() {
        // When n is omitted, it should default to 1
        let json = r#"{"type":"image_generate","prompt":"A cat"}"#;
        let payload: Payload = serde_json::from_str(json).unwrap();

        if let Payload::ImageGenerate {
            prompt,
            n,
            size,
            quality,
            style,
        } = &payload
        {
            assert_eq!(prompt, "A cat");
            assert_eq!(*n, 1);
            assert!(size.is_none());
            assert!(quality.is_none());
            assert!(style.is_none());
        } else {
            panic!("Expected ImageGenerate payload");
        }
    }

    #[test]
    fn video_generate_request_serde() {
        let request = InferenceRequest {
            capability: Capability::VideoGenerate,
            model: None,
            router: None,
            chain: None,
            payload: Payload::VideoGenerate {
                prompt: "A timelapse of a blooming flower".to_string(),
                duration_secs: Some(10),
                resolution: Some("1080p".to_string()),
            },
            budget: None,
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: true,
            credentials: Default::default(),
            credential_policy: Default::default(),
            routing: None,
            correlation_id: None,
            timeout_ms: None,
            session_id: None,
            project_id: None,
        };

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains(r#""type":"video_generate""#));

        let deserialized: InferenceRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.capability, Capability::VideoGenerate);
        if let Payload::VideoGenerate {
            prompt,
            duration_secs,
            resolution,
        } = &deserialized.payload
        {
            assert_eq!(prompt, "A timelapse of a blooming flower");
            assert_eq!(*duration_secs, Some(10));
            assert_eq!(resolution.as_deref(), Some("1080p"));
        } else {
            panic!("Expected VideoGenerate payload");
        }
    }

    #[test]
    fn video_result_serde() {
        let result = VideoResult {
            url: Some("https://example.com/video.mp4".to_string()),
            duration_secs: Some(10.5),
        };

        let json = serde_json::to_string(&result).unwrap();
        let deserialized: VideoResult = serde_json::from_str(&json).unwrap();

        assert_eq!(
            deserialized.url.as_deref(),
            Some("https://example.com/video.mp4"),
        );
        assert!((deserialized.duration_secs.unwrap() - 10.5).abs() < f32::EPSILON);

        // Test with all fields None
        let empty = VideoResult {
            url: None,
            duration_secs: None,
        };
        let json = serde_json::to_string(&empty).unwrap();
        assert_eq!(json, "{}");
    }

    #[test]
    fn response_with_videos_serde() {
        let response = InferenceResponse {
            attribution: None,
            success: true,
            content: None,
            embeddings: None,
            transcription: None,
            audio: None,
            images: None,
            videos: Some(vec![VideoResult {
                url: Some("https://example.com/video.mp4".to_string()),
                duration_secs: Some(5.0),
            }]),
            decisions: None,
            reranked: None,
            model: Some("video-gen-1".to_string()),
            usage: None,
            tool_calls: Vec::new(),
            estimated_cost: None,
            actual_cost: None,
            finish_reason: None,
            attempts: vec![],
            routing: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("\"videos\""));

        let deserialized: InferenceResponse = serde_json::from_str(&json).unwrap();
        assert!(deserialized.videos.is_some());
        let videos = deserialized.videos.unwrap();
        assert_eq!(videos.len(), 1);
        assert_eq!(
            videos[0].url.as_deref(),
            Some("https://example.com/video.mp4"),
        );
        assert!((videos[0].duration_secs.unwrap() - 5.0).abs() < f32::EPSILON);
    }

    #[test]
    fn stt_payload_base64_roundtrip() {
        // Test that Stt audio bytes survive base64 serde round-trip
        let audio_bytes: Vec<u8> = (0..=255).collect();
        let payload = Payload::Stt {
            audio: audio_bytes.clone(),
            language: Some("en".to_string()),
            format: "mp3".to_string(),
        };

        let json = serde_json::to_string(&payload).unwrap();
        let deserialized: Payload = serde_json::from_str(&json).unwrap();

        if let Payload::Stt {
            audio,
            language,
            format,
        } = &deserialized
        {
            assert_eq!(audio, &audio_bytes);
            assert_eq!(language.as_deref(), Some("en"));
            assert_eq!(format, "mp3");
        } else {
            panic!("Expected Stt payload");
        }
    }

    #[test]
    fn tts_payload_default_output_format() {
        // When output_format is omitted in JSON, it should default to mp3
        let json = r#"{"type":"tts","text":"Hello"}"#;
        let payload: Payload = serde_json::from_str(json).unwrap();

        if let Payload::Tts {
            text,
            voice,
            speed,
            output_format,
        } = &payload
        {
            assert_eq!(text, "Hello");
            assert!(voice.is_none());
            assert!(speed.is_none());
            assert_eq!(*output_format, AudioFormat::Mp3);
        } else {
            panic!("Expected Tts payload");
        }
    }

    #[test]
    fn stt_default_audio_format() {
        // When format is omitted in JSON, it should default to "wav"
        use base64::Engine;
        use base64::engine::general_purpose::STANDARD;
        let audio_b64 = STANDARD.encode([0xFFu8, 0xFB]);
        let json = format!(r#"{{"type":"stt","audio":"{}"}}"#, audio_b64);
        let payload: Payload = serde_json::from_str(&json).unwrap();

        if let Payload::Stt { format, .. } = &payload {
            assert_eq!(format, "wav");
        } else {
            panic!("Expected Stt payload");
        }
    }

    #[test]
    fn image_result_all_fields() {
        let result = ImageResult {
            url: Some("https://example.com/img.png".to_string()),
            b64_json: Some("iVBORw0KGgo=".to_string()),
            revised_prompt: Some("A revised prompt".to_string()),
        };

        let json = serde_json::to_string(&result).unwrap();
        let deserialized: ImageResult = serde_json::from_str(&json).unwrap();

        assert_eq!(
            deserialized.url.as_deref(),
            Some("https://example.com/img.png"),
        );
        assert_eq!(deserialized.b64_json.as_deref(), Some("iVBORw0KGgo="));
        assert_eq!(
            deserialized.revised_prompt.as_deref(),
            Some("A revised prompt"),
        );
    }

    #[test]
    fn video_result_roundtrip_all_none() {
        let result = VideoResult {
            url: None,
            duration_secs: None,
        };

        let json = serde_json::to_string(&result).unwrap();
        assert_eq!(json, "{}");

        let deserialized: VideoResult = serde_json::from_str(&json).unwrap();
        assert!(deserialized.url.is_none());
        assert!(deserialized.duration_secs.is_none());
    }

    #[test]
    fn audio_format_display() {
        assert_eq!(AudioFormat::Mp3.to_string(), "mp3");
        assert_eq!(AudioFormat::Wav.to_string(), "wav");
        assert_eq!(AudioFormat::Opus.to_string(), "opus");
        assert_eq!(AudioFormat::Pcm.to_string(), "pcm");
        assert_eq!(AudioFormat::Flac.to_string(), "flac");
    }

    #[test]
    fn response_with_no_audio_field() {
        // Test that response without audio field deserializes correctly
        let json = r#"{"success":true,"attempts":[]}"#;
        let deserialized: InferenceResponse = serde_json::from_str(json).unwrap();
        assert!(deserialized.audio.is_none());
        assert!(deserialized.content.is_none());
        assert!(deserialized.embeddings.is_none());
    }

    #[test]
    fn stream_event_variants() {
        // Verify StreamEvent and StreamChunk structs can be constructed
        let chunk = StreamChunk {
            content: "hello".to_string(),
            finish_reason: Some("stop".to_string()),
            usage: Some(TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                total_tokens: 15,
                cached_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            }),
            tool_calls: Vec::new(),
        };
        assert_eq!(chunk.content, "hello");
        assert_eq!(chunk.finish_reason.as_deref(), Some("stop"));
        assert!(chunk.usage.is_some());
        assert!(chunk.tool_calls.is_empty());

        let event = StreamEvent::Chunk {
            content: "hi".to_string(),
            tool_calls: Vec::new(),
            finish_reason: None,
        };
        match event {
            StreamEvent::Chunk { content, .. } => assert_eq!(content, "hi"),
            _ => panic!("wrong variant"),
        }

        let event = StreamEvent::Done {
            model: "m".to_string(),
            attribution: Box::new(Attribution {
                call_id: uuid::Uuid::new_v4(),
                router: "r".to_string(),
                model: "m".to_string(),
                api_model_id: "m".to_string(),
                usage: None,
                cost: None,
                cost_basis: crate::types::cost::CostBasis::Unpriced,
                cost_estimated: None,
                charged_usd_micros: 0,
                credential_source: None,
            }),
            routing: None,
        };
        match event {
            StreamEvent::Done {
                model, attribution, ..
            } => {
                assert_eq!(model, "m");
                assert_eq!(attribution.model, "m");
                assert!(attribution.cost.is_none());
            }
            _ => panic!("wrong variant"),
        }

        let event = StreamEvent::ProviderSwitch {
            from_adapter: "a".into(),
            from_model: "m1".into(),
            to_adapter: "b".into(),
            to_model: "m2".into(),
            reason: "fallback".into(),
        };
        match event {
            StreamEvent::ProviderSwitch {
                from_adapter,
                to_adapter,
                ..
            } => {
                assert_eq!(from_adapter, "a");
                assert_eq!(to_adapter, "b");
            }
            _ => panic!("wrong variant"),
        }

        let event = StreamEvent::Error {
            code: "500".into(),
            message: "fail".into(),
            resume_after: None,
            attribution: None,
        };
        match event {
            StreamEvent::Error { code, message, .. } => {
                assert_eq!(code, "500");
                assert_eq!(message, "fail");
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn streaming_tool_call_finalises_when_id_and_name_both_set() {
        let mut acc = StreamingToolCall::new("call_1", "get_weather");
        acc.push_arguments("{\"city\":");
        acc.push_arguments("\"Berlin\"}");
        let call = acc.finalize().expect("finalise");
        assert_eq!(call.id, "call_1");
        assert_eq!(call.name, "get_weather");
        assert_eq!(call.arguments, "{\"city\":\"Berlin\"}");
    }

    #[test]
    fn streaming_tool_call_empty_buffer_finalises_to_empty_object_string() {
        let acc = StreamingToolCall::new("call_2", "ping");
        let call = acc.finalize().expect("finalise");
        // An empty args buffer would be invalid JSON; emit `{}` so the
        // gateway-side ToolCall is always a usable JSON object.
        assert_eq!(call.arguments, "{}");
    }

    #[test]
    fn streaming_tool_call_without_id_or_name_does_not_finalise() {
        // OpenAI emits id on the opening delta but Anthropic emits it
        // on content_block_start — if a downstream caller assembles
        // a partial accumulator with only fragments, finalise yields
        // None rather than half-formed calls.
        let acc = StreamingToolCall {
            id: None,
            name: Some("foo".into()),
            arguments_buffer: String::new(),
        };
        assert!(acc.finalize().is_none());

        let acc = StreamingToolCall {
            id: Some("call_1".into()),
            name: None,
            arguments_buffer: String::new(),
        };
        assert!(acc.finalize().is_none());
    }

    #[test]
    fn auth_context_roundtrip_and_optional_tier() {
        let id = Uuid::new_v4();
        let ctx = AuthContext {
            subject_id: id,
            tier: Some("pro".into()),
            caller: None,
        };
        let json = serde_json::to_string(&ctx).unwrap();
        let back: AuthContext = serde_json::from_str(&json).unwrap();
        assert_eq!(back.subject_id, id);
        assert_eq!(back.tier.as_deref(), Some("pro"));

        // tier omitted ⇒ None.
        let back2: AuthContext =
            serde_json::from_str(&format!("{{\"subject_id\":\"{id}\"}}")).unwrap();
        assert!(back2.tier.is_none());

        // gh#241 S16: without a caller the field is absent from the
        // wire shape entirely (byte-identical to pre-S16); with one,
        // id and limits round-trip.
        assert!(!json.contains("caller"), "no caller key when unset: {json}");
        let caller_id = Uuid::new_v4();
        let with_caller = AuthContext {
            subject_id: id,
            tier: None,
            caller: Some(CallerCaps {
                id: caller_id,
                limits: vec![crate::types::config::QuotaLimit {
                    unit: crate::types::config::MeterUnit::Requests,
                    window: crate::types::config::Window::Day,
                    limit: 3,
                }],
            }),
        };
        let json = serde_json::to_string(&with_caller).unwrap();
        let back: AuthContext = serde_json::from_str(&json).unwrap();
        let caller = back.caller.expect("caller round-trips");
        assert_eq!(caller.id, caller_id);
        assert_eq!(caller.limits.len(), 1);
        assert_eq!(caller.limits[0].limit, 3);
    }

    #[test]
    fn inference_request_omits_auth_when_none() {
        // `auth` is skipped when absent, so authenticated and unauthenticated
        // requests share one wire shape and old payloads still deserialize.
        let req = InferenceRequest {
            capability: Capability::TextChat,
            model: None,
            router: None,
            chain: None,
            payload: Payload::Embed {
                texts: vec!["x".into()],
            },
            budget: None,
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: true,
            credentials: Default::default(),
            credential_policy: Default::default(),
            routing: None,
            correlation_id: None,
            timeout_ms: None,
            session_id: None,
            project_id: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("\"auth\""));
        let back: InferenceRequest = serde_json::from_str(&json).unwrap();
        assert!(back.auth.is_none());
    }

    #[test]
    fn routing_preferences_round_trip_and_stay_absent_by_default() {
        let prefs = RoutingPreferences {
            sort: Some(SortKey::Price),
            only: Some(CandidateSet {
                routers: vec!["anthropic".into()],
                models: vec![],
            }),
            ignore: None,
            order: Some(vec![CandidateRef {
                router: Some("ollama".into()),
                model: None,
            }]),
            ranking: None,
        };
        let json = serde_json::to_string(&prefs).unwrap();
        assert_eq!(
            serde_json::from_str::<RoutingPreferences>(&json).unwrap(),
            prefs
        );
        // Exact wire shape: pins every skip that fires here, the field names,
        // and the snake_case SortKey rename.
        assert_eq!(
            json,
            r#"{"sort":"price","only":{"routers":["anthropic"]},"order":[{"router":"ollama"}]}"#
        );
        // Every knob absent / every axis empty ⇒ the empty object, on all three types.
        // This is what pins the remaining five `skip_serializing_if`s.
        assert_eq!(
            serde_json::to_string(&RoutingPreferences::default()).unwrap(),
            "{}"
        );
        assert_eq!(
            serde_json::to_string(&CandidateSet::default()).unwrap(),
            "{}"
        );
        assert_eq!(
            serde_json::to_string(&CandidateRef::default()).unwrap(),
            "{}"
        );
    }

    /// A request with no routing preferences must serialize byte-identically to
    /// one from before this slice — the additive guarantee.
    #[test]
    fn a_request_without_preferences_emits_no_routing_key() {
        let req = InferenceRequest {
            capability: Capability::TextChat,
            model: None,
            router: None,
            chain: None,
            payload: Payload::Chat {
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
                thinking: None,
            },
            budget: None,
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: true,
            credentials: Default::default(),
            credential_policy: Default::default(),
            routing: None,
            correlation_id: None,
            timeout_ms: None,
            session_id: None,
            project_id: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("routing"), "absent ⇒ no key: {json}");
    }
}
