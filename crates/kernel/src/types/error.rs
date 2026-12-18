use serde::{Deserialize, Serialize};

use super::capability::Capability;
use super::config::{FallbackTrigger, MeterUnit, Window};
use super::cost::{Attribution, Cost, TokenUsage};
use uuid::Uuid;

/// A caller-actionable remedy attached to a terminal `AllGated` when no candidate
/// has a timed retry (every candidate is health-locked terminally, over budget, or
/// over its context window). Guides the caller — the gateway never acts on it
/// (tenant-agnostic; the caller owns credentials/budget/routing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HumanAction {
    /// Provider credits/billing exhausted — top up.
    TopUpCredits,
    /// Auth failed / credential invalid — rotate the key.
    RotateCredential,
    /// Every candidate was over budget — raise the budget.
    RaiseBudget,
    /// Every candidate's context window is smaller than the request — no waiting helps,
    /// and no budget change helps either. The human must route to a model with a larger
    /// window (widen or reorder the chain) or make the request smaller.
    ///
    /// Distinct from [`HumanAction::RaiseBudget`], which is about MONEY: an over-budget
    /// skip is fixed by spending more at the same model, and this one cannot be fixed by
    /// spending at all — the window is a property of the model, not of the cap. Rendering
    /// them alike would send an operator to the wrong lever.
    UseLargerContextWindow,
    /// The request requires a caller credential and none was supplied for a
    /// candidate's router (gh#240).
    ProvideCredential,
    /// Every candidate is unpriced under a dollar cap (gh#241 S14): no
    /// waiting prices a model; the operator must declare pricing (or a
    /// zero price, for a genuinely free model) for the serving model.
    DeclarePricing,
}

/// The remedy as a sentence an operator can act on, because a `Debug`-rendered
/// variant name is not one.
///
/// This exists so [`GatewayError::AllGated`] can say WHICH action is required rather
/// than only that one is: the bare "human action required" it printed before named the
/// need and hid the lever. Kept as `Display` on the enum rather than a `match` at each
/// rendering site so the four remedies cannot drift apart per site.
impl std::fmt::Display for HumanAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            HumanAction::TopUpCredits => "top up the provider account's credits",
            HumanAction::RotateCredential => "rotate the provider credential",
            HumanAction::RaiseBudget => "raise the budget",
            HumanAction::UseLargerContextWindow => {
                "route to a model with a larger context window, or send less"
            }
            HumanAction::ProvideCredential => "supply the caller's provider credential",
            HumanAction::DeclarePricing => {
                "declare pricing for the serving model (a zero price for a genuinely free model)"
            }
        })
    }
}

/// Render [`GatewayError::NoCandidates`]'s per-candidate diagnostics as a
/// trailing clause, or nothing at all when there are none.
///
/// A free function rather than an inline expression in the `#[error]` attribute
/// because the empty case must add NOTHING: appending an always-present
/// "(skipped: )" would make the common nothing-configured error read as though
/// diagnostics existed and were empty.
fn fmt_skipped(skipped: &[String]) -> String {
    if skipped.is_empty() {
        String::new()
    } else {
        format!(" — skipped: {}", skipped.join("; "))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("authentication failed for adapter '{adapter}': {message}")]
    Authentication { adapter: String, message: String },

    /// A 401 on a **bearer** credential (gh#36): the token was truthful when the
    /// consumer resolved it and went stale mid-flight (or was revoked). Unlike
    /// `Authentication` (a bad BYOK key — retrying never helps, so it locks
    /// out), this is a refresh signal: the consumer supplies a fresh bearer and
    /// calls again. The gateway never falls back or locks out on it.
    #[error("bearer token expired for adapter '{adapter}': {message}")]
    TokenExpired { adapter: String, message: String },

    #[error("rate limited by adapter '{adapter}'{}", retry_after_ms.map(|ms| format!(", retry after {ms}ms")).unwrap_or_default())]
    RateLimit {
        adapter: String,
        retry_after_ms: Option<u64>,
    },

    #[error("budget exceeded: estimated {estimated:.4}, remaining {remaining:.4}")]
    BudgetExceeded { estimated: f64, remaining: f64 },

    /// A subject's subscription quota is exhausted for this unit/window. A hard
    /// stop (per-subject, not per-provider), so it does not trigger fallback.
    #[error("{}", quota_exceeded_message(*unit, *window, *limit, *used, *subject, *requested))]
    QuotaExceeded {
        unit: MeterUnit,
        window: Window,
        limit: u64,
        used: u64,
        /// The subject whose quota refused (gh#241 S11).
        subject: Uuid,
        /// What this call asked for in `unit` (its pre-call delta).
        requested: u64,
    },

    #[error("timeout after {duration_ms}ms for model '{model}' on adapter '{adapter}'")]
    Timeout {
        adapter: String,
        model: String,
        duration_ms: u64,
    },

    #[error("provider error from adapter '{adapter}': {message}{}", status.map(|s| format!(" (status {s})")).unwrap_or_default())]
    ProviderError {
        adapter: String,
        message: String,
        status: Option<u16>,
    },

    /// The candidate cannot serve this request's INPUT — the endpoint is healthy (SP-DEC-3 D5):
    /// an image to a host that ignores images, an over-window state or question, … Falls back
    /// whatever the trigger set, is never retryable, and is never recorded as an endpoint failure.
    #[error("adapter '{adapter}' cannot serve this input: {message}")]
    InputRejected {
        adapter: String,
        message: String,
        /// Usage the host reported for a response the adapter then
        /// rejected (gh#241 S3e). `None` when the rejection happened
        /// before any response.
        usage: Option<TokenUsage>,
    },

    /// The provider answered and billed, but the reply does not
    /// satisfy the request's `response_format` (gh#239). Raised by
    /// the engine, never by an adapter. Never falls back and is
    /// never retryable: every further attempt is another paid call,
    /// and that decision belongs to the caller. A caller that
    /// meters its own budget MUST charge what `billed()` returns.
    #[error("structured output from adapter '{}' model '{}' is invalid: {}", .0.adapter, .0.model, .0.failure)]
    StructuredOutputInvalid(Box<StructuredOutputRejection>),

    #[error("model '{model}' unavailable on adapter '{adapter}'")]
    ModelUnavailable { adapter: String, model: String },

    /// The adapter exists for this capability but cannot perform the
    /// requested sub-operation (e.g. a chat adapter that has no streaming,
    /// or structured output). Falls back like `InputRejected` (gh#103):
    /// the next candidate may support what this one does not.
    #[error("adapter '{adapter}' does not support {what}")]
    Unsupported { adapter: String, what: String },

    /// Selection admitted nothing, and every rejection was STRUCTURAL —
    /// misconfiguration, a wrong capability, or a request-level routing filter.
    /// Distinct from [`GatewayError::AllGated`], where the rejections were gates
    /// with a deadline or a human remedy; nothing about waiting changes this
    /// one.
    ///
    /// `skipped` carries the same per-candidate diagnostics `AllGated` does
    /// (`"router:model — reason"`), and it is load-bearing rather than
    /// decorative. Before it existed the caller got only the capability, so the
    /// likeliest first-use failure of per-request routing preferences — a typo'd
    /// `only: { routers: ["anthorpic"] }` — rendered as "no candidates available
    /// for capability 'TextChat'" with no mention that a filter had rejected
    /// everything. Empty when selection had nothing to reject at all (nothing
    /// configured for the capability).
    #[error("no candidates available for capability '{capability:?}'{}", crate::types::error::fmt_skipped(.skipped))]
    NoCandidates {
        capability: Capability,
        skipped: Vec<String>,
    },

    #[error("gateway not configured — no routers, models, or chains have been set")]
    NotConfigured,

    /// The request itself is malformed in a way no candidate could accept
    /// (e.g. a decision call with no questions). Raised before selection and
    /// never a fallback trigger — every candidate would reject it identically.
    #[error("invalid request: {message}")]
    InvalidRequest { message: String },

    #[error("all {attempts} attempts failed: {errors}")]
    AllAttemptsFailed {
        attempts: usize,
        errors: String,
        /// Structured per-attempt diagnostics, preserved alongside the
        /// flattened `errors` string so callers can inspect the full
        /// [`Attempt`](crate::types::trace::Attempt) records on total failure.
        attempts_detail: Vec<crate::types::trace::Attempt>,
        /// The failed call's attribution (gh#241 S7): present exactly
        /// when a failed ledger row was built for this call.
        attribution: Option<Box<Attribution>>,
        /// Whether trying again later could plausibly succeed (SP-OPS-1.3).
        ///
        /// `true` iff at least one candidate failed with a **non-limit fault** — a 5xx,
        /// a network error, or an unclassified fault — which may clear on its own.
        /// `false` when exhaustion was reached without any such fault, by one of two
        /// routes: a terminal limit (401 / credits) that `Stop`ped the walk early and
        /// left later candidates un-attempted, or input rejections
        /// ([`GatewayError::InputRejected`], SP-DEC-3 D5) — the same input fails the
        /// same way again. No amount of waiting fixes either.
        ///
        /// Exists because the distinction was previously **computed and discarded**.
        /// `exhaustion::contribution_for` already classifies every attempt as
        /// `Timed` / `Terminal` / `HardFailure`, but `all_gated_error` consumed that and
        /// returned only `Option<AllGated>`, so a caller holding `AllAttemptsFailed`
        /// could recover the cause only by string-matching provider prose in `errors` —
        /// which mis-retries a permanent auth failure and mis-fails a transient 5xx.
        /// The orchestrator keys its bounded retry on this field.
        retryable: bool,
    },

    /// Every candidate was gated (health-locked / cooling / breaker-open / over
    /// budget / over its context window) — none was attemptable. `resume_after` is
    /// the **wall-clock** earliest eligibility (min over timed gates); `None` ⇒ no
    /// gate clears on its own and the caller must not pause forever. `skipped` is
    /// human-readable diagnostics. Distinct from `AllAttemptsFailed` (a candidate
    /// genuinely failed) and `NoCandidates` (nothing configured/eligible). Never
    /// triggers fallback.
    ///
    /// **The two fields are independent, and the caller must key on `resume_after`
    /// alone.** `human_action` is DIAGNOSIS, and it can be `Some` beside a `Some`
    /// `resume_after`: a chain with one breaker-open candidate and one whose window is
    /// too small for the request yields a wake (the breaker will close) AND a remedy
    /// (nothing about waiting makes the other model bigger). Reading `human_action` as
    /// "this is terminal" was safe only while `all_gated_error` nulled it whenever a
    /// wake existed, which threw the remedy away — see that function for why the
    /// suppression was removed.
    ///
    /// **`Display` renders all three fields**, and that is load-bearing rather than
    /// cosmetic: the orchestrator's `classify_gateway_error` builds its journaled reason
    /// from `err.to_string()`, so anything `Display` drops never reaches the operator who
    /// has to act. It rendered only the first field for several slices, which silently
    /// discarded every per-candidate reason and the remedy alike — the caller was told
    /// "human action required" and not which.
    ///
    /// **A `human_action` makes this PAUSABLE, and a bare gating does not.** The
    /// orchestrator maps `resume_after: Some(t)` to a timed pause, `resume_after: None`
    /// with a `human_action` to the indefinite HOTL pause class (never auto-woken;
    /// cleared by an operator's `force_wake` once they have acted on the remedy), and
    /// `None` with no action at all to a node failure. So the caller does not pause
    /// forever on nothing — it pauses only where a named party can end the pause. Earlier
    /// revisions of this doc said a caller must never pause on this variant, which was
    /// the pre-2026-09-04 rule (risk M1) and is no longer true.
    #[error("all candidates gated{}{}{}",
        resume_after
            .map(|t| format!(", resume after {t}"))
            .unwrap_or_default(),
        match (human_action, resume_after) {
            (Some(h), _) => format!(", human action required: {h}"),
            // No remedy AND no deadline: `all_gated_error` cannot build this (a gate is
            // either Timed or Terminal, and Terminal always carries an action), so it
            // is a hand-constructed value. Say the bare thing rather than nothing.
            (None, None) => ", human action required".to_string(),
            (None, Some(_)) => String::new(),
        },
        if skipped.is_empty() {
            String::new()
        } else {
            format!(" (skipped: {})", skipped.join(" | "))
        })]
    AllGated {
        resume_after: Option<chrono::DateTime<chrono::Utc>>,
        skipped: Vec<String>,
        human_action: Option<HumanAction>,
        /// The attempts the walk made before every candidate turned
        /// out gated (gh#241 S7). Empty when selection admitted
        /// nothing.
        attempts_detail: Vec<crate::types::trace::Attempt>,
        /// The failed call's attribution (gh#241 S7), as on
        /// [`GatewayError::AllAttemptsFailed`].
        attribution: Option<Box<Attribution>>,
    },

    /// A multi-leg workflow (consensus, purpose — gh#241 S18) stopped
    /// mid-flight: `source` is the failure that ended it, and
    /// `served_attributions` names every leg that was already paid for and
    /// served, so the caller can reconcile instead of discovering paid legs
    /// one ledger row at a time. Never constructed with an empty served
    /// list — with nothing served the workflow returns `source` bare — and
    /// a caller refusal (`QuotaExceeded` / `InvalidRequest`) is the only
    /// source kind that aborts a consensus debate; other leg failures stay
    /// per-leg results.
    #[error("workflow aborted after {} served leg(s): {source}", served_attributions.len())]
    WorkflowAborted {
        source: Box<GatewayError>,
        served_attributions: Vec<Attribution>,
    },

    /// A model in the resolved chain is still provisioning (pulling / loading)
    /// and no ready fallback candidate exists. Terminal for this request — the
    /// caller retries once the supervisor reports the model ready. Never
    /// triggers fallback (a provisioning model is not a provider fault).
    #[error("model '{model}' not ready: {phase:?}")]
    ModelNotReady {
        model: String,
        phase: crate::readiness::ProvisionPhase,
    },

    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("network error: {0}")]
    Network(reqwest::Error),

    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
}

/// `reqwest::Error` → [`GatewayError`]. A timeout (`is_timeout()`) maps to
/// [`GatewayError::Timeout`] so `should_trigger_fallback` can fall over to the
/// next candidate (gh#99); every other transport fault stays
/// [`GatewayError::Network`], which never triggers fallback.
///
/// Best-effort adapter/model: the transport error carries neither, so the
/// adapter is `"http"` and the model `"(unknown)"`. Callers that know both
/// should use `cloud_providers::base::map_reqwest_error` for a precise
/// variant instead — this `From` is the safety net for direct `?` sites.
/// `duration_ms` is `0` (unknown) for the same reason: reqwest does not
/// expose the elapsed time on the error.
impl From<reqwest::Error> for GatewayError {
    fn from(e: reqwest::Error) -> Self {
        if e.is_timeout() {
            GatewayError::Timeout {
                adapter: "http".into(),
                model: "(unknown)".into(),
                duration_ms: 0,
            }
        } else {
            GatewayError::Network(e)
        }
    }
}

/// One schema violation, located in the CALLER'S schema. Never
/// carries reply text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SchemaViolation {
    /// JSON Pointer to the schema keyword that failed
    /// (`/properties/verdict/enum`), at most 256 chars, cut on a char
    /// boundary.
    pub schema_path: String,
}

impl SchemaViolation {
    pub fn new(schema_path: impl Into<String>) -> Self {
        let path = schema_path.into();
        let cut = path
            .char_indices()
            .nth(256)
            .map(|(i, _)| i)
            .unwrap_or(path.len());
        Self {
            schema_path: path[..cut].to_string(),
        }
    }
}

/// Why a reply did not satisfy the request's `response_format`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum StructuredOutputFailure {
    /// No text content.
    Empty,
    /// The reply stopped at the token cap (`FinishReason::Length`)
    /// and is not a complete JSON document.
    Truncated,
    /// The content is not a JSON document. Position only, never the
    /// text.
    NotJson { line: usize, column: usize },
    /// The content parsed as JSON but violates the schema. At most 8
    /// entries; `total` is the full count.
    SchemaMismatch {
        violations: Vec<SchemaViolation>,
        total: usize,
    },
}

impl std::fmt::Display for StructuredOutputFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "empty reply"),
            Self::Truncated => write!(f, "truncated at the token cap"),
            Self::NotJson { line, column } => {
                write!(f, "not valid JSON (line {line} column {column})")
            }
            Self::SchemaMismatch { total, .. } => {
                write!(f, "schema mismatch ({total} violations)")
            }
        }
    }
}

impl std::error::Error for StructuredOutputFailure {}

/// A reply the provider produced, and billed, that the gateway
/// refused (gh#239). Raised by the engine, never by an adapter.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StructuredOutputRejection {
    /// Router that served the reply.
    pub adapter: String,
    /// Registry model id: the id a success puts on
    /// `InferenceResponse.model`.
    pub model: String,
    /// The model id that was sent on the wire.
    pub api_model_id: String,
    pub failure: StructuredOutputFailure,
    /// Normalised finish reason (lets a caller tell
    /// `content_filter` from `stop`).
    pub finish_reason: Option<crate::types::io::FinishReason>,
    /// The refused call's attribution (gh#241): usage, priced cost
    /// and basis, and the charge — the bill `billed()` hands back.
    pub attribution: Box<crate::types::cost::Attribution>,
    /// Every step of the walk, ending with the rejected attempt.
    pub attempts_detail: Vec<crate::types::trace::Attempt>,
}

impl StructuredOutputRejection {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        adapter: String,
        model: String,
        api_model_id: String,
        failure: StructuredOutputFailure,
        finish_reason: Option<crate::types::io::FinishReason>,
        attribution: Box<crate::types::cost::Attribution>,
        attempts_detail: Vec<crate::types::trace::Attempt>,
    ) -> Self {
        Self {
            adapter,
            model,
            api_model_id,
            failure,
            finish_reason,
            attribution,
            attempts_detail,
        }
    }
}

/// The bill on a billed failure (gh#239 §2.3): what to charge when
/// `StructuredOutputInvalid` reaches a metering `Err` arm.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct BilledFailure<'a> {
    pub adapter: &'a str,
    pub model: &'a str,
    pub api_model_id: &'a str,
    pub usage: Option<&'a TokenUsage>,
    pub cost: Option<&'a Cost>,
}

/// The two `QuotaExceeded` sentences (gh#241 S11): who refused and
/// what was asked, or — when the ask alone exceeds the limit — that
/// it can never fit (in which form the subject id is not printed).
fn quota_exceeded_message(
    unit: MeterUnit,
    window: Window,
    limit: u64,
    used: u64,
    subject: Uuid,
    requested: u64,
) -> String {
    let effective_limit = if unit == MeterUnit::CostUsdMillis {
        limit.saturating_mul(1_000)
    } else {
        limit
    };
    if requested > effective_limit {
        format!(
            "quota exceeded: a single request of {requested} {unit:?} can never fit              the {limit} {unit:?} limit for this {window:?}"
        )
    } else {
        format!(
            "quota exceeded for subject {subject}: requested {requested} {unit:?}              in this {window:?} (used {used} of {limit} {unit:?})"
        )
    }
}

impl GatewayError {
    /// Could trying again later plausibly succeed? The single-candidate
    /// variants answer from their own shape. `AllAttemptsFailed` is an
    /// AGGREGATE and cannot: it is raised both when a 5xx exhausted the
    /// chain (worth retrying) and when a terminal limit stopped the walk
    /// (never worth retrying). It used to answer `false` for both — safe,
    /// but it is why a transient provider fault killed an orchestrator run
    /// permanently. It now defers to the `retryable` flag the gateway
    /// populates from its own per-attempt classification (SP-OPS-1.3).
    ///
    /// `Some` when this error describes a call the provider billed.
    /// A consumer that reserves or commits spend outside
    /// `GatewayStore` calls this in EVERY `Err` arm, wildcard arms
    /// included, and commits what it returns instead of releasing
    /// its reservation.
    pub fn billed(&self) -> Option<BilledFailure<'_>> {
        match self {
            // A workflow abort bills exactly what its ending failure bills
            // (gh#241 S18): the served legs were already charged at their
            // own rows; this names the failure that ended the workflow.
            GatewayError::WorkflowAborted { source, .. } => source.billed(),
            Self::StructuredOutputInvalid(rejection) => Some(BilledFailure {
                adapter: &rejection.adapter,
                model: &rejection.model,
                api_model_id: &rejection.api_model_id,
                usage: rejection.attribution.usage.as_ref(),
                cost: rejection.attribution.cost.as_ref(),
            }),
            _ => None,
        }
    }

    /// The failed call's attribution, when an attempt was made and a
    /// failed call was built (gh#241 S7). `None` means no attempt was
    /// made and no ledger row exists for this error.
    pub fn attribution(&self) -> Option<&Attribution> {
        match self {
            Self::AllAttemptsFailed { attribution, .. } | Self::AllGated { attribution, .. } => {
                attribution.as_deref()
            }
            Self::StructuredOutputInvalid(rejection) => Some(&rejection.attribution),
            _ => None,
        }
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            // A workflow abort retries exactly when its ending failure
            // would have (gh#241 S18): a quota refusal never, a provider
            // fault yes.
            GatewayError::WorkflowAborted { source, .. } => source.is_retryable(),
            GatewayError::AllAttemptsFailed { retryable, .. } => *retryable,
            other => matches!(
                other,
                GatewayError::RateLimit { .. }
                    | GatewayError::Timeout { .. }
                    | GatewayError::ProviderError { .. }
                    | GatewayError::ModelUnavailable { .. }
                    | GatewayError::Network(_)
            ),
        }
    }

    pub fn should_trigger_fallback(&self, triggers: &[FallbackTrigger]) -> bool {
        // SP-DEC-3 D5: an input the candidate cannot serve falls back whatever the trigger set.
        if matches!(self, GatewayError::InputRejected { .. }) {
            return true;
        }
        // gh#103: an adapter that cannot serve the requested capability
        // (streaming, structured output, vision/tools) falls back like an
        // input rejection — the next candidate may support what this one
        // does not. Never match this on a bare `Unsupported` string elsewhere:
        // it now means "this candidate can't, try the next".
        if matches!(self, GatewayError::Unsupported { .. }) {
            return true;
        }

        if triggers.is_empty() {
            return false;
        }

        match self {
            GatewayError::RateLimit { .. } => triggers.contains(&FallbackTrigger::RateLimit),
            GatewayError::Timeout { .. } => triggers.contains(&FallbackTrigger::Timeout),
            GatewayError::ProviderError { .. } => {
                triggers.contains(&FallbackTrigger::ProviderError)
            }
            GatewayError::ModelUnavailable { .. } => {
                triggers.contains(&FallbackTrigger::ModelUnavailable)
            }
            GatewayError::BudgetExceeded { .. } => {
                triggers.contains(&FallbackTrigger::BudgetExceeded)
            }
            // Auth, TokenExpired (a refresh signal, not a candidate fault),
            // Unsupported (handled by the early return above; kept
            // here for exhaustiveness), AllAttemptsFailed, Quota (a
            // per-subject hard stop, not a provider fault), and
            // ModelNotReady (a still-provisioning model, not a provider
            // fault) never trigger fallback.
            GatewayError::Authentication { .. }
            | GatewayError::TokenExpired { .. }
            | GatewayError::Unsupported { .. }
            | GatewayError::AllAttemptsFailed { .. }
            | GatewayError::NoCandidates { .. }
            | GatewayError::QuotaExceeded { .. }
            | GatewayError::ModelNotReady { .. }
            | GatewayError::AllGated { .. }
            | GatewayError::StructuredOutputInvalid(_)
            | GatewayError::NotConfigured
            | GatewayError::InvalidConfig(_)
            | GatewayError::InvalidRequest { .. }
            // A workflow abort is a whole-workflow outcome, not a
            // candidate fault to elect fallback on (gh#241 S18).
            | GatewayError::WorkflowAborted { .. }
            | GatewayError::Network(_)
            | GatewayError::Serialization(_) => false,
            // Handled by the early return above (D5); unreachable here, and `true` to stay correct.
            GatewayError::InputRejected { .. } => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// gh#72 D2: a malformed request fails identically on every candidate, so
    /// it must neither walk the chain nor invite a retry.
    #[test]
    fn invalid_request_is_terminal_never_fallback_or_retry() {
        let e = GatewayError::InvalidRequest {
            message: "no questions".into(),
        };
        let every_trigger = [
            FallbackTrigger::RateLimit,
            FallbackTrigger::Timeout,
            FallbackTrigger::ProviderError,
            FallbackTrigger::ModelUnavailable,
            FallbackTrigger::BudgetExceeded,
        ];
        assert!(!e.should_trigger_fallback(&every_trigger));
        assert!(!e.is_retryable());
        assert_eq!(e.to_string(), "invalid request: no questions");
    }

    /// `UseLargerContextWindow` RENDERS as its own remedy, not as a spelling of
    /// `RaiseBudget`.
    ///
    /// The two are easy to conflate — both are terminal, both are "your request was
    /// too big for this candidate" — but they point at opposite levers. An over-budget
    /// skip is about MONEY and clears the moment someone raises the cap at the same
    /// model. An over-window skip cannot be cleared by spending anything: the window is
    /// a property of the model, so the operator must route to a bigger one (widen or
    /// reorder the chain) or send less.
    ///
    /// Asserted on the rendered TEXT rather than on `assert_ne!` over two unit variants,
    /// because that comparison is a tautology over a derived `PartialEq` and no
    /// plausible source defect breaks it. The defect that IS plausible is a `Display`
    /// arm that points the operator at the wrong lever — writing "raise the budget" for
    /// a window problem — and this reddens on exactly that.
    #[test]
    fn provide_credential_names_the_remedy_exactly() {
        assert_eq!(
            HumanAction::ProvideCredential.to_string(),
            "supply the caller's provider credential"
        );
    }

    #[test]
    fn use_larger_context_window_renders_a_different_remedy_from_raise_budget() {
        let window = HumanAction::UseLargerContextWindow.to_string();
        let budget = HumanAction::RaiseBudget.to_string();
        assert_ne!(
            window, budget,
            "the two remedies must not render alike: an operator handed 'raise the \
             budget' for an over-window skip can burn any amount of money and change \
             nothing"
        );
        assert!(
            window.contains("context window"),
            "the window remedy must name the window as the thing to change: {window}"
        );
        assert!(
            !window.contains("budget"),
            "and must not mention budget at all, which is the lever that cannot help \
             here: {window}"
        );
    }

    /// The `AllGated` message names every candidate's reason AND the remedy.
    ///
    /// This string is the only channel that survives to an operator on the orchestrator
    /// path: `classify_gateway_error` builds its journaled `RunPaused` / `NodeFailed`
    /// reason from `err.to_string()`, so a field that `Display` drops is a field nobody
    /// reads — and on the pause path it is what `list_paused` shows the operator who has
    /// to act before `force_wake` will help. The
    /// variant carried `skipped` and `human_action` for a whole slice while rendering
    /// neither, which made every doc comment claiming "`AllGated` renders these strings
    /// verbatim" false.
    #[test]
    fn all_gated_renders_each_candidates_reason_and_the_remedy() {
        let e = GatewayError::AllGated {
            attempts_detail: Vec::new(),
            attribution: None,
            resume_after: None,
            skipped: vec![
                "anthropic:small — estimated 20000 input tokens exceeds the model's \
                 8192-token context window"
                    .to_string(),
                "openai:tiny — estimated 20000 input tokens exceeds the model's \
                 4096-token context window"
                    .to_string(),
            ],
            human_action: Some(HumanAction::UseLargerContextWindow),
        };
        let shown = e.to_string();
        assert!(
            shown.contains("estimated 20000") && shown.contains("8192-token"),
            "the per-candidate diagnostics must reach the operator — both the estimate \
             and the window it exceeded: {shown}"
        );
        assert!(
            shown.contains("4096-token"),
            "and EVERY candidate's reason, not just the first: {shown}"
        );
        assert!(
            shown.contains("larger context window"),
            "as must the remedy, or the message says 'human action required' without \
             saying which: {shown}"
        );
    }

    /// A wake and a remedy render TOGETHER — the two fields are independent.
    ///
    /// The old `#[error]` put them in an `unwrap_or_else`, so a `Some` `resume_after`
    /// swallowed the remedy at the rendering layer as well as at the aggregation one.
    /// A chain with one breaker-open candidate and one whose window is too small
    /// produces exactly this pair, and the operator needs both: retry at `t`, and the
    /// other model will still be too small then.
    #[test]
    fn all_gated_renders_a_wake_and_a_remedy_together() {
        let t = chrono::Utc::now() + chrono::Duration::minutes(5);
        let shown = GatewayError::AllGated {
            attempts_detail: Vec::new(),
            attribution: None,
            resume_after: Some(t),
            skipped: vec![
                "noop:small — circuit breaker open".to_string(),
                "noop:big — estimated 200000 input tokens exceeds the model's \
                 128000-token context window"
                    .to_string(),
            ],
            human_action: Some(HumanAction::UseLargerContextWindow),
        }
        .to_string();
        assert!(
            shown.contains("resume after"),
            "the wake decides whether the caller pauses: {shown}"
        );
        assert!(
            shown.contains("larger context window"),
            "and the remedy says what will still be wrong after it: {shown}"
        );
    }

    #[test]
    fn error_display_messages() {
        let err = GatewayError::Authentication {
            adapter: "openai".to_string(),
            message: "invalid key".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "authentication failed for adapter 'openai': invalid key"
        );

        let err = GatewayError::RateLimit {
            adapter: "anthropic".to_string(),
            retry_after_ms: Some(5000),
        };
        assert_eq!(
            err.to_string(),
            "rate limited by adapter 'anthropic', retry after 5000ms"
        );

        let err = GatewayError::BudgetExceeded {
            estimated: 1.5,
            remaining: 0.5,
        };
        assert_eq!(
            err.to_string(),
            "budget exceeded: estimated 1.5000, remaining 0.5000"
        );

        let err = GatewayError::AllAttemptsFailed {
            attribution: None,
            attempts: 3,
            errors: "x".into(),
            attempts_detail: Vec::new(),
            retryable: false,
        };
        assert_eq!(err.to_string(), "all 3 attempts failed: x");

        let err = GatewayError::InvalidConfig("no routers configured".into());
        assert_eq!(
            err.to_string(),
            "invalid configuration: no routers configured"
        );
    }

    fn rejection(failure: StructuredOutputFailure) -> GatewayError {
        GatewayError::StructuredOutputInvalid(Box::new(StructuredOutputRejection::new(
            "anthropic".into(),
            "claude".into(),
            "claude".into(),
            failure,
            None,
            Box::new(crate::types::cost::Attribution {
                call_id: uuid::Uuid::new_v4(),
                router: "anthropic".into(),
                model: "claude".into(),
                api_model_id: "claude".into(),
                usage: None,
                cost: None,
                cost_basis: crate::types::cost::CostBasis::Unpriced,
                cost_estimated: None,
                charged_usd_micros: 0,
                credential_source: None,
            }),
            Vec::new(),
        )))
    }

    #[test]
    fn structured_output_invalid_never_falls_back_whatever_the_triggers() {
        let err = rejection(StructuredOutputFailure::Empty);
        assert!(!err.should_trigger_fallback(&[]));
        assert!(!err.should_trigger_fallback(&[FallbackTrigger::ProviderError]));
        assert!(!err.should_trigger_fallback(&[FallbackTrigger::RateLimit]));
        assert!(!err.should_trigger_fallback(&[FallbackTrigger::Timeout]));
    }

    #[test]
    fn billed_is_some_only_for_a_billed_variant() {
        // One sample of every other variant shape returns None.
        let others: Vec<GatewayError> = vec![
            GatewayError::RateLimit {
                adapter: "a".into(),
                retry_after_ms: None,
            },
            GatewayError::Timeout {
                adapter: "a".into(),
                model: "m".into(),
                duration_ms: 1,
            },
            GatewayError::ProviderError {
                adapter: "a".into(),
                message: "m".into(),
                status: Some(500),
            },
            GatewayError::InputRejected {
                adapter: "a".into(),
                message: "m".into(),
                usage: Some(TokenUsage {
                    input_tokens: 1,
                    output_tokens: 1,
                    total_tokens: 2,
                    ..TokenUsage::default()
                }),
            },
            GatewayError::AllAttemptsFailed {
                attempts: 1,
                errors: "x".into(),
                attempts_detail: Vec::new(),
                retryable: false,
                attribution: None,
            },
            GatewayError::NotConfigured,
        ];
        for v in &others {
            assert!(v.billed().is_none(), "{v:?}");
        }

        // The rejection returns its bill.
        let err = GatewayError::StructuredOutputInvalid(Box::new(StructuredOutputRejection::new(
            "anthropic".into(),
            "claude".into(),
            "claude-4".into(),
            StructuredOutputFailure::NotJson { line: 1, column: 3 },
            None,
            Box::new(crate::types::cost::Attribution {
                call_id: uuid::Uuid::new_v4(),
                router: "anthropic".into(),
                model: "claude".into(),
                api_model_id: "claude-4".into(),
                usage: Some(TokenUsage {
                    input_tokens: 10,
                    output_tokens: 5,
                    total_tokens: 15,
                    ..TokenUsage::default()
                }),
                cost: Some(Cost::flat(0.01)),
                cost_basis: crate::types::cost::CostBasis::Priced,
                cost_estimated: None,
                charged_usd_micros: 10_000,
                credential_source: None,
            }),
            Vec::new(),
        )));
        let billed = err.billed().expect("a billed variant");
        assert_eq!(billed.adapter, "anthropic");
        assert_eq!(billed.model, "claude");
        assert_eq!(billed.api_model_id, "claude-4");
        assert_eq!(billed.usage.map(|u| u.input_tokens), Some(10));
        assert_eq!(billed.cost.map(|c| c.total_cost), Some(0.01));
    }

    #[test]
    fn structured_output_invalid_is_not_retryable() {
        assert!(!rejection(StructuredOutputFailure::Truncated).is_retryable());
    }

    #[test]
    fn structured_output_failure_display_is_kind_and_count_only() {
        assert_eq!(StructuredOutputFailure::Empty.to_string(), "empty reply");
        assert_eq!(
            StructuredOutputFailure::Truncated.to_string(),
            "truncated at the token cap"
        );
        assert_eq!(
            StructuredOutputFailure::NotJson { line: 1, column: 5 }.to_string(),
            "not valid JSON (line 1 column 5)"
        );
        let mismatch = StructuredOutputFailure::SchemaMismatch {
            violations: vec![SchemaViolation::new("/properties/verdict/enum")],
            total: 3,
        }
        .to_string();
        assert_eq!(mismatch, "schema mismatch (3 violations)");
        assert!(
            !mismatch.contains('/'),
            "no schema path in Display: {mismatch}"
        );
    }

    #[test]
    fn structured_output_failure_round_trips_as_tagged_json() {
        let not_json = StructuredOutputFailure::NotJson { line: 1, column: 5 };
        let value = serde_json::to_value(&not_json).expect("serialises");
        assert_eq!(
            value,
            serde_json::json!({"kind": "not_json", "line": 1, "column": 5})
        );
        let back: StructuredOutputFailure = serde_json::from_value(value).expect("deserialises");
        assert_eq!(back, not_json);

        let mismatch = StructuredOutputFailure::SchemaMismatch {
            violations: vec![SchemaViolation::new("/type")],
            total: 1,
        };
        let value = serde_json::to_value(&mismatch).expect("serialises");
        assert_eq!(
            value,
            serde_json::json!({
                "kind": "schema_mismatch",
                "violations": [{"schema_path": "/type"}],
                "total": 1
            })
        );
        let back: StructuredOutputFailure = serde_json::from_value(value).expect("deserialises");
        assert_eq!(back, mismatch);
    }

    #[test]
    fn gateway_error_stays_below_the_large_err_threshold() {
        let size = std::mem::size_of::<GatewayError>();
        eprintln!("GatewayError size: {size}");
        assert!(size < 128, "GatewayError is {size} bytes");
    }

    #[test]
    fn attribution_is_none_for_variants_that_carry_none() {
        let variants = [
            GatewayError::InputRejected {
                adapter: "a".into(),
                message: "m".into(),
                usage: None,
            },
            GatewayError::ProviderError {
                adapter: "a".into(),
                message: "m".into(),
                status: Some(500),
            },
            GatewayError::Timeout {
                adapter: "a".into(),
                model: "m".into(),
                duration_ms: 1,
            },
            GatewayError::AllAttemptsFailed {
                attempts: 0,
                errors: String::new(),
                attempts_detail: Vec::new(),
                retryable: false,
                attribution: None,
            },
            GatewayError::AllGated {
                resume_after: None,
                skipped: Vec::new(),
                human_action: None,
                attempts_detail: Vec::new(),
                attribution: None,
            },
        ];
        for v in &variants {
            assert!(v.attribution().is_none(), "{v:?}");
        }
    }

    #[test]
    fn is_retryable() {
        assert!(
            GatewayError::RateLimit {
                adapter: "a".into(),
                retry_after_ms: None,
            }
            .is_retryable()
        );

        assert!(
            GatewayError::Timeout {
                adapter: "a".into(),
                model: "m".into(),
                duration_ms: 1000,
            }
            .is_retryable()
        );

        assert!(
            GatewayError::ProviderError {
                adapter: "a".into(),
                message: "err".into(),
                status: Some(500),
            }
            .is_retryable()
        );

        assert!(
            GatewayError::ModelUnavailable {
                adapter: "a".into(),
                model: "m".into(),
            }
            .is_retryable()
        );

        // Not retryable
        assert!(
            !GatewayError::Authentication {
                adapter: "a".into(),
                message: "bad".into(),
            }
            .is_retryable()
        );

        assert!(
            !GatewayError::TokenExpired {
                adapter: "a".into(),
                message: "stale".into(),
            }
            .is_retryable(),
            "an expired bearer is a refresh signal, not a retry"
        );

        assert!(
            !GatewayError::BudgetExceeded {
                estimated: 1.0,
                remaining: 0.5,
            }
            .is_retryable()
        );

        assert!(
            !GatewayError::AllAttemptsFailed {
                attribution: None,
                attempts: 3,
                errors: String::new(),
                attempts_detail: Vec::new(),
                retryable: false,
            }
            .is_retryable(),
            "an aggregate with no hard fault is not retryable"
        );
        // SP-OPS-1.3: and the same variant IS retryable when the gateway saw a hard
        // fault. Without this half the assertion above passes on a hardcoded `false`.
        assert!(
            GatewayError::AllAttemptsFailed {
                attribution: None,
                attempts: 3,
                errors: String::new(),
                attempts_detail: Vec::new(),
                retryable: true,
            }
            .is_retryable(),
            "a 5xx-driven exhaustion must be retryable"
        );
    }

    #[test]
    fn should_trigger_fallback_matches_triggers() {
        let triggers = vec![FallbackTrigger::RateLimit, FallbackTrigger::Timeout];

        assert!(
            GatewayError::RateLimit {
                adapter: "a".into(),
                retry_after_ms: None,
            }
            .should_trigger_fallback(&triggers)
        );

        assert!(
            GatewayError::Timeout {
                adapter: "a".into(),
                model: "m".into(),
                duration_ms: 1000,
            }
            .should_trigger_fallback(&triggers)
        );

        // ProviderError not in the trigger set
        assert!(
            !GatewayError::ProviderError {
                adapter: "a".into(),
                message: "err".into(),
                status: None,
            }
            .should_trigger_fallback(&triggers)
        );
    }

    #[test]
    fn an_input_rejection_without_a_response_has_no_usage() {
        let err = GatewayError::InputRejected {
            adapter: "laya".into(),
            message: "image input".into(),
            usage: None,
        };
        let GatewayError::InputRejected { usage, .. } = &err else {
            panic!("expected InputRejected, got {err:?}");
        };
        assert!(usage.is_none());
    }

    #[test]
    fn input_rejected_falls_back_whatever_the_trigger_set() {
        let err = GatewayError::InputRejected {
            usage: None,
            adapter: "laya".into(),
            message: "image input".into(),
        };
        assert!(err.should_trigger_fallback(&[]));
        assert!(err.should_trigger_fallback(&[FallbackTrigger::RateLimit]));
    }

    #[test]
    fn input_rejected_is_never_retryable() {
        assert!(
            !GatewayError::InputRejected {
                usage: None,
                adapter: "laya".into(),
                message: "image input".into(),
            }
            .is_retryable()
        );
    }

    #[test]
    fn input_rejected_display_names_adapter_and_message() {
        let text = GatewayError::InputRejected {
            usage: None,
            adapter: "laya".into(),
            message: "image input".into(),
        }
        .to_string();
        assert!(text.contains("laya"), "{text}");
        assert!(text.contains("image input"), "{text}");
    }

    #[test]
    fn should_trigger_fallback_empty_triggers() {
        let triggers: Vec<FallbackTrigger> = vec![];

        assert!(
            !GatewayError::RateLimit {
                adapter: "a".into(),
                retry_after_ms: None,
            }
            .should_trigger_fallback(&triggers)
        );

        assert!(
            !GatewayError::Timeout {
                adapter: "a".into(),
                model: "m".into(),
                duration_ms: 1000,
            }
            .should_trigger_fallback(&triggers)
        );
    }

    #[test]
    fn auth_error_never_triggers_fallback() {
        let all_triggers = vec![
            FallbackTrigger::RateLimit,
            FallbackTrigger::Timeout,
            FallbackTrigger::ProviderError,
            FallbackTrigger::ModelUnavailable,
            FallbackTrigger::BudgetExceeded,
        ];

        assert!(
            !GatewayError::Authentication {
                adapter: "a".into(),
                message: "bad key".into(),
            }
            .should_trigger_fallback(&all_triggers)
        );

        assert!(
            !GatewayError::AllAttemptsFailed {
                attribution: None,
                attempts: 5,
                errors: String::new(),
                attempts_detail: Vec::new(),
                retryable: true,
            }
            .should_trigger_fallback(&all_triggers)
        );
    }

    #[test]
    fn model_not_ready_never_triggers_fallback_and_is_not_retryable() {
        let all_triggers = vec![
            FallbackTrigger::RateLimit,
            FallbackTrigger::Timeout,
            FallbackTrigger::ProviderError,
            FallbackTrigger::ModelUnavailable,
            FallbackTrigger::BudgetExceeded,
        ];
        let e = GatewayError::ModelNotReady {
            model: "gemma".into(),
            phase: crate::readiness::ProvisionPhase::Downloading {
                done: 1,
                total: Some(10),
            },
        };
        assert!(!e.should_trigger_fallback(&all_triggers));
        assert!(!e.is_retryable());
        assert!(e.to_string().contains("gemma"));
    }

    #[test]
    fn unsupported_error_displays_adapter_and_capability() {
        let e = GatewayError::Unsupported {
            adapter: "grok".into(),
            what: "streaming".into(),
        };
        let s = e.to_string();
        assert!(s.contains("grok"));
        assert!(s.contains("streaming"));
    }

    #[test]
    fn unsupported_error_triggers_fallback_and_is_not_retryable() {
        // gh#103: Unsupported means "this candidate can't, try the next"
        // (streaming, structured output, vision/tools) — it falls back even
        // with no triggers configured, like InputRejected.
        let e = GatewayError::Unsupported {
            adapter: "a".into(),
            what: "streaming".into(),
        };
        assert!(e.should_trigger_fallback(&[]));
        assert!(!e.is_retryable());
    }

    #[test]
    fn all_gated_is_terminal_and_displays() {
        let all_triggers = vec![
            FallbackTrigger::RateLimit,
            FallbackTrigger::Timeout,
            FallbackTrigger::ProviderError,
            FallbackTrigger::ModelUnavailable,
            FallbackTrigger::BudgetExceeded,
        ];
        let e = GatewayError::AllGated {
            attempts_detail: Vec::new(),
            attribution: None,
            resume_after: None,
            skipped: vec!["r:m — model locked out (Auth)".to_string()],
            human_action: Some(HumanAction::TopUpCredits),
        };
        assert!(!e.should_trigger_fallback(&all_triggers)); // terminal — never falls over
        assert!(!e.is_retryable()); // a durable pause, not an immediate retry
        assert!(e.to_string().contains("all candidates gated"));
    }

    #[test]
    fn from_serde_error() {
        // Force a serde_json error and convert via From impl
        let serde_err = serde_json::from_str::<serde_json::Value>("{{bad json").unwrap_err();
        let gw_err: GatewayError = serde_err.into();
        assert!(
            matches!(gw_err, GatewayError::Serialization(_)),
            "expected Serialization, got: {gw_err:?}",
        );
        assert!(gw_err.to_string().contains("serialization error"));
    }

    #[test]
    fn model_unavailable_triggers_fallback() {
        let triggers = vec![FallbackTrigger::ModelUnavailable];
        assert!(
            GatewayError::ModelUnavailable {
                adapter: "a".into(),
                model: "m".into(),
            }
            .should_trigger_fallback(&triggers)
        );
    }

    #[test]
    fn budget_exceeded_triggers_fallback() {
        let triggers = vec![FallbackTrigger::BudgetExceeded];
        assert!(
            GatewayError::BudgetExceeded {
                estimated: 1.0,
                remaining: 0.5,
            }
            .should_trigger_fallback(&triggers)
        );
    }

    #[test]
    fn network_error_not_retryable_for_fallback() {
        // Network errors are retryable but should NOT trigger fallback
        let all_triggers = vec![
            FallbackTrigger::RateLimit,
            FallbackTrigger::Timeout,
            FallbackTrigger::ProviderError,
            FallbackTrigger::ModelUnavailable,
            FallbackTrigger::BudgetExceeded,
        ];

        // We can't easily construct a reqwest::Error, so test the pattern
        // indirectly via the NoCandidates variant (also doesn't trigger fallback)
        assert!(
            !GatewayError::NoCandidates {
                capability: Capability::TextChat,
                skipped: Vec::new(),
            }
            .should_trigger_fallback(&all_triggers)
        );
    }

    #[test]
    fn quota_exceeded_display_names_the_request() {
        let subject = Uuid::new_v4();
        let err = GatewayError::QuotaExceeded {
            unit: MeterUnit::Requests,
            window: Window::Day,
            limit: 100,
            used: 100,
            subject,
            requested: 5,
        };
        let text = err.to_string();
        assert!(text.contains("5"), "names what was asked: {text}");
        assert!(text.contains(&subject.to_string()), "names who: {text}");
    }

    #[test]
    fn a_request_larger_than_the_limit_says_it_can_never_fit() {
        let subject = Uuid::new_v4();
        let err = GatewayError::QuotaExceeded {
            unit: MeterUnit::Requests,
            window: Window::Day,
            limit: 100,
            used: 0,
            subject,
            requested: 500,
        };
        let text = err.to_string();
        assert!(text.contains("can never fit"), "says so plainly: {text}");
        assert!(
            !text.contains(&subject.to_string()),
            "the subject id is not printed: {text}"
        );
    }
}
