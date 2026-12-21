use chrono::{DateTime, Utc};

use crate::store::UsageTotals;
use crate::types::capability::Capability;
use crate::types::config::{GatewayConfig, MeterUnit, Window};
use crate::types::decision::{DecisionContent, DecisionQuestion, DecisionQuestions};
use crate::types::error::GatewayError;
use crate::types::request::{InferenceRequest, MediaAttachment, Payload, RoutingPreferences};

/// Judge a request before any candidate is looked at.
///
/// Every check that can refuse a request without selecting, pricing or calling
/// anything runs here, in one fixed order, and the first failure is the error
/// the caller gets. A request wrong in several ways therefore reports the same
/// fault whichever entry point it came through:
///
/// 1. the decision payload is well formed ([`validate_decision_payload`]);
/// 2. the payload is the kind the capability takes ([`validate_payload_kind`]);
/// 3. routing carries one ordering ([`validate_routing`]);
/// 4. a chain request names no model of its own ([`validate_model_pin`]);
/// 5. every per-request credential value naming a configured router is a
///    usable header value ([`validate_credentials`], gh#240).
///
/// `execute` and `execute_stream` each call this once, and it is the only way
/// to run these checks: they are private to this module, so a check added here
/// reaches both entry points and none can be added to one alone. Selection
/// cannot do this work, since it has no way to return an error.
///
/// This judges one call. A panel and a consensus do not pass the request they
/// are handed through it: they build a request for every leg and each leg comes
/// through `execute`, so a fault the legs share is reported once per leg (a
/// panel returns it inside each slot), and a field the workflow overwrites,
/// such as `chain` and `model` on a panel, is never judged. A check that has to
/// refuse a workflow as a whole, before any leg is built, does not belong here:
/// it is a call of its own at the top of `execute_panel` or of the consensus.
/// None exists yet.
///
/// Where a new check goes is settled for the 0.17.0 work (gh#239, gh#240,
/// gh#241): caller identity ahead of everything, so that an anonymous caller's
/// payload is never compiled or priced; then the checks above; then the
/// output contract and limits. `config` is the snapshot the call runs on,
/// for the checks that depend on what is configured; of the five above only
/// `validate_credentials` reads it.
pub(super) fn preflight(
    config: &GatewayConfig,
    request: &InferenceRequest,
) -> Result<(), GatewayError> {
    validate_decision_payload(&request.payload)?;
    validate_payload_kind(request)?;
    validate_routing(request.routing.as_ref())?;
    validate_auth(&config.constraints, request)?;
    validate_model_pin(request)?;
    validate_credentials(request, config)?;
    Ok(())
}

/// Refuse a per-request credential value the wire cannot carry (gh#240).
///
/// For every entry naming a configured router, the value — after stripping a
/// leading `oauth:` — must be non-empty, carry no leading or trailing
/// whitespace, and consist only of printable ASCII bytes (`0x20..=0x7E`).
/// That is a strict subset of what an HTTP header value may hold, so a
/// caller value can never surface as a reqwest builder error mid-walk
/// (which reads as a `Network` fault and cools the router for everyone).
/// Values are rejected, never trimmed: silently altering a secret hides a
/// consumer bug. Entries naming no configured router are ignored — a
/// consumer passes a tenant's whole map.
pub(super) fn validate_credentials(
    request: &InferenceRequest,
    config: &GatewayConfig,
) -> Result<(), GatewayError> {
    for (router, value) in &request.credentials {
        if !config.routers.contains_key(router) {
            continue;
        }
        let value = value
            .strip_prefix(crate::types::credential::OAUTH_PREFIX)
            .unwrap_or(value);
        let unusable = value.is_empty()
            || value.trim() != value
            || !value.bytes().all(|b| (0x20..=0x7E).contains(&b));
        if unusable {
            return Err(GatewayError::InvalidRequest {
                message: format!("credentials['{router}'] is not a usable credential value"),
            });
        }
    }
    Ok(())
}

/// Refuse a structurally malformed decision payload.
///
/// A decision call whose `state` or `questions` break
/// [`validate_decision`](crate::types::decision::validate_decision) fails
/// identically on every candidate, so it is rejected once, before selection,
/// rather than walked down the chain (gh#72 D2). Every other payload passes.
///
/// `execute_stream` cannot serve a decision at all, but it refuses a malformed
/// one all the same: a stream that opens only to end in an error says nothing
/// about what the caller got wrong.
fn validate_decision_payload(payload: &Payload) -> Result<(), GatewayError> {
    if let Payload::Decision {
        state, questions, ..
    } = payload
    {
        crate::types::decision::validate_decision(state, questions)
            .map_err(|message| GatewayError::InvalidRequest { message })?;
    }
    Ok(())
}

/// Refuse a payload of the wrong kind for the request's capability.
///
/// A capability's adapters are handed one kind of payload, and dispatch cannot
/// build their request from any other. Left to the walk, the mismatch fails
/// inside every candidate's attempt as a provider error: it reads as the
/// providers' fault, it is retried down the chain, and the circuit breaker
/// counts it against each endpoint, so one caller repeating a malformed request
/// could open the breakers of a whole chain for everyone else. It is the
/// caller's mistake and no candidate can serve it, so it is refused here, where
/// nothing has been selected and nothing is blamed.
///
/// A deprecated capability has no payload of its own and passes: dispatch
/// reports it as `Unsupported`.
fn validate_payload_kind(request: &InferenceRequest) -> Result<(), GatewayError> {
    let Some(expected) = payload_kind_for(&request.capability) else {
        return Ok(());
    };
    let got = payload_kind(&request.payload);
    if got != expected {
        return Err(GatewayError::InvalidRequest {
            message: format!(
                "capability {:?} takes a `{expected}` payload, but the request carries a \
                 `{got}` payload",
                request.capability
            ),
        });
    }
    Ok(())
}

/// The kind of payload `engine::dispatch` converts for `capability`, by its
/// wire name, or `None` for a capability with no payload and no dispatch route.
///
/// Exhaustive (no `_`), like the dispatch match it mirrors, so a new
/// `Capability` variant has to be given its payload here to compile.
fn payload_kind_for(capability: &Capability) -> Option<&'static str> {
    match capability {
        Capability::TextChat | Capability::TextComplete => Some("chat"),
        Capability::TextEmbed => Some("embed"),
        Capability::TextRerank => Some("rerank"),
        Capability::AudioTranscribe => Some("stt"),
        Capability::AudioGenerate => Some("tts"),
        Capability::ImageGenerate => Some("image_generate"),
        Capability::VideoGenerate => Some("video_generate"),
        Capability::Decision => Some("decision"),
        Capability::TextModerate | Capability::ImageEdit | Capability::ImageAnalyze => None,
    }
}

/// A payload's kind by its wire name (the `type` tag it serializes under).
fn payload_kind(payload: &Payload) -> &'static str {
    match payload {
        Payload::Chat { .. } => "chat",
        Payload::Embed { .. } => "embed",
        Payload::Rerank { .. } => "rerank",
        Payload::Stt { .. } => "stt",
        Payload::Tts { .. } => "tts",
        Payload::ImageGenerate { .. } => "image_generate",
        Payload::VideoGenerate { .. } => "video_generate",
        Payload::Decision { .. } => "decision",
    }
}

/// Refuse a request that carries TWO orderings.
///
/// `order` is the operator's authored sequence and `ranking` is a caller's
/// measured one; a call carrying both is a caller bug, not a tie to break. Any
/// silent rule (order wins, ranking wins, interleave) invents an ordering the
/// caller did not ask for, and the one thing a caller can then no longer do is
/// tell which of its own instructions ran.
///
/// Rejecting the pair on one entry point only would be the same defect as a
/// preference reaching one entry point and not the other, which is why this runs
/// in [`preflight`].
/// Refuse an anonymous request when identity is required
/// (gh#241 S17): with `require_auth` set, no code path reaches a
/// provider without an `AuthContext`. The flag requires identity,
/// not a cap — an identified call with no limits still serves.
pub(crate) fn validate_auth(
    constraints: &crate::types::config::ConstraintsConfig,
    request: &InferenceRequest,
) -> Result<(), GatewayError> {
    if constraints.require_auth && request.auth.is_none() {
        return Err(GatewayError::InvalidRequest {
            message: "authentication required: request carries no auth context                       (require_auth is enabled)"
                .to_string(),
        });
    }
    Ok(())
}

fn validate_routing(routing: Option<&RoutingPreferences>) -> Result<(), GatewayError> {
    let both = routing.is_some_and(|p| p.order.is_some() && p.ranking.is_some());
    if both {
        return Err(GatewayError::InvalidRequest {
            message: "routing carries both `order` (authored) and `ranking` \
                      (measured); send exactly one ordering"
                .to_string(),
        });
    }
    Ok(())
}

/// Refuse a request that names a `chain` and a `model` and no `router`.
///
/// Such a request walks the chain: the walk selects, prices and records one of
/// the chain's own candidates, so the `model` beside it could only be sent to
/// the provider as a model nobody priced or attributed (gh#241 I0). It is
/// refused whole. To narrow a chain to some of its models use
/// `routing.only.models`.
///
/// With a `router` the same pair is a direct request. Selection resolves
/// `router` + `model` and never reads the chain, so the model priced is already
/// the model sent and there is nothing to refuse.
fn validate_model_pin(request: &InferenceRequest) -> Result<(), GatewayError> {
    if request.router.is_none() && request.chain.is_some() && request.model.is_some() {
        return Err(GatewayError::InvalidRequest {
            message: "request carries both `chain` and `model` and no `router`; a chain \
                      selects its own model, so send the chain alone (use \
                      `routing.only.models` to restrict it), or `router` + `model` for a \
                      direct call"
                .to_string(),
        });
    }
    Ok(())
}

/// Map a [`GatewayError`] to a short, stable `code` string for a
/// [`StreamEvent::Error`]. `ProviderError` reports its HTTP status when
/// present (most useful to a consumer), otherwise a variant discriminant.
pub(super) fn stream_error_code(err: &GatewayError) -> String {
    match err {
        GatewayError::Authentication { .. } => "authentication".to_string(),
        GatewayError::TokenExpired { .. } => "token_expired".to_string(),
        GatewayError::RateLimit { .. } => "rate_limit".to_string(),
        GatewayError::BudgetExceeded { .. } => "budget_exceeded".to_string(),
        GatewayError::QuotaExceeded { .. } => "quota_exceeded".to_string(),
        GatewayError::Timeout { .. } => "timeout".to_string(),
        GatewayError::ProviderError { status, .. } => status
            .map(|s| s.to_string())
            .unwrap_or_else(|| "provider_error".to_string()),
        GatewayError::InputRejected { .. } => "input_rejected".to_string(),
        GatewayError::StructuredOutputInvalid(_) => "structured_output_invalid".to_string(),
        GatewayError::ModelUnavailable { .. } => "model_unavailable".to_string(),
        GatewayError::Unsupported { .. } => "unsupported".to_string(),
        GatewayError::NoCandidates { .. } => "no_candidates".to_string(),
        GatewayError::NotConfigured => "not_configured".to_string(),
        GatewayError::AllAttemptsFailed { .. } => "all_attempts_failed".to_string(),
        GatewayError::AllGated { .. } => "all_gated".to_string(),
        GatewayError::ModelNotReady { .. } => "model_not_ready".to_string(),
        GatewayError::InvalidConfig(_) => "invalid_config".to_string(),
        GatewayError::InvalidRequest { .. } => "invalid_request".to_string(),
        GatewayError::Network(_) => "network".to_string(),
        GatewayError::Serialization(_) => "serialization".to_string(),
        // The stream names the failure that ended the workflow (gh#241 S18).
        GatewayError::WorkflowAborted { source, .. } => stream_error_code(source),
    }
}

/// Rolling-window start for a [`Window`]: `now − period`. Week = 7 days,
/// Month ≈ 30 days (rolling, not calendar-aligned — see the AUTH design D2).
///
/// `pub(crate)`, not `pub(super)`: the [`crate::store::GatewayStore`] quota
/// reservation default (gh#198) computes window starts in `store.rs`. One
/// derivation of the period table — a second would drift, which is how a
/// "same" number quietly becomes two.
/// How long a window lasts (gh#241 S13): the one place window
/// lengths are spelled, read by both `window_start` and the hold
/// expiry rule (`held_at + min(ttl, window)`).
pub(crate) fn window_period(w: Window) -> chrono::Duration {
    match w {
        Window::Day => chrono::Duration::days(1),
        Window::Week => chrono::Duration::days(7),
        Window::Month => chrono::Duration::days(30),
    }
}

pub(crate) fn window_start(now: DateTime<Utc>, w: Window) -> DateTime<Utc> {
    now - window_period(w)
}

/// Read a subject's aggregated usage for a given meter unit.
///
/// `pub(crate)` for the same reason as [`window_start`]: the store's
/// reservation default reads usage through this one function.
/// A limit expressed in the units [`usage_value`] counts (gh#241
/// S10): configured dollar limits are milli-USD (the `CostUsdMillis`
/// spelling), usage counts micro-USD, so comparisons convert here —
/// the ONE conversion site both reserve paths read through.
pub(crate) fn limit_value(limit: &crate::types::config::QuotaLimit) -> u64 {
    match limit.unit {
        MeterUnit::CostUsdMillis => limit.limit.saturating_mul(1_000),
        _ => limit.limit,
    }
}

pub(crate) fn usage_value(u: &UsageTotals, unit: MeterUnit) -> u64 {
    match unit {
        MeterUnit::Requests => u.requests,
        MeterUnit::InputTokens => u.input_tokens,
        MeterUnit::OutputTokens => u.output_tokens,
        MeterUnit::TotalTokens => u.total_tokens,
        MeterUnit::CostUsdMillis => u.cost_usd_micros,
    }
}

/// This call's contribution to a meter unit, known pre-flight. Requests count 1;
/// input/total tokens use the request estimate; output tokens and dollars are
/// unknown before the call (0), so those caps are enforced against usage already
/// on record (a deliberate soft guard — see the AUTH design D3).
///
/// `pub(crate)` for the same reason as [`window_start`]: the engine's quota
/// reservation (gh#198) builds its deltas from this one function.
pub(crate) fn call_estimate(unit: MeterUnit, input_tokens: u32, hold_micros: u64) -> u64 {
    match unit {
        MeterUnit::Requests => 1,
        MeterUnit::InputTokens | MeterUnit::TotalTokens => input_tokens as u64,
        MeterUnit::OutputTokens => 0,
        // gh#241 S14: the dollar delta IS the hold (micro-USD of the
        // dearest attemptable candidate, computed in reserve_quota).
        MeterUnit::CostUsdMillis => hold_micros,
    }
}

/// The pre-dispatch hold for a dollar cap, in micro-USD (gh#241
/// S14): the dearest attemptable candidate's `hold_usd` — a walk may
/// land on any of them, so the reservation must cover the worst.
/// Unpriced candidates contribute nothing (under a dollar cap they
/// are withheld before this runs; elsewhere no dollar limit reads
/// the figure). No candidates, or none priced, holds nothing.
pub(crate) fn hold_cost_micros(
    candidates: &[crate::selection::SelectedModel],
    input_tokens_pessimistic: u32,
    max_output_tokens: Option<u32>,
) -> u64 {
    candidates
        .iter()
        .filter_map(|c| hold_usd(c, input_tokens_pessimistic, max_output_tokens))
        .map(kernel::types::cost::usd_to_micros_ceil)
        .max()
        .unwrap_or(0)
}

/// Count `text` in cl100k BPE tokens (AG-8 #153: a real tokenizer, not a
/// chars heuristic). Exact for GPT-family models; for other families cl100k
/// is the single consistent encoding (the model family label is a free
/// regional tag, not a tokenizer key — see `ModelConfig.family`). The
/// encoding is resolved once per call from `tiktoken`'s static cache.
fn count_tokens(text: &str) -> usize {
    tiktoken::get_encoding("cl100k_base")
        .map(|bpe| bpe.encode(text).len())
        .unwrap_or(0)
}

/// Estimate input token count from the request payload.
///
/// Tool schemas and attachments are counted too (gh#107): tool definitions
/// ride every request, and image bytes are billed as vision tokens —
/// ignoring either under-prices a tool-heavy or image request against the
/// budget. Coverage is deliberate per piece (messages+system+schemas, not
/// tool calls); the window estimator counts a LARGER set (tool calls too),
/// so window >= cost structurally. See `estimate_input_tokens_pessimistic`.
pub(super) fn estimate_input_tokens(payload: &Payload) -> u32 {
    match payload {
        Payload::Chat {
            messages,
            system,
            tools,
            ..
        } => {
            let msg_tokens: usize = messages.iter().map(|m| count_tokens(m.as_text())).sum();
            let sys_tokens: usize = system.as_ref().map(|s| count_tokens(s)).unwrap_or(0);
            let tool_tokens: usize = tools
                .iter()
                .map(|t| {
                    count_tokens(&t.name)
                        + t.description.as_ref().map(|d| count_tokens(d)).unwrap_or(0)
                        + count_tokens(&t.input_schema.to_string())
                })
                .sum();
            let attachment_tokens: usize = messages
                .iter()
                .map(|m| m.attachments.len() * MAX_TOKENS_PER_ATTACHMENT as usize)
                .sum();
            u32::try_from(msg_tokens + sys_tokens + tool_tokens + attachment_tokens)
                .unwrap_or(u32::MAX)
        }
        Payload::Embed { texts } => {
            let total: usize = texts.iter().map(|t| count_tokens(t)).sum();
            u32::try_from(total).unwrap_or(u32::MAX)
        }
        // Rerank: the provider scores every document with the query in one
        // request — the whole request is the costed input (gh#208).
        Payload::Rerank {
            query, documents, ..
        } => {
            let total: usize =
                count_tokens(query) + documents.iter().map(|t| count_tokens(t)).sum::<usize>();
            u32::try_from(total).unwrap_or(u32::MAX)
        }
        // STT has no meaningful text input to estimate.
        Payload::Stt { .. } => 0,
        Payload::Tts { text, .. } => u32::try_from(count_tokens(text)).unwrap_or(u32::MAX),
        // Image generation: estimate based on prompt length.
        Payload::ImageGenerate { prompt, .. } => {
            u32::try_from(count_tokens(prompt)).unwrap_or(u32::MAX)
        }
        // Video generation: estimate based on prompt length.
        Payload::VideoGenerate { prompt, .. } => {
            u32::try_from(count_tokens(prompt)).unwrap_or(u32::MAX)
        }
        // Billed per question: the provider scores each question in its own
        // prompt, and every prompt carries the whole set ("shared context is
        // counted again when the model scores questions separately").
        Payload::Decision {
            state, questions, ..
        } => {
            let per_prompt = u32::try_from(decision_tokens(state, questions))
                .unwrap_or(u32::MAX)
                .saturating_add(decision_prompt_overhead(questions.len()));
            u32::try_from(questions.len())
                .unwrap_or(u32::MAX)
                .saturating_mul(per_prompt)
        }
    }
}

/// Tokens a System One provider wraps around the caller's text in ONE scoring
/// prompt: a fixed preamble plus a per-question frame for every question in the
/// set. Measured on Ollama 0.35.0 + nimble (2026-10-03) as `104 + 38·N`; rounded
/// up to `128 + 48·N` so the estimate stays on the safe side for hosts that frame
/// a little more. Pinned by `decision_tests::the_window_estimate_covers_the_prompt_ollama_actually_builds`.
fn decision_prompt_overhead(questions: usize) -> u32 {
    const PREAMBLE: u32 = 128;
    const PER_QUESTION: u32 = 48;
    u32::try_from(questions)
        .unwrap_or(u32::MAX)
        .saturating_mul(PER_QUESTION)
        .saturating_add(PREAMBLE)
}

/// Tokens a decision call puts in front of the model in ONE prompt: the
/// shared state plus EVERY question — its name, instructions and criteria —
/// since each scoring prompt carries the whole question set (gh#72).
fn decision_tokens(state: &DecisionContent, questions: &DecisionQuestions) -> usize {
    fn content_tokens(c: &DecisionContent) -> usize {
        match c {
            serde_json::Value::String(s) => count_tokens(s),
            other => count_tokens(&other.to_string()),
        }
    }
    let question_tokens: usize = questions
        .iter()
        .map(|(name, q)| {
            count_tokens(name)
                + match q {
                    DecisionQuestion::Choice {
                        instructions,
                        criteria,
                    } => {
                        content_tokens(instructions)
                            + criteria
                                .iter()
                                .map(|(k, v)| {
                                    count_tokens(k) + v.as_ref().map_or(0, |s| count_tokens(s))
                                })
                                .sum::<usize>()
                    }
                    DecisionQuestion::Noul {
                        instructions,
                        criteria,
                    } => {
                        content_tokens(instructions)
                            + criteria.as_ref().map_or(0, |c| {
                                c.r#false.as_ref().map_or(0, |s| count_tokens(s))
                                    + c.r#true.as_ref().map_or(0, |s| count_tokens(s))
                            })
                    }
                    DecisionQuestion::Score {
                        instructions,
                        criteria,
                    } => {
                        content_tokens(instructions)
                            + criteria.iter().map(|s| count_tokens(s)).sum::<usize>()
                    }
                }
        })
        .sum();
    content_tokens(state) + question_tokens
}

/// What one [`MediaAttachment`] is charged against a candidate's context window.
///
/// A declared ceiling rather than a measurement, because the only quantity available in
/// process is the `MediaSource` string and neither shape carries the cost: a `Base64`
/// source over-counts by two to three orders of magnitude (a 1 MB image is ~1.4 M base64
/// bytes), and a `Url`'s length has no relationship to the cost at all — the provider
/// fetches it. Real dimensions would need image decoding on a pure, sync, hot-path
/// function, and would still answer nothing for the `Url` case.
///
/// The value is the largest per-image figure the providers publish, because this estimate
/// must not under-count for ANY candidate and a chain routinely mixes vision tiers:
///
/// | Tier | Long edge | Max tokens/image |
/// |---|---|---|
/// | Opus 4.6 and earlier, Sonnet 4.6 | 1568 px | ~1600 |
/// | Opus 4.7 / 4.8 / 5, Sonnet 5 (high-res) | 2576 px | **4784** |
///
/// It is deliberately a CEILING and not an average. The defect this fixes is admitting a
/// candidate whose window the images push past, and only a ceiling prevents that. The
/// residual error is stated plainly: a small image on a low-res-tier model is over-counted
/// by roughly 3×, which biases toward routing to a larger-window candidate — the safe
/// direction for a gate whose job is to keep an over-window request off the wire.
///
/// Bounded per image, unlike the byte-length shapes it replaces — but bounded is not
/// free, and the limit is sharper than it looks. A candidate is skipped at
/// `floor(window / MAX_TOKENS_PER_ATTACHMENT) + 1` attachments: **2 against the 8192-token
/// window `presets::tagged` gives every shipped demo model**, 27 against 128 k, 42 against
/// 200 k. `the_ceiling_caps_how_many_attachments_a_window_can_hold` pins all three.
///
/// So this CAN reproduce the `Stt` arm's failure — an estimate so large that every
/// candidate is skipped and a serviceable request becomes a terminal `AllGated` — just at
/// a count rather than at one image. An earlier version of this paragraph claimed the
/// opposite ("ten images cost ~48 k tokens, well inside every current window"); against an
/// 8192-token window ten images cost nearly six times it.
///
/// The "over-counting is the safe direction" argument above has an unstated precondition
/// that belongs here: it is safe only while a LARGER-window candidate exists to route to.
/// A 2576px-tier image on a real 8192-window vision model costs ~1600 and would genuinely
/// have fitted; the ceiling refuses it anyway, and when every candidate is 8192 there is
/// nothing left to bias toward. That is the price of a ceiling and it is accepted here —
/// under-counting admits a request the provider then rejects, which is worse — but it is
/// the reason the tier-aware charge is the first item in the spec's deferred list.
pub const MAX_TOKENS_PER_ATTACHMENT: u32 = 4784;

/// A deliberately pessimistic input estimate, for the CONTEXT-WINDOW gate only.
///
/// # What it counts that `estimate_input_tokens` does not, on a `Chat` payload
///
/// (Its sibling and `MAX_TOKENS_PER_ATTACHMENT` are named in backticks rather than
/// linked throughout this doc: this function is `pub` and both of those are private to
/// `engine`, so an intra-doc link from here to there is a rustdoc warning. Both are in
/// this same file.)
///
/// The other payload kinds are answered in a different unit or not at all; see "The unit
/// is ONE inference the model's window has to hold" below, which is where the arms that
/// are NOT simply a more pessimistic rounding of the cost figure are argued.
///
/// 1. **Tool schemas.** The cost estimator sums messages + system and stops. An agent's
///    activated schemas routinely outweigh its prompt, so omitting them is not a
///    rounding error — it is most of the payload on exactly the requests this gate
///    exists to catch.
/// 2. **An assistant turn's `tool_calls`.** Those turns carry an EMPTY `content`, so
///    `as_text()` prices them at zero, and they are exactly what the orchestrator's
///    ReAct loop appends every turn and re-sends on every turn after
///    (`executor/agent.rs`). Every adapter puts them on the wire. A serialized plan or
///    an `fs_write` body is the largest thing that loop produces, and counting only the
///    text bodies missed all of it.
/// 3. **`bytes / 3`, not `chars / 4`.** Two changes in one line. The `/4` figure is the
///    rough one for English prose; JSON tokenizes nearer 3 chars/token, and schemas are
///    pure JSON. And the numerator is `str::len()` — UTF-8 BYTES, not characters —
///    which for non-Latin text is a further over-count (9 CJK characters are 27 bytes)
///    and therefore in the safe direction. Rounding is up (`div_ceil`) rather than
///    truncating, so a payload with any content at all estimates at least one token.
///
/// # Media IS counted, at a declared ceiling (SP-7a.1)
///
/// Each `Message::attachments` entry is charged `MAX_TOKENS_PER_ATTACHMENT`, so on a
/// `Chat` payload this is an upper bound on the REQUEST, not merely on its text.
///
/// **This paragraph used to say the opposite, and the superseded text is worth keeping**
/// because its reasoning still holds and is what picks the shape of the fix. As written:
/// "`Message::attachments` are not counted at all, and that is a decision rather than an
/// oversight. There is no honest token model for media here: the only quantity this crate
/// can measure is the `MediaSource` string, and for a `Base64` source that over-counts by
/// two to three orders of magnitude (a 1 MB image is ~1.4 M base64 bytes, so ~466 k
/// 'tokens' at `/3`, against a per-image cost providers publish in the low thousands),
/// while for a `Url` source its length has no relationship to the cost at all. … on a
/// `Chat` payload this is an upper bound on the TEXT of a request, not on the request. A
/// multimodal call is estimated on its text alone, so the gate can still admit a candidate
/// that its images push over. … a caller that starts attaching media owes this function a
/// per-attachment token term (providers publish the maxima; the term belongs in tokens,
/// added after the divide, not in bytes before it)."
///
/// Every clause of that is still true except the conclusion. Both string shapes are ruled
/// out for exactly the stated reasons, so the term is a declared constant rather than a
/// measurement — and it is charged in tokens after the divide, precisely as that last
/// parenthesis prescribed. What changed is that "the gate can still admit a candidate that
/// its images push over" was a live defect rather than an acceptable narrowing, so it is
/// closed instead of documented.
///
/// The `Stt` failure it warned about — an estimate so large that every candidate is
/// skipped and a serviceable request becomes a terminal `AllGated` — is INHERITED at a
/// count, not escaped. A candidate is skipped at `floor(window / 4784) + 1` attachments,
/// which is **2** against the 8192-token window every shipped demo model carries. An
/// earlier version of this paragraph claimed ten images were "inside every current
/// window"; they are nearly six times the smallest one. See
/// `MAX_TOKENS_PER_ATTACHMENT` for the ceiling's provenance, the full threshold table and
/// the precondition its residual-error argument depends on.
///
/// **Still true, and still worth stating: no producer in this workspace attaches media.**
/// All 18 `with_attachment` invocations are inside `#[cfg(test)]` modules;
/// `executor/agent.rs:936` passes `attachments: Vec::new()` and every other orchestrator
/// message is built by `Message::text`, `Message::tool_result` or `build_chat_request`,
/// which leave the field empty. (`dispatch.rs` carries only a comment saying so — an
/// earlier version of this paragraph credited it with a `Vec::new()` it does not have,
/// and counted 20 call sites rather than 18.) The adapters
/// only translate what they are handed — so the term above changes no orchestrator run.
/// It is not dead code: four adapters put attachments on the wire, so any consumer of this
/// `[lib]` crate can construct one, and before SP-7a.1 the first caller to do so inherited
/// a request the gate had declared to fit.
///
/// # Why a third estimator rather than a call to one of the two that exist
///
/// Kept SEPARATE from `estimate_input_tokens` because, where the two measure the same
/// quantity, they want opposite biases: an under-count is optimistic pricing for the cost
/// gate and an admitted-but-doesn't-fit candidate for this one. Changing the shared figure
/// would silently make every `BudgetGate` decision more conservative — a real
/// improvement, and a different slice's call. On two payload kinds they do not measure the
/// same quantity at all, which is a second and independent reason they cannot be one
/// function; see the arm-by-arm section below.
///
/// The workspace once had a second pessimistic estimator,
/// `agent::prompt::est_tokens_pessimistic` (`crates/orchestrator`), which divided by 3 as
/// well but over `chars().count()` rather than bytes and took a `&str` rather than a
/// `Payload`. It is DELETED, and so is the `dispatch::est_input_tokens` that summed it
/// per string: the serving-window review found the two figures were not the same number
/// and that the budget clamp's soundness argument required them to be. This function is
/// the survivor and now serves both questions — see "Why this is `pub`" below for what
/// that cost and why it was the right trade.
///
/// # The unit is ONE inference the model's window has to hold, arm by arm
///
/// This is not the same question `estimate_input_tokens` answers, and on two payload
/// kinds the two functions deliberately return different QUANTITIES rather than
/// different roundings of the same one. The cost estimator prices the whole request;
/// this one measures what a single candidate's `context_window` is asked to hold. Where
/// the window does not bound the payload kind at all, the honest answer is 0, because
/// `est > window` is the only question the gate asks and 0 is how an arm says "not
/// applicable" (`Stt` has said it that way since this function was written).
///
/// - **`Chat`** — the whole conversation, plus system, plus tool schemas. One request,
///   one window. This is the arm the pessimism argument above is about, and the arm
///   where this figure must never undercut the cost estimate.
/// - **`Embed`** — the LARGEST single text, not the batch total. An embeddings request
///   is a BATCH: `dispatch::to_embed_request` forwards `texts` verbatim, and the
///   providers apply the model's max-input-tokens limit to each ARRAY ELEMENT. There is
///   usually a per-REQUEST aggregate limit too, but it is a separate and much larger
///   figure and it is not `context_window`; §8 of the SP-7a spec records it as ungated. The
///   original implementation summed the batch, which terminally refused 100 RAG chunks
///   of 300 bytes against an 8 k model — every one of them ~1.2% of the window — with a
///   remedy ("use a larger-window model") that is not even the fix; splitting the batch
///   is. So the sum is the COST (every text is embedded and every text is billed) and
///   the max is the WINDOW, and the two functions differ here on purpose. Pinned by
///   `an_embed_batch_of_individually_small_texts_is_admitted`.
/// - **`Stt`** — 0. Audio bytes are not characters; counting them would skip every
///   candidate for a 30-second clip.
/// - **`Tts` / `ImageGenerate` / `VideoGenerate`** — 0, because `context_window` is a
///   chat-model concept and these models do not publish one. What a speech or image
///   model publishes is a maximum prompt LENGTH in characters — a different bound, in a
///   different unit, that this config has no field for — so the number on such an entry
///   is filler and `0` is what an operator naturally writes for "not applicable".
///   Judging a TTS request against it would make every such request a terminal
///   `AllGated` telling the operator to route to a model with a bigger window, which is
///   not a property the model has. Gating them properly needs a real per-capability
///   input limit; that is recorded as deferred in the SP-7a spec's §8, and until it
///   exists these are exactly as ungated as they were before SP-7a. Pinned by
///   `tts_image_and_video_requests_admit_even_a_zero_window_candidate`.
///
/// **What this costs, stated so the `0`s are not read as "safe":** a TTS prompt longer
/// than the provider's character limit still earns a 400, and an oversized single embed
/// input is still caught but an oversized BATCH AGGREGATE is not. Both were true before
/// this slice — nothing gated on the window at all — so neither is a regression, and
/// both are cheaper than the over-refusal the alternatives produce.
///
/// An earlier version of this comment argued the opposite for the three media arms: that
/// a `_ => 0` catch-all would under-count them relative to the cost estimate and invert
/// "the one ordering the gate's safety rests on". That argument is circular. The ordering
/// matters only where the window question APPLIES; where it does not, matching the cost
/// estimate buys nothing and costs a permanently refused capability.
///
/// The accepted cost, stated plainly: a pessimistic figure can skip a model the prompt
/// would actually have fitted, sending the request to a larger, likely costlier
/// candidate. That is the cheaper error — the alternative is a provider 400 — and it is
/// visible, because the skip records both numbers.
/// Called once per request by `engine::execute` and once by `engine::execute_stream`,
/// beside `estimate_input_tokens`, and carried to the gate on
/// `SelectionCriteria::input_tokens_pessimistic` — plus once per budgeted `Chat` by the
/// orchestrator's clamp, for the reason argued below.
///
/// This used to add: "if `clippy -D warnings` ever reports this function dead, the
/// plumbing has been removed and every request is silently ungated on the window again."
/// **That tripwire is GONE** and the sentence would now be false: `dead_code` cannot fire
/// on a `pub` item re-exported at the crate root, whatever calls it. What stands in for it
/// is `the_engine_selects_on_the_pessimistic_estimate_not_the_cost_one` (the engine wiring)
/// and `tool_schemas_alone_push_a_request_over_a_small_candidates_window` (the composed
/// payload → estimator → gate path) — tests rather than a lint, which is the weaker
/// guarantee and the honest one to record.
///
/// # Why this is `pub`, and why that matters more than the API surface it costs
///
/// It is re-exported at the crate root — `gateway::estimate_input_tokens_pessimistic`, the
/// name the dependency rename in the orchestrator's `Cargo.toml` gives it — for ONE
/// out-of-crate caller: the orchestrator's SP-DATA-5 budget clamp
/// (`orchestrator/src/executor/dispatch.rs`), which sets a request's `max_tokens` before
/// [`crate::Gateway::execute`] is called and bounds it by
/// [`crate::Gateway::min_serving_context_window`] — the fold over
/// `{ m : m.context_window >= est }`, i.e. exactly the candidate set
/// [`crate::gates::context_window::ContextWindowGate`] admits on the same `est`.
///
/// That bound is sound only if the clamp's `est` and the gate's `est` are the SAME
/// NUMBER, and for one day they were not. The clamp had its own estimator — same parts,
/// same divisor, `ceil` applied PER STRING and summed rather than once over the total,
/// and over `chars` rather than bytes. On ASCII `Σ ceil(Lᵢ/3) >= ceil(Σ Lᵢ/3)`, so the
/// clamp's figure was the LARGER one and its serving set a strict SUBSET of the gate's:
/// the clamp could find nothing able to serve a request the gate then happily admitted
/// (dropping the window term entirely and dispatching `max_tokens` bounded only by the
/// output limit), or bound by a bigger model's window and send that figure to a smaller
/// winner. Both end at a provider 400 — `prompt + max_tokens > context_window` — which
/// on a budgeted run arrives as a terminal `NodeFailed` that no cap raise can clear,
/// on a call an UNBUDGETED run serves (unbudgeted omits `max_tokens` from the wire).
/// On multi-byte text the drift runs the other way (bytes here, chars there), so the two
/// figures were not ordered in either direction and no slack constant could fix it.
///
/// So the duplicate was deleted rather than aligned, and this function widened: one
/// estimator, called by both halves, makes the equality structural instead of an
/// invariant someone has to keep re-proving. Widening a production visibility to suit a
/// TEST would be the wrong trade (this module's own composed tests say so); widening it
/// so two crates cannot disagree about a number they must agree on is a different trade
/// and worth the surface.
///
/// Pinned across the boundary by the orchestrator's
/// `the_clamp_bounds_max_tokens_by_the_estimate_the_gate_will_judge_by` and
/// `the_serving_window_bound_is_safe_for_the_smallest_candidate_the_gate_admits`, which
/// assert the wire rule a provider enforces with a 400 —
/// `est + max_tokens <= context_window(model dispatched to)` — with `est` measured by
/// THIS function on the request that actually went out. Both were red before the
/// unification, in the two different ways a subset relation fails.
/// One candidate's hold figure in USD (gh#241 §2.9): the pessimistic
/// input estimate at the input rate, plus the output allowance
/// (`max_output_tokens`, else the model's) at the output rate, plus
/// the fee. `None` for an unpriced candidate.
pub(crate) fn hold_usd(
    c: &crate::selection::SelectedModel,
    input_tokens_pessimistic: u32,
    max_output_tokens: Option<u32>,
) -> Option<f64> {
    let pricing = c.model_config.pricing.as_ref()?;
    let output_allowance = max_output_tokens.unwrap_or(c.model_config.max_output_tokens);
    Some(
        // The input allowance prices at the DEARER of the input and
        // cache-write rates (§2.9): every input token might be a
        // cache write. `cache_write_per_1k` absent bills at input.
        (input_tokens_pessimistic as f64 / 1000.0)
            * pricing
                .input_per_1k
                .max(pricing.cache_write_per_1k.unwrap_or(pricing.input_per_1k))
            + (output_allowance as f64 / 1000.0) * pricing.output_per_1k
            + pricing.per_request.unwrap_or(0.0),
    )
}

pub fn estimate_input_tokens_pessimistic(payload: &Payload) -> u32 {
    let text_tokens: usize = match payload {
        Payload::Chat {
            messages,
            system,
            tools,
            ..
        } => {
            // Each message contributes its text body AND its tool calls. The second
            // term is not defensive: an assistant turn in the ReAct loop has an empty
            // body and carries everything in `tool_calls`, so a sum over `as_text()`
            // alone returns 0 for the largest messages the loop produces. The budget
            // clamp's deleted `executor/dispatch.rs::est_input_tokens` counted the same
            // two parts of a call (`name` + `arguments`) for the same reason; the clamp
            // now reaches this line instead of mirroring it.
            let msg_tokens: usize = messages
                .iter()
                .map(|m| {
                    count_tokens(m.as_text())
                        + m.tool_calls
                            .iter()
                            .map(|c| count_tokens(&c.name) + count_tokens(&c.arguments))
                            .sum::<usize>()
                })
                .sum();
            let sys_tokens: usize = system.as_ref().map(|s| count_tokens(s)).unwrap_or(0);
            // `to_string()` on the schema is the closest cheap stand-in for what the
            // adapter actually puts on the wire: providers all receive the JSON Schema
            // document verbatim (see `ToolDefinition`), so its serialized length is the
            // thing occupying the window, not the struct's in-memory size.
            let tool_tokens: usize = tools
                .iter()
                .map(|t| {
                    count_tokens(&t.name)
                        + t.description.as_ref().map(|d| count_tokens(d)).unwrap_or(0)
                        + count_tokens(&t.input_schema.to_string())
                })
                .sum();
            msg_tokens + sys_tokens + tool_tokens
        }
        // The LARGEST input, not their sum: the window bounds one array element. See the
        // arm-by-arm section above — `estimate_input_tokens` sums the same texts, and
        // that is right for COST and wrong for the window.
        Payload::Embed { texts } => texts.iter().map(|t| count_tokens(t)).max().unwrap_or(0),
        // Unlike embed, a rerank scores EVERY document with the query in ONE
        // request, so the whole request sits in one window: sum (gh#208).
        Payload::Rerank {
            query, documents, ..
        } => count_tokens(query) + documents.iter().map(|t| count_tokens(t)).sum::<usize>(),
        // The four payload kinds a `context_window` does not bound. Written out rather
        // than left to a `_ => 0` catch-all so that adding a seventh `Payload` variant is
        // a compile error here, and whoever adds it has to answer the window question for
        // it rather than inheriting a silent 0.
        Payload::Stt { .. }
        | Payload::Tts { .. }
        | Payload::ImageGenerate { .. }
        | Payload::VideoGenerate { .. } => 0,
        // A decision call's state and questions all sit in one prompt the window
        // bounds — the short-context constraint of gh#72 is enforced right here.
        Payload::Decision {
            state, questions, ..
        } => decision_tokens(state, questions),
    };
    // SP-7a.1: media is priced in TOKENS, so it is added after the text count
    // below — a published per-image token figure is not text and must not be
    // charged at the text rate.
    //
    // An exhaustive match, not `attachments.len() * K`: adding an `Audio` or `Document`
    // variant must fail to compile here rather than inherit a silent 0. Pricing a new
    // media kind at zero by omission is exactly the defect this term removes, and the same
    // argument the `Payload` arms below are written out for.
    let attachment_tokens: u32 =
        match payload {
            Payload::Chat { messages, .. } => messages
                .iter()
                .flat_map(|m| m.attachments.iter())
                .fold(0u32, |acc, attachment| match attachment {
                    MediaAttachment::Image { .. } => acc.saturating_add(MAX_TOKENS_PER_ATTACHMENT),
                }),
            // Decision images are shared by every question and occupy the same
            // window chat attachments do, so they are priced the same way.
            // ...and the provider's prompt framing, also in tokens — see
            // `decision_prompt_overhead`.
            Payload::Decision {
                images, questions, ..
            } => u32::try_from(images.len())
                .unwrap_or(u32::MAX)
                .saturating_mul(MAX_TOKENS_PER_ATTACHMENT)
                .saturating_add(decision_prompt_overhead(questions.len())),
            // No other payload kind carries `attachments` today. Left as 0 rather than folded
            // into the arms above so this term reads as "what media costs", independent of
            // which payloads happen to have a media field.
            _ => 0,
        };
    // Saturate rather than wrap: a wrap would turn a 4-GiB payload into a
    // tiny number and ADMIT it, which is precisely the failure this estimate
    // exists to prevent. `u32::MAX` skips every candidate instead, loudly.
    u32::try_from(text_tokens)
        .unwrap_or(u32::MAX)
        .saturating_add(attachment_tokens)
}

/// Extract the user-facing prompt text from a request payload, for addressing a
/// consensus workflow (which takes a plain prompt). Chat → its messages' text
/// joined by newlines; text-bearing media payloads → their prompt/text. Returns
/// `None` when there is no text to run a consensus over (embed / stt).
pub(super) fn request_input_text(payload: &Payload) -> Option<String> {
    let text = match payload {
        Payload::Chat { messages, .. } => messages
            .iter()
            .map(|m| m.as_text())
            .collect::<Vec<_>>()
            .join("\n"),
        Payload::Tts { text, .. } => text.clone(),
        Payload::ImageGenerate { prompt, .. } | Payload::VideoGenerate { prompt, .. } => {
            prompt.clone()
        }
        Payload::Rerank {
            query, documents, ..
        } => {
            let mut text = query.clone();
            if !documents.is_empty() {
                text.push_str("\n\n");
                text.push_str(&documents.join("\n"));
            }
            text
        }
        Payload::Embed { .. } | Payload::Stt { .. } | Payload::Decision { .. } => return None,
    };
    (!text.trim().is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skip_reason::SkipReason;
    use crate::types::request::{Message, MessageContent, MessageRole, ToolCall, ToolDefinition};
    use std::collections::HashMap;

    /// One payload of every kind.
    fn a_payload_of_every_kind() -> Vec<Payload> {
        vec![
            chat(Vec::new()),
            Payload::Embed {
                texts: vec!["hello".into()],
            },
            Payload::Rerank {
                query: "hello".into(),
                documents: vec!["a".into(), "b".into()],
                top_n: None,
            },
            Payload::Stt {
                audio: vec![0, 1, 2],
                language: None,
                format: "wav".into(),
            },
            Payload::Tts {
                text: "hello".into(),
                voice: None,
                speed: None,
                output_format: crate::types::request::AudioFormat::Mp3,
            },
            Payload::ImageGenerate {
                prompt: "a cat".into(),
                size: None,
                quality: None,
                style: None,
                n: 1,
            },
            Payload::VideoGenerate {
                prompt: "a cat".into(),
                duration_secs: None,
                resolution: None,
            },
            Payload::Decision {
                state: serde_json::json!("a ticket"),
                questions: DecisionQuestions::from([(
                    "refund".to_string(),
                    DecisionQuestion::Noul {
                        instructions: serde_json::json!("Is this a refund request?"),
                        criteria: None,
                    },
                )]),
                images: Vec::new(),
                keep_alive: None,
            },
        ]
    }

    /// The name a payload goes by on the wire: its serde tag.
    fn wire_kind(payload: &Payload) -> String {
        serde_json::to_value(payload).expect("a payload serializes")["type"]
            .as_str()
            .expect("a payload is tagged by `type`")
            .to_string()
    }

    fn request_for(capability: Capability, payload: Payload) -> InferenceRequest {
        let mut request = crate::engine::tests::chat_request();
        request.capability = capability;
        request.payload = payload;
        request
    }

    /// Each capability that dispatches takes exactly one kind of payload, the
    /// one `engine::dispatch` converts for it, and refuses every other kind as
    /// the caller's mistake, naming both kinds by their wire names.
    #[test]
    fn a_capability_takes_its_own_kind_of_payload_and_no_other() {
        let takes = [
            (Capability::TextChat, "chat"),
            (Capability::TextComplete, "chat"),
            (Capability::TextEmbed, "embed"),
            (Capability::TextRerank, "rerank"),
            (Capability::AudioTranscribe, "stt"),
            (Capability::AudioGenerate, "tts"),
            (Capability::ImageGenerate, "image_generate"),
            (Capability::VideoGenerate, "video_generate"),
            (Capability::Decision, "decision"),
        ];
        for (capability, expected) in takes {
            for payload in a_payload_of_every_kind() {
                let got = wire_kind(&payload);
                let result = validate_payload_kind(&request_for(capability.clone(), payload));
                if got == expected {
                    assert!(
                        result.is_ok(),
                        "{capability:?} must take a `{got}` payload: {result:?}"
                    );
                    continue;
                }
                match result {
                    Err(GatewayError::InvalidRequest { message }) => assert!(
                        message.contains(&format!("`{expected}`"))
                            && message.contains(&format!("`{got}`")),
                        "{capability:?} with a `{got}` payload must name both kinds: {message}"
                    ),
                    other => panic!(
                        "{capability:?} must refuse a `{got}` payload as InvalidRequest, \
                         got {other:?}"
                    ),
                }
            }
        }
    }

    /// A deprecated capability has no payload of its own and no dispatch route.
    /// The check has nothing to compare, so it lets every payload through to
    /// dispatch, which reports the capability as `Unsupported`.
    #[test]
    fn a_capability_with_no_payload_of_its_own_is_left_to_dispatch() {
        for capability in [
            Capability::TextModerate,
            Capability::ImageEdit,
            Capability::ImageAnalyze,
        ] {
            for payload in a_payload_of_every_kind() {
                let result = validate_payload_kind(&request_for(capability.clone(), payload));
                assert!(result.is_ok(), "{capability:?}: {result:?}");
            }
        }
    }

    #[test]
    fn structured_output_invalid_has_a_stable_stream_code() {
        let err = GatewayError::StructuredOutputInvalid(Box::new(
            kernel::types::error::StructuredOutputRejection::new(
                "anthropic".into(),
                "claude".into(),
                "claude".into(),
                kernel::types::error::StructuredOutputFailure::Empty,
                None,
                Box::new(kernel::types::cost::Attribution {
                    call_id: uuid::Uuid::new_v4(),
                    router: "anthropic".into(),
                    model: "claude".into(),
                    api_model_id: "claude".into(),
                    usage: None,
                    cost: None,
                    cost_basis: kernel::types::cost::CostBasis::Unpriced,
                    cost_estimated: None,
                    charged_usd_micros: 0,
                    credential_source: None,
                }),
                Vec::new(),
            ),
        ));
        assert_eq!(stream_error_code(&err), "structured_output_invalid");
    }

    #[test]
    fn stream_error_code_names_input_rejected() {
        let err = GatewayError::InputRejected {
            usage: None,
            adapter: "a".into(),
            message: "m".into(),
        };
        assert_eq!(stream_error_code(&err), "input_rejected");
    }

    fn chat(tools: Vec<ToolDefinition>) -> Payload {
        Payload::Chat {
            messages: vec![Message::text(
                MessageRole::User,
                "hello there, this is a prompt",
            )],
            system: Some("you are a helpful assistant".into()),
            max_tokens: None,
            temperature: None,
            tools,
            response_format: None,
            tool_choice: None,
            top_p: None,
            stop: Vec::new(),
            seed: None,
            cacheable: false,
            thinking: None,
        }
    }

    /// A chat carrying exactly the messages given, and nothing else — no system, no
    /// tools. Used by the tests that pin an ABSOLUTE figure, where a fixture with
    /// incidental content would make the arithmetic unreadable.
    fn chat_of(messages: Vec<Message>) -> Payload {
        Payload::Chat {
            messages,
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

    /// SP-7a.1 — a user message carrying `n` image attachments beside its text.
    fn with_images(text: &str, n: usize) -> Message {
        let mut m = Message::text(MessageRole::User, text);
        for _ in 0..n {
            m = m.with_attachment(MediaAttachment::image_url("https://ex.com/a.png"));
        }
        m
    }

    /// **SP-7a.1 AC1 — an attachment costs the declared ceiling, on top of the text.**
    ///
    /// Before this slice `attachments` was not counted at all, so this payload and its
    /// text-only twin priced identically and the window gate judged a multimodal request
    /// on its prose alone.
    #[test]
    fn an_attachment_is_charged_the_per_image_ceiling() {
        let text = "0123456789"; // 10 bytes ⇒ 4 tokens at ceil(/3)
        let bare = estimate_input_tokens_pessimistic(&chat_of(vec![Message::text(
            MessageRole::User,
            text,
        )]));
        let one = estimate_input_tokens_pessimistic(&chat_of(vec![with_images(text, 1)]));
        assert_eq!(
            one, 4_788,
            "ceil(10/3) = 4 text tokens, plus the declared 4784 ceiling. Pinned as an \
             ABSOLUTE figure and not as `bare + MAX_TOKENS_PER_ATTACHMENT`: stating the \
             expectation in terms of the constant asserts it against itself, so halving \
             the ceiling moves both sides and ships green — and the ceiling's VALUE is \
             the whole content of spec D2, `must not under-count for ANY candidate`"
        );
        assert_eq!(
            one - bare,
            MAX_TOKENS_PER_ATTACHMENT,
            "and the charge lands ON TOP of the text estimate — not instead of it, and \
             not folded into the byte count"
        );
    }

    /// **SP-7a.1 AC2 — charged per ATTACHMENT, not per message that has any.**
    #[test]
    fn attachments_are_charged_per_entry_across_messages() {
        let bare = estimate_input_tokens_pessimistic(&chat_of(vec![
            Message::text(MessageRole::User, "a"),
            Message::text(MessageRole::User, "b"),
        ]));
        let five = estimate_input_tokens_pessimistic(&chat_of(vec![
            with_images("a", 2),
            with_images("b", 3),
        ]));
        assert_eq!(
            five,
            bare + 5 * MAX_TOKENS_PER_ATTACHMENT,
            "five images cost five ceilings. Charging per MESSAGE would price this at two, \
             and under-counting is the one direction this estimate may not err in"
        );
    }

    /// **SP-7a.1 AC3 — the source SHAPE does not change the charge.**
    ///
    /// This is the failure mode the slice removes, so it is pinned directly rather than
    /// left implied. Pricing by `MediaSource` string length is what the estimator's own
    /// doc rules out: a base64 blob over-counts by orders of magnitude and a URL's length
    /// has no relationship to the cost at all.
    #[test]
    fn a_url_and_a_base64_attachment_cost_the_same() {
        let url = Message::text(MessageRole::User, "x")
            .with_attachment(MediaAttachment::image_url("https://ex.com/a.png"));
        let blob = Message::text(MessageRole::User, "x").with_attachment(
            MediaAttachment::image_base64("A".repeat(100_000), "image/png"),
        );
        let bare = estimate_input_tokens_pessimistic(&chat_of(vec![Message::text(
            MessageRole::User,
            "x",
        )]));
        let url_est = estimate_input_tokens_pessimistic(&chat_of(vec![url]));
        let blob_est = estimate_input_tokens_pessimistic(&chat_of(vec![blob]));
        assert_eq!(
            url_est, blob_est,
            "a 100 KB base64 payload and a short URL are the same image to a provider, \
             and must be the same number here"
        );
        assert_eq!(
            url_est,
            bare + MAX_TOKENS_PER_ATTACHMENT,
            "and BOTH are actually CHARGED. Asserting only that the two equal each other \
             is satisfied by charging neither — which is precisely the pre-slice \
             behaviour, so that assertion alone could never have gone red, and the plan's \
             `Red:` tick against this test could not have been true"
        );
    }

    /// **SP-7a.1 AC6 — the attachment term saturates rather than wrapping.**
    ///
    /// Same argument as the `div_ceil` saturation the function already carries: a wrap
    /// turns an enormous payload into a small number and ADMITS it, which is precisely
    /// what this estimate exists to prevent. `u32::MAX` skips every candidate instead.
    #[test]
    fn the_attachment_charge_saturates_rather_than_wrapping() {
        let n = (u32::MAX / MAX_TOKENS_PER_ATTACHMENT) as usize + 2;
        assert_eq!(
            estimate_input_tokens_pessimistic(&chat_of(vec![with_images("x", n)])),
            u32::MAX,
            "an attachment count past the u32 ceiling clamps loudly instead of wrapping \
             into a small, admissible number"
        );
    }

    /// **Review follow-up — the ceiling's real skip threshold, pinned.**
    ///
    /// The constant's doc claimed the charge was "bounded ... ten images cost ~48 k
    /// tokens, well inside every current window, so this cannot reproduce the `Stt` arm's
    /// failure of an estimate so large that every candidate is skipped." That is false
    /// against the catalog this crate ships: `presets::tagged` gives every demo model an
    /// 8192-token window, so the SECOND image already overruns it and the request becomes
    /// a terminal `AllGated`. Written as an assertion, the claim failed — `10 *
    /// MAX_TOKENS_PER_ATTACHMENT` is 47_840 against a smallest window of 8_192.
    ///
    /// There is a hard limit and it is `floor(window / MAX_TOKENS_PER_ATTACHMENT)`. It is
    /// pinned here so any later move of the ceiling, or of the preset windows, is judged
    /// against it rather than against prose.
    #[test]
    fn the_ceiling_caps_how_many_attachments_a_window_can_hold() {
        for (window, max_admissible) in [(8_192u32, 1usize), (128_000, 26), (200_000, 41)] {
            let fits =
                estimate_input_tokens_pessimistic(&chat_of(vec![with_images("x", max_admissible)]));
            let overruns = estimate_input_tokens_pessimistic(&chat_of(vec![with_images(
                "x",
                max_admissible + 1,
            )]));
            assert!(
                fits <= window,
                "{max_admissible} attachments must fit a {window}-token window (est {fits})"
            );
            assert!(
                overruns > window,
                "{} attachments must overrun a {window}-token window (est {overruns})",
                max_admissible + 1
            );
        }

        // And what that means for the catalog this crate actually ships.
        let smallest = crate::catalog::demo_catalog()
            .models
            .values()
            .map(|m| m.context_window)
            .min()
            .expect("demo catalog has models");
        assert_eq!(smallest, 8_192, "presets::tagged's window");
        assert_eq!(
            (smallest / MAX_TOKENS_PER_ATTACHMENT) as usize,
            1,
            "the shipped preset window admits exactly ONE attachment — a two-image \
             request is unroutable on it, which is the cost of a ceiling and is the \
             thing the doc must state rather than deny"
        );
    }

    /// **SP-7a.1 AC4 — a payload with no attachments is unchanged.**
    ///
    /// The no-regression guard for every existing caller: the gate, the SP-DATA-5 budget
    /// clamp and SP-7b's `plan_budget` all consume this figure, and none of them may move
    /// on a text-only request. Asserted as the literal pre-slice arithmetic rather than
    /// against a helper, so a change to BOTH the code and a shared helper cannot hide.
    #[test]
    fn a_payload_with_no_attachments_is_unchanged() {
        let p = chat_of(vec![Message::text(MessageRole::User, "0123456789")]);
        assert_eq!(
            estimate_input_tokens_pessimistic(&p),
            4,
            "ceil(10 / 3) — exactly what it returned before attachments were counted"
        );
    }

    /// The shape the ReAct loop appends on every turn: an assistant turn whose text
    /// content is EMPTY and whose whole payload is the tool call.
    fn assistant_tool_call(name: &str, arguments: &str) -> Message {
        Message {
            role: MessageRole::Assistant,
            content: MessageContent::Text {
                text: String::new(),
            },
            tool_calls: vec![ToolCall {
                id: "call_1".to_string(),
                name: name.to_string(),
                arguments: arguments.to_string(),
            }],
            attachments: Vec::new(),
        }
    }

    fn fs_write_tool() -> ToolDefinition {
        ToolDefinition {
            name: "fs_write".into(),
            description: Some("Write a file to the workspace".into()),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "contents": { "type": "string" }
                },
                "required": ["path", "contents"]
            }),
        }
    }

    // ---------------------------------------------------------------------------
    // Composed tests: payload → estimator → `SelectionCtx` → gate.
    //
    // These live here rather than in `gates/context_window.rs` because that is where the
    // estimator is, and a composed test belongs beside the half of the pair it is
    // asserting the units of. (They were originally here because
    // `estimate_input_tokens_pessimistic` was `pub(super)` to `engine` and widening a
    // production visibility to suit a TEST is the wrong trade. It is `pub` now — widened
    // for a PRODUCTION caller in another crate, which is a different trade and argued at
    // the function — so that reason has expired while the placement stays right.) What
    // they buy over the
    // gate's own unit tests is that the two halves agree about UNITS and DIRECTION over
    // a real `Payload`: the gate's tests hand-set a number, so a payload that estimates
    // in the wrong unit — or an estimator term that silently returns 0 — is invisible to
    // them.
    //
    // The remaining link, `engine::execute` computing the figure and putting it on
    // `SelectionCriteria`, is SP-7a Task 5's and is not exercised here; that is the
    // wiring where reading `input_tokens` instead still compiles, so Task 5 owes it a
    // test of its own.
    // ---------------------------------------------------------------------------

    struct NeverOpen;
    impl crate::gates::EndpointHealthRead for NeverOpen {
        fn open_until(&self, _endpoint: &str) -> Option<std::time::Instant> {
            None
        }
    }

    struct NeverCooling;
    impl crate::gates::RouterHealthRead for NeverCooling {
        fn cooling_until(&self, _router: &str) -> Option<std::time::Instant> {
            None
        }
    }

    struct NeverLocked;
    impl crate::gates::lockout::ModelLockoutRead for NeverLocked {
        fn locked(&self, _endpoint: &str) -> Option<crate::gates::lockout::LockView> {
            None
        }
    }

    fn model_with_window(context_window: u32) -> crate::types::config::ModelConfig {
        crate::types::config::ModelConfig {
            id: "some-model".to_string(),
            api_model_id: None,
            provider: "anthropic".to_string(),
            family: None,
            capabilities: vec![crate::types::capability::Capability::TextChat],
            context_window,
            max_output_tokens: 4096,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        }
    }

    fn config_with_router_r() -> GatewayConfig {
        GatewayConfig {
            routers: std::collections::HashMap::from([("r".to_string(), router())]),
            ..Default::default()
        }
    }

    fn request_with_credential(router: &str, value: &str) -> InferenceRequest {
        let mut request = crate::engine::tests::chat_request();
        request
            .credentials
            .insert(router.to_string(), value.to_string());
        request
    }

    #[test]
    fn validate_credentials_rejects_unusable_values() {
        let config = config_with_router_r();
        for value in [
            "",
            "   ",
            " key",
            "key ",
            "key\n",
            "ke\ry",
            "ke\0y",
            "key\u{7f}",
            "kéy",
            "oauth:",
            "oauth:  ",
            "oauth:key\n",
            "oauth:kéy",
        ] {
            let request = request_with_credential("r", value);
            match validate_credentials(&request, &config) {
                Err(GatewayError::InvalidRequest { message }) => assert_eq!(
                    message, "credentials['r'] is not a usable credential value",
                    "value {value:?} is refused naming the router only"
                ),
                other => panic!("value {value:?} must be refused, got {other:?}"),
            }
        }
    }

    #[test]
    fn validate_credentials_ignores_entries_for_unconfigured_routers() {
        let config = config_with_router_r();
        let request = request_with_credential("someone-elses-router", "not\nusable");
        assert!(
            validate_credentials(&request, &config).is_ok(),
            "an entry naming no configured router is ignored and not validated"
        );

        for value in ["sk-abc", "oauth:tok", "a b"] {
            let request = request_with_credential("r", value);
            assert!(
                validate_credentials(&request, &config).is_ok(),
                "value {value:?} is usable"
            );
        }
    }

    fn router() -> crate::types::config::RouterConfig {
        crate::types::config::RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: "http://localhost".to_string(),
            api_key_env: None,
            api_key: None,
            bearer_token: None,
            enabled: true,
            timeout_ms: None,
            headers: std::collections::HashMap::new(),
        }
    }

    /// Run the real gate over the real estimate of a real payload.
    fn gate_verdict_for(payload: &Payload, window: u32) -> crate::gates::GateVerdict {
        use crate::gates::AdmissionGate;
        let mc = model_with_window(window);
        let rc = router();
        let cfg = crate::types::config::GatewayConfig::default();
        let health = NeverOpen;
        let caller_credentials = crate::selection::CallerCredentialScope::default();
        crate::gates::context_window::ContextWindowGate.evaluate(
            &crate::gates::CandidateView {
                model: "some-model",
                router: "anthropic",
                endpoint: "anthropic:some-model".to_string(),
                model_config: &mc,
                router_config: &rc,
            },
            &crate::gates::SelectionCtx {
                capability: crate::types::capability::Capability::TextChat,
                budget: None,
                // Deliberately absent: the composed path must reach the gate through the
                // PESSIMISTIC field, and leaving the cost field empty means a gate that
                // read the wrong one would admit everything and redden these tests.
                input_tokens: None,
                input_tokens_pessimistic: Some(estimate_input_tokens_pessimistic(payload)),
                max_output_tokens: None,
                needs_structured_output: false,
                needs_tool_calling: false,
                needs_vision: false,
                health: &health,
                now: std::time::Instant::now(),
                config: &cfg,
                router_health: &NeverCooling,
                model_lockout: &NeverLocked,
                preferences: None,
                caller_credentials: &caller_credentials,
            },
        )
    }

    /// AC6, composed — a request whose TOOL SCHEMAS alone push it over a candidate's
    /// window is skipped for that candidate, and admitted by a larger one.
    ///
    /// The two halves of AC6 are each pinned elsewhere (the estimator counts schemas;
    /// the gate skips when `est > window`), but nothing joined them: no test started
    /// from a `Payload` and observed a skip. That join is where a unit mistake or a
    /// dropped term hides, and it is the acceptance criterion's own prescribed proof.
    ///
    /// The message text is deliberately tiny — under 300 bytes — so the ONLY thing that
    /// can carry this over an 8 k window is the schemas.
    #[test]
    fn tool_schemas_alone_push_a_request_over_a_small_candidates_window() {
        // 95 tools at ~410 bytes of serialized schema each: ~39 KB of JSON in
        // all, ~8.9k cl100k tokens — over an 8 k window and well under a 128 k one.
        let tools: Vec<ToolDefinition> = (0..95)
            .map(|i| ToolDefinition {
                name: format!("tool_{i}"),
                description: Some("does a thing".into()),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "an absolute path to the file this tool should operate on, which must exist" },
                        "contents": { "type": "string", "description": "the bytes to write, encoded as UTF-8 text, with no length limit imposed here" },
                        "mode": { "type": "string", "enum": ["append", "overwrite", "create"], "description": "how an existing file is treated" }
                    },
                    "required": ["path", "contents"]
                }),
            })
            .collect();
        let payload = Payload::Chat {
            messages: vec![Message::text(MessageRole::User, "write the file")],
            system: Some("you are a helpful assistant".into()),
            max_tokens: None,
            temperature: None,
            tools,
            response_format: None,
            tool_choice: None,
            top_p: None,
            stop: Vec::new(),
            seed: None,
            cacheable: false,
            thinking: None,
        };
        let prose_bytes = "write the file".len() + "you are a helpful assistant".len();
        assert!(
            prose_bytes < 300,
            "the fixture's prose must be negligible or this test does not isolate the \
             schemas: {prose_bytes} bytes"
        );

        match gate_verdict_for(&payload, 8_192) {
            crate::gates::GateVerdict::Skip(SkipReason::OverContextWindow {
                estimated,
                window,
            }) => {
                assert!(
                    estimated > 8_192,
                    "the recorded estimate must be the one that lost: {estimated}"
                );
                assert_eq!(window, 8_192, "and the window it lost to");
            }
            crate::gates::GateVerdict::Skip(other) => {
                panic!("expected an OverContextWindow skip, got {other}")
            }
            crate::gates::GateVerdict::Admit => panic!(
                "schemas worth {} tokens must not be admitted to an 8192-token window — \
                 the cost estimator, which omits them, would have said {}",
                estimate_input_tokens_pessimistic(&payload),
                estimate_input_tokens(&payload)
            ),
        }

        assert!(
            matches!(
                gate_verdict_for(&payload, 128_000),
                crate::gates::GateVerdict::Admit
            ),
            "and the SAME request must be admitted by a 128k candidate — the whole point \
             is that the question has a per-candidate answer"
        );
    }

    /// AC10, the Stt half — an audio request admits EVERY candidate, including one
    /// configured with a zero window.
    ///
    /// A zero window rather than a realistic one, because `est > window` with any
    /// realistic window is satisfied by a broad range of wrong estimates; only `est == 0`
    /// admits when the window is 0. This is the composed form of the "audio bytes are
    /// not characters" arm: if the estimator ever counts them, transcription becomes a
    /// permanent `AllGated` and this reddens.
    #[test]
    fn an_stt_request_admits_even_a_zero_window_candidate() {
        let payload = Payload::Stt {
            audio: vec![0u8; 960_000], // ~30 s of 16 kHz mono 16-bit
            language: None,
            format: "wav".to_string(),
        };
        assert!(
            matches!(
                gate_verdict_for(&payload, 0),
                crate::gates::GateVerdict::Admit
            ),
            "an Stt payload has no measurable text, so the window gate must never be the \
             reason a transcription candidate is skipped"
        );
    }

    /// AC10, the Embed half — an Embed request IS gated by the window, deliberately, on
    /// the size of its LARGEST input.
    ///
    /// "Unaffected" is the wrong word for Embed and this test is here to stop it being
    /// assumed: embedding models publish real context windows (8 k is typical), the
    /// estimator returns a real number for `Payload::Embed`, and a single text that
    /// exceeds a candidate's max input earns the same provider 400 as an oversized chat.
    /// The honest reading of AC10 is that **Stt** is the unaffected payload kind.
    ///
    /// The fixture's texts are 30 KB EACH, so the skip below holds under the per-item
    /// rule this gate applies. That is not an accident of the numbers — it is the reason
    /// this test cannot stand alone: it would pass just as well under the batch-SUM rule
    /// the estimator originally used, which is why
    /// `an_embed_batch_of_individually_small_texts_is_admitted` exists beside it and
    /// separates the two.
    #[test]
    fn a_single_oversized_embed_input_is_gated_by_the_window_like_a_chat() {
        // 100k repeated x's tokenize to ~12.5k cl100k tokens: over an 8 k
        // window, under a 128 k one. (A run of one byte merges ~8 per token.)
        let payload = Payload::Embed {
            texts: vec!["x".repeat(100_000), "y".repeat(100_000)],
        };
        assert!(
            matches!(
                gate_verdict_for(&payload, 8_192),
                crate::gates::GateVerdict::Skip(SkipReason::OverContextWindow { .. })
            ),
            "one 100 KB text is ~12.5k tokens on its own and does not fit an 8192-token \
             embedding model"
        );
        assert!(
            matches!(
                gate_verdict_for(&payload, 128_000),
                crate::gates::GateVerdict::Admit
            ),
            "and it does fit a large one — the gate is per candidate for Embed too"
        );
    }

    /// A batch of individually SMALL texts is admitted, however many of them there are.
    ///
    /// The quantity a model's `context_window` bounds for an embedding request is ONE
    /// input, not the sum of the array: `to_embed_request` (`dispatch.rs`) forwards
    /// `texts` verbatim and every embeddings API applies its max-input-tokens limit per
    /// array ELEMENT (the aggregate per-request limit is a separate figure, orders of
    /// magnitude larger). So summing the batch and comparing that to the window refuses
    /// a perfectly serviceable request — 100 RAG chunks of 300 repeated characters
    /// here, each 38 cl100k tokens against an 8192-token model, under 1% of the
    /// window apiece.
    ///
    /// This is the case the sibling test below CANNOT see: its two texts EACH exceed the
    /// window, so it passes under either rule. This one passes only under the per-item
    /// rule, which is why the two are kept apart rather than merged.
    #[test]
    fn an_embed_batch_of_individually_small_texts_is_admitted() {
        let payload = Payload::Embed {
            texts: vec!["x".repeat(300); 100],
        };
        assert_eq!(
            estimate_input_tokens_pessimistic(&payload) as usize,
            count_tokens(&"x".repeat(300)),
            "the figure the window bounds is the LARGEST single input (300 repeated \
             characters ⇒ 38 tokens), not the batch total (100 of them)"
        );
        assert!(
            matches!(
                gate_verdict_for(&payload, 8_192),
                crate::gates::GateVerdict::Admit
            ),
            "every item fits the window with room to spare, so the batch must be \
             admitted — the remedy an over-refusal would offer (a larger-window model) \
             is not even the right fix; splitting the batch is"
        );
    }

    /// AC10, the media half — a Tts / ImageGenerate / VideoGenerate request admits EVERY
    /// candidate, including one whose window is zero.
    ///
    /// `ModelConfig.context_window` is a chat-model concept: it is the provider-published
    /// PROMPT limit of a language model. A speech, image or video model publishes no such
    /// figure — what it publishes is a maximum prompt LENGTH in characters, a different
    /// field this config does not have — so `context_window` on such an entry is filler,
    /// and `0` is the natural thing an operator writes for "not applicable".
    ///
    /// Gating on it would therefore turn every request of those capabilities into a
    /// terminal `AllGated` whose remedy ("route to a model with a larger context window")
    /// names a lever that does not exist for the call. A zero window rather than a
    /// realistic one for the same reason the Stt test uses zero: with any positive window
    /// a broad range of wrong estimates still admits, and only an estimate of 0 admits
    /// against 0.
    #[test]
    fn tts_image_and_video_requests_admit_even_a_zero_window_candidate() {
        let long_prompt = "a".repeat(50_000);
        let payloads = vec![
            (
                "tts",
                Payload::Tts {
                    text: long_prompt.clone(),
                    voice: None,
                    speed: None,
                    output_format: crate::types::request::AudioFormat::Mp3,
                },
            ),
            (
                "image",
                Payload::ImageGenerate {
                    prompt: long_prompt.clone(),
                    size: None,
                    quality: None,
                    style: None,
                    n: 1,
                },
            ),
            (
                "video",
                Payload::VideoGenerate {
                    prompt: long_prompt.clone(),
                    duration_secs: Some(10),
                    resolution: Some("1080p".to_string()),
                },
            ),
        ];
        for (name, p) in &payloads {
            assert!(
                matches!(gate_verdict_for(p, 0), crate::gates::GateVerdict::Admit),
                "{name}: a model's context window does not bound this payload kind, so \
                 the window gate must never be the reason such a candidate is skipped"
            );
        }
    }

    /// AC6 + AC7 — the window estimate is >= the cost estimate for the same payload, and
    /// strictly greater once tool schemas are present.
    ///
    /// `estimate_input_tokens` counts messages + system at `chars/4`. It omits tool
    /// schemas entirely — and an agent's activated schemas routinely outweigh its prompt.
    /// For COST that is optimistic pricing; for a WINDOW it admits a candidate the
    /// request does not fit, which is the failure the gate exists to prevent. So this one
    /// counts the schemas and uses the JSON-ish `chars/3` rather than the prose `chars/4`.
    #[test]
    fn the_pessimistic_estimate_counts_tools_and_never_undercuts_the_cost_estimate() {
        let no_tools = chat(Vec::new());
        assert!(
            estimate_input_tokens_pessimistic(&no_tools) >= estimate_input_tokens(&no_tools),
            "must never undercut the cost estimate even with no tools: {} < {}",
            estimate_input_tokens_pessimistic(&no_tools),
            estimate_input_tokens(&no_tools)
        );

        let with_tools = chat(vec![fs_write_tool()]);
        assert!(
            estimate_input_tokens_pessimistic(&with_tools)
                > estimate_input_tokens_pessimistic(&no_tools),
            "adding a tool schema must raise the estimate — the schemas are exactly what \
             the cost estimator omits: {} !> {}",
            estimate_input_tokens_pessimistic(&with_tools),
            estimate_input_tokens_pessimistic(&no_tools)
        );

        // Since gh#107 the COST estimator counts tool schemas too. The
        // asymmetry that still makes two functions necessary is the rest:
        // pessimistic divides by 3 and counts tool_calls history.
        assert!(
            estimate_input_tokens_pessimistic(&with_tools) >= estimate_input_tokens(&with_tools),
            "pessimistic must still never undercut cost with tools present"
        );
        assert!(
            estimate_input_tokens(&with_tools) > estimate_input_tokens(&no_tools),
            "cost now counts tool schemas too (gh#107)"
        );
    }

    /// AC7 + AC10 — every payload kind's answer, pinned as an ABSOLUTE figure, and the
    /// one kind where the "never undercuts the cost estimate" ordering applies.
    ///
    /// **This test used to assert that ordering for every kind, and that was wrong.** The
    /// two functions answer different questions, and on two payload kinds they therefore
    /// measure different QUANTITIES rather than the same quantity at two roundings:
    ///
    /// - `Embed` — the cost estimate sums the batch (every text is embedded and every
    ///   text is billed); the window bounds one array ELEMENT, so this one takes the max.
    ///   On a batch of many small texts the max is far BELOW the sum, and demanding
    ///   `pess >= cost` there is demanding the over-refusal
    ///   `an_embed_batch_of_individually_small_texts_is_admitted` exists to prevent.
    /// - `Tts` / `ImageGenerate` / `VideoGenerate` — `context_window` does not bound them
    ///   at all, so the honest answer is 0 and the ordering is vacuous. The old comment
    ///   argued the opposite ("a `_ => 0` catch-all … inverts the one ordering the gate's
    ///   safety rests on"); that argument assumed the window question applies, which is
    ///   the thing in question.
    ///
    /// So the ordering is asserted where it is meaningful — `Chat`, where both functions
    /// price the same single request — and every other arm is pinned by the exact number
    /// it must return. Absolute figures rather than an ordering for the reason AC7 gives
    /// generally: an ordering cannot see a divisor change, and here it also cannot see a
    /// sum silently returning where a max belongs.
    #[test]
    fn each_payload_kind_is_measured_in_the_unit_its_window_bounds() {
        // Chat: the SAME quantity as the cost estimate, and never below it.
        let with_tools = chat(vec![fs_write_tool()]);
        assert!(
            estimate_input_tokens_pessimistic(&with_tools) >= estimate_input_tokens(&with_tools),
            "chat: the window estimate must never undercut the cost estimate ({} < {}), \
             which would admit a candidate the request does not fit",
            estimate_input_tokens_pessimistic(&with_tools),
            estimate_input_tokens(&with_tools)
        );

        // Embed: the LARGEST text, not the sum — and here that is strictly BELOW the
        // cost estimate, which is the arm the old blanket ordering forbade.
        let embed = Payload::Embed {
            texts: vec!["some text to embed".into(), "and another".into()],
        };
        assert_eq!(
            estimate_input_tokens_pessimistic(&embed) as usize,
            count_tokens("some text to embed"),
            "the largest of the two texts, in real tokens — not the SUM (both \
             texts), and that sum is the figure the provider does not apply"
        );
        assert_eq!(
            estimate_input_tokens(&embed) as usize,
            count_tokens("some text to embed") + count_tokens("and another"),
            "while the COST estimate DOES sum them — the two functions measure \
             different quantities here, deliberately, and this pins that they do"
        );

        // The four kinds a context window does not bound. A long prompt on each, so a
        // regression to `prompt.len()/3` cannot pass by rounding to zero.
        let long = "a".repeat(50_000);
        let unbounded: Vec<(&str, Payload)> = vec![
            (
                "stt",
                Payload::Stt {
                    audio: vec![0u8; 1000],
                    language: None,
                    format: "wav".to_string(),
                },
            ),
            (
                "tts",
                Payload::Tts {
                    text: long.clone(),
                    voice: None,
                    speed: None,
                    output_format: crate::types::request::AudioFormat::Mp3,
                },
            ),
            (
                "image",
                Payload::ImageGenerate {
                    prompt: long.clone(),
                    size: None,
                    quality: None,
                    style: None,
                    n: 1,
                },
            ),
            (
                "video",
                Payload::VideoGenerate {
                    prompt: long.clone(),
                    duration_secs: Some(10),
                    resolution: Some("1080p".to_string()),
                },
            ),
        ];
        for (name, p) in &unbounded {
            assert_eq!(
                estimate_input_tokens_pessimistic(p),
                0,
                "{name}: a model's context window is not a bound on this payload kind, \
                 so the gate must be given nothing to judge"
            );
        }
    }

    /// A tool's JSON SCHEMA is counted, not merely its name.
    ///
    /// The schema is the bulk of a tool definition — the fixture's is roughly four times
    /// its name and description together — and it is what an agent's activated tools put
    /// in the window. A term that counted `t.name` alone would still satisfy "adding a
    /// tool raises the estimate", pass every other test here, and under-count a ten-tool
    /// agent by thousands of tokens. So this pins the exact figure over a payload whose
    /// only content is the tool, where the arithmetic is readable.
    ///
    /// Mirrors `executor/dispatch.rs::a_tools_json_schema_is_counted`, which asks the
    /// same question of the budget clamp's estimator.
    #[test]
    fn a_tools_json_schema_is_counted_not_just_the_tools_name() {
        let tool = fs_write_tool();
        let schema_bytes = tool.input_schema.to_string().len();
        let name_and_description =
            tool.name.len() + tool.description.as_deref().map_or(0, str::len);
        assert!(
            schema_bytes > 3 * name_and_description,
            "the fixture must be schema-dominated or this test cannot tell a schema \
             term from a name term: schema {schema_bytes} vs name+description \
             {name_and_description}"
        );
        let want = count_tokens(&tool.name)
            + tool.description.as_deref().map_or(0, count_tokens)
            + count_tokens(&tool.input_schema.to_string());

        let payload = Payload::Chat {
            messages: Vec::new(),
            system: None,
            max_tokens: None,
            temperature: None,
            tools: vec![tool],
            response_format: None,
            tool_choice: None,
            top_p: None,
            stop: Vec::new(),
            seed: None,
            cacheable: false,
            thinking: None,
        };
        assert_eq!(
            estimate_input_tokens_pessimistic(&payload) as usize,
            want,
            "a tool definition contributes its name, its description AND its serialized \
             schema — the schema is what the provider receives verbatim and what \
             occupies the window"
        );
    }

    /// The SYSTEM prompt is counted, as its own term, to the byte.
    ///
    /// It was guarded only INDIRECTLY before: setting `sys_chars` to `0` reddened exactly
    /// one test in the workspace — `the_pessimistic_estimate_counts_tools_and_never_
    /// undercuts_the_cost_estimate`, and only because the COST estimate counts the system
    /// prompt, so dropping it here inverted an ordering that test asserts for an entirely
    /// different reason. A guard that fires because of what a SIBLING function counts is
    /// one refactor of that sibling away from not firing.
    ///
    /// It is pinned directly now because this function became the budget clamp's estimate
    /// too (`orchestrator/src/executor/dispatch.rs`), and the clamp's own direct guard —
    /// `every_part_of_the_input_is_counted_in_the_estimate`, over the `est_input_tokens`
    /// that unification deleted — went with it. An agent's system prompt is the term most
    /// likely to be dropped by accident, because it is the one every `ModelCall` fixture
    /// leaves `None`.
    ///
    /// An exact equality over a system-only payload, so a term that counted the system
    /// prompt at a fraction of its length would fail as loudly as one that dropped it.
    #[test]
    fn the_system_prompt_is_counted_in_the_window_estimate() {
        let system = "you are a careful assistant; prefer the smallest correct change";
        let payload = Payload::Chat {
            messages: Vec::new(),
            system: Some(system.to_string()),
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
        assert_eq!(
            estimate_input_tokens_pessimistic(&payload) as usize,
            count_tokens(system),
            "a payload whose only content is a system prompt estimates at that prompt's \
             own size — the system half of what the provider is sent is not free"
        );
        // And it is ADDITIVE with the message term rather than replacing it: a payload
        // carrying both must cost both, which an implementation that returned
        // `max(system, messages)` would satisfy the assertion above and fail here.
        let user = "hello";
        let both = Payload::Chat {
            messages: vec![Message::text(MessageRole::User, user)],
            system: Some(system.to_string()),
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
        assert_eq!(
            estimate_input_tokens_pessimistic(&both) as usize,
            count_tokens(system) + count_tokens(user),
            "the system prompt and the messages are SUMMED"
        );
    }

    /// AG-8 #153: the window estimate counts REAL BPE tokens (cl100k), not a
    /// bytes heuristic. "0123456789" is 4 cl100k tokens — the old /3 figure
    /// happened to agree on ASCII digits; the CJK case does not.
    #[test]
    fn the_estimate_counts_real_bpe_tokens() {
        assert_eq!(
            estimate_input_tokens_pessimistic(&chat_of(vec![Message::text(
                MessageRole::User,
                "hi"
            )])),
            1
        );
        assert_eq!(
            estimate_input_tokens_pessimistic(&chat_of(vec![Message::text(
                MessageRole::User,
                "0123456789"
            )])),
            4,
            "cl100k counts 4"
        );
        // 9 CJK characters tokenize at more than one token per character under
        // cl100k — the real count is LARGER than the old 27-bytes/3 figure.
        assert_eq!(
            estimate_input_tokens_pessimistic(&chat_of(vec![Message::text(
                MessageRole::User,
                "日本語日本語日本語"
            )])),
            12
        );
        assert_eq!(
            estimate_input_tokens_pessimistic(&chat_of(vec![Message::text(MessageRole::User, "")])),
            0,
            "empty still costs nothing"
        );
    }

    /// AG-8 #153: the cost estimate tokenizes too (same pieces, real count) —
    /// "hello world" is 2 cl100k tokens, not 2.75 chars/4 truncated.
    #[test]
    fn the_cost_estimate_counts_real_bpe_tokens() {
        assert_eq!(
            estimate_input_tokens(&chat_of(vec![Message::text(
                MessageRole::User,
                "hello world"
            )])),
            2
        );
        assert_eq!(estimate_input_tokens(&chat_of(Vec::new())), 0);
    }

    // (The old `/3` ceiling test is deleted: with a real tokenizer there is
    // no divisor and no rounding — the count is exact, and the empty case is
    // pinned by `the_estimate_counts_real_bpe_tokens`.)

    /// AC10, the Stt half — an audio payload estimates ZERO however long the clip is,
    /// so it can never be skipped by the window gate.
    ///
    /// Asserted as an absolute value, because "≥ the cost estimate" is satisfied by any
    /// non-negative number when the cost estimate is 0 — including `audio.len()`, which
    /// is the disaster this arm exists to avoid: 30 seconds of 16 kHz mono is ~960 KB,
    /// so `audio.len()/3` is ~320 000 "tokens" and every candidate is skipped for every
    /// transcription request, forever.
    #[test]
    fn an_stt_payload_estimates_zero_however_long_the_audio() {
        let payload = Payload::Stt {
            audio: vec![0u8; 1_000_000],
            language: None,
            format: "wav".to_string(),
        };
        assert_eq!(
            estimate_input_tokens_pessimistic(&payload),
            0,
            "audio bytes are not characters and must contribute nothing to a token \
             estimate"
        );
    }

    /// An assistant turn's TOOL CALLS occupy the window, so they are counted.
    ///
    /// This is the shape the ReAct loop produces on every turn and re-sends on every
    /// turn after: `executor/agent.rs` appends an assistant message whose `content` is
    /// empty and whose `tool_calls` carry the whole payload, and every adapter renders
    /// them on the wire (`anthropic/convert.rs` as a `ToolUse` block,
    /// `openai_compat/convert.rs` as a `tool_calls` array). Counting only `as_text()`
    /// priced a serialized plan or an `fs_write` body — the largest thing the loop
    /// produces — at ZERO, which for a WINDOW estimate is the under-count that admits a
    /// candidate the transcript overflows.
    ///
    /// Asserted as an absolute figure rather than "more than without", because a term
    /// that counted only `call.name` would satisfy the weaker form while still dropping
    /// the argument body, which is all of the bulk.
    #[test]
    fn an_assistant_turns_tool_call_arguments_are_counted() {
        let arguments = format!(
            "{{\"path\":\"src/main.rs\",\"contents\":\"{}\"}}",
            "x".repeat(3_000)
        );
        let payload = chat_of(vec![assistant_tool_call("fs_write", &arguments)]);
        let expected = count_tokens("fs_write") + count_tokens(&arguments);
        assert_eq!(
            estimate_input_tokens_pessimistic(&payload) as usize,
            expected,
            "an assistant turn's tool call must be counted in full — name AND arguments \
             — because that is what goes on the wire; its text content is empty, so \
             anything less prices the loop's largest payload at nearly nothing"
        );
    }

    #[test]
    fn estimate_input_tokens_stt() {
        let payload = Payload::Stt {
            audio: vec![0u8; 1000],
            language: None,
            format: "wav".to_string(),
        };
        assert_eq!(estimate_input_tokens(&payload), 0);
    }

    #[test]
    fn estimate_input_tokens_tts() {
        let payload = Payload::Tts {
            text: "Hello world, this is a test!".to_string(),
            voice: None,
            speed: None,
            output_format: crate::types::request::AudioFormat::Mp3,
        };
        let expected = count_tokens("Hello world, this is a test!") as u32;
        assert_eq!(estimate_input_tokens(&payload), expected);
    }

    #[test]
    fn estimate_input_tokens_image_generate() {
        let payload = Payload::ImageGenerate {
            prompt: "A beautiful sunset over mountains".to_string(),
            size: None,
            quality: None,
            style: None,
            n: 1,
        };
        let expected = count_tokens("A beautiful sunset over mountains") as u32;
        assert_eq!(estimate_input_tokens(&payload), expected);
    }

    #[test]
    fn estimate_input_tokens_video_generate() {
        let payload = Payload::VideoGenerate {
            prompt: "A timelapse of a blooming flower".to_string(),
            duration_secs: Some(10),
            resolution: Some("1080p".to_string()),
        };
        let expected = count_tokens("A timelapse of a blooming flower") as u32;
        assert_eq!(estimate_input_tokens(&payload), expected);
    }

    // gh#241 S14: the pre-dispatch hold.
    fn hold_candidate(
        id: &str,
        input_per_1k: f64,
        output_per_1k: f64,
        max_output_tokens: u32,
    ) -> crate::selection::SelectedModel {
        use crate::types::config::{ModelConfig, ModelPricing, RouterConfig};
        crate::selection::SelectedModel {
            model: id.to_string(),
            router: "r".to_string(),
            router_config: RouterConfig {
                adapter: None,
                plane: Default::default(),
                url: "http://localhost".to_string(),
                api_key_env: None,
                api_key: None,
                bearer_token: None,
                enabled: true,
                timeout_ms: None,
                headers: HashMap::new(),
            },
            model_config: ModelConfig {
                id: id.to_string(),
                api_model_id: None,
                provider: "r".to_string(),
                family: None,
                capabilities: vec![Capability::TextChat],
                context_window: 8192,
                max_output_tokens,
                pricing: Some(ModelPricing {
                    input_per_1k,
                    output_per_1k,
                    per_request: None,
                    cached_input_per_1k: None,
                    cache_write_per_1k: None,
                }),
                catalog: None,
                supports_structured_output: true,
                supports_tool_calling: true,
                supports_vision: true,
            },
            api_model_id: id.to_string(),
            priority: 1,
            cost_estimate: None,
            plane: Default::default(),
        }
    }

    #[test]
    fn the_hold_is_the_dearest_attemptable_candidate() {
        let cheap = hold_candidate("cheap", 0.001, 0.001, 100);
        let dear = hold_candidate("dear", 0.01, 0.02, 1000);
        let both = hold_cost_micros(&[cheap.clone(), dear.clone()], 1000, None);
        let dear_only = hold_cost_micros(&[dear], 1000, None);
        let cheap_only = hold_cost_micros(&[cheap], 1000, None);
        assert_eq!(both, dear_only, "the hold prices the dearest attemptable");
        assert!(both > cheap_only);
    }

    #[test]
    fn only_the_primary_is_held_when_fallback_is_off() {
        // The engine passes a one-candidate slice when fallback is off;
        // the hold must then price only that candidate (its caller-side
        // pin is the engine test of the same name in reservation_tests).
        let cheap = hold_candidate("cheap", 0.001, 0.001, 100);
        let dear = hold_candidate("dear", 0.01, 0.02, 1000);
        let primary_only = hold_cost_micros(std::slice::from_ref(&cheap), 1000, None);
        let all = hold_cost_micros(&[cheap, dear], 1000, None);
        assert!(primary_only < all);
    }

    #[test]
    fn the_hold_counts_tool_calls_in_the_history() {
        let mut heavy = Message::text(MessageRole::Assistant, "");
        heavy.tool_calls = vec![ToolCall {
            id: "call_1".to_string(),
            name: "search".to_string(),
            arguments: "x".repeat(1200),
        }];
        let payload = Payload::Chat {
            messages: vec![heavy],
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
        let plain = estimate_input_tokens(&payload);
        let pessimistic = estimate_input_tokens_pessimistic(&payload);
        assert!(
            pessimistic > plain,
            "tool-call arguments count pessimistically ({pessimistic} > {plain})"
        );
        let candidate = hold_candidate("m", 0.001, 0.001, 100);
        let hold_plain = hold_usd(&candidate, plain, None).expect("priced");
        let hold_pessimistic = hold_usd(&candidate, pessimistic, None).expect("priced");
        assert!(hold_pessimistic > hold_plain);
    }

    #[test]
    fn the_hold_prices_max_tokens_when_set_and_the_model_ceiling_when_not() {
        let candidate = hold_candidate("m", 0.001, 0.01, 1024);
        let capped = hold_usd(&candidate, 100, Some(10)).unwrap();
        let uncapped = hold_usd(&candidate, 100, None).unwrap();
        let at_ceiling = hold_usd(&candidate, 100, Some(1024)).unwrap();
        assert!(capped < uncapped, "an explicit cap lowers the hold");
        assert_eq!(uncapped, at_ceiling, "unset means the model ceiling");
    }
}
