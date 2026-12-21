use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::capability::Capability;

fn default_true() -> bool {
    true
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RouterConfig {
    /// Which wire implementation serves this router (gh#201): the adapter
    /// kind the facade builds (`"openai"`, `"anthropic"`, `"openrouter"`,
    /// …). `None` — and, in a config file, an absent key — means "the
    /// router's own id", so configs authored before this field existed wire
    /// exactly as before. Set it to share one adapter kind across several
    /// router ids (`"groq"` and `"azure"` both with `adapter = "openai"`):
    /// each router still registers its adapter under its own id, so each
    /// keeps its own `url`/credentials while speaking the same wire.
    /// Kinds whose adapter cannot register under a different id (every
    /// fixed-id provider other than the OpenAI-compatible and System One
    /// families) require the router id to equal the kind; the facade records
    /// the mismatch in `BuildSkipped` instead of building it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    /// Which plane this router runs on (gh#237): `Local` is on-device
    /// (llama.cpp, ONNX engines), `Cloud` is a hosted provider. Used for
    /// attempts that have no chain entry (direct dispatch); a chain
    /// entry's own `plane` (gh#37) keeps precedence. `#[serde(default)]`
    /// so configs authored before this field parse unchanged (Cloud).
    #[serde(default)]
    pub plane: Plane,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Literal API key — populated by the caller (e.g. the daemon resolves
    /// from Keychain and inserts it here before passing the config to an
    /// adapter). Takes precedence over `api_key_env` when both are set —
    /// but loses to `bearer_token` below (the bearer form is more specific
    /// when both are configured).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// A resolved **bearer** credential (gh#36): an already-resolved
    /// OAuth access token, injected as `Authorization: Bearer …`. Setting it
    /// marks this router's auth as bearer-kind: a 401 then surfaces as
    /// [`TokenExpired`](super::error::GatewayError::TokenExpired) (refresh and
    /// call again) instead of a terminal lockout. Takes precedence over
    /// `api_key`/`api_key_env`; the per-request `credentials` override lands
    /// in whichever slot matches the router's kind. Like `api_key`, redacted
    /// in `Debug`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bearer_token: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Per-router request timeout. `None` ⇒ the adapter client's default
    /// (`cloud_providers::base::DEFAULT_TIMEOUT_SECS`, 120s) — every client
    /// is bounded; there is no unbounded path (gh#99).
    ///
    /// Dual semantics (gh#194): on unary paths this is a **total deadline**
    /// for the whole request. On streaming paths the same value is reused
    /// as a **connect deadline**, a **time-to-first-byte bound**, and an
    /// **inter-chunk idle bound** — so a stream that keeps producing
    /// chunks outlives any total timeout, while a wedged or stalled stream
    /// still ends with `GatewayError::Timeout`.
    ///
    /// For mixed deadlines on one router, put the deadline on the request:
    /// `InferenceRequest::timeout_ms` (gh#96) bounds each candidate attempt
    /// with `tokio::time::timeout` and does not touch this config knob.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

/// Custom `Debug` that never prints the literal `api_key` — it renders as
/// `Some("***")` when set, `None` when absent. `RouterConfig` (and, transitively,
/// `GatewayConfig`) can otherwise leak the key into logs / error messages.
/// Note: operator-supplied `headers` are shown as-is; do not place secrets in
/// plain `headers` (use `api_key`/`api_key_env`).
impl std::fmt::Debug for RouterConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RouterConfig")
            .field("adapter", &self.adapter)
            .field("plane", &self.plane)
            .field("url", &self.url)
            .field("api_key_env", &self.api_key_env)
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("bearer_token", &self.bearer_token.as_ref().map(|_| "***"))
            .field("enabled", &self.enabled)
            .field("timeout_ms", &self.timeout_ms)
            .field("headers", &self.headers)
            .finish()
    }
}

/// What a model costs: USD per 1,000 input / output tokens, plus an optional
/// flat per-request fee. Attached to a model as [`ModelConfig::pricing`]; absent
/// (`None`) means **unknown**, which sorts LAST under `sort: price` and fails
/// a budgeted admission (unpriced is never treated as free, gh#107). Only an
/// explicit zero (`Some(0.0)`) means free.
///
/// # Validated at the boundary (SP-ROUTE-1.1)
///
/// Every field must be **finite and non-negative** — see
/// [`validate`](ModelPricing::validate) for the rule and the reasoning.
/// `Deserialize` enforces it, so a config **file** carrying a bad price fails to
/// load with an error naming the field and the value; it cannot reach routing by
/// any path. `Serialize` is untouched, so a valid pricing round-trips unchanged.
///
/// Two values are deliberately **accepted**, stated here so neither reads as an
/// oversight: an explicit **zero** (a real price — free, sorts first, distinct
/// from `None` which is unknown and sorts last) and a **large finite** magnitude
/// such as `1e300` (any cap would be an invented threshold, and a prohibitive
/// price is a legitimate way to park a model at the back of a chain).
///
/// A price assembled **in code** bypasses `Deserialize`. The gateway's
/// `collect_validation_errors` catches it on the checked paths
/// (`try_new` / `try_update_config` / `GatewayBuilder`), and `Facade::build` —
/// the production path — **drops** the model and logs at `warn`. It drops rather
/// than nulling the price because `None` means *unknown* and unknown sorts
/// **last** — "repairing" a broken price would hand it the cheapest slot only
/// under the old free-first reading. Dropping keeps the model out of
/// cheapest-first routing entirely.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "ModelPricingRaw")]
pub struct ModelPricing {
    /// USD per 1,000 input tokens. Finite and `>= 0`.
    pub input_per_1k: f64,
    /// USD per 1,000 output tokens. Finite and `>= 0`.
    pub output_per_1k: f64,
    /// Optional flat USD fee per request. Finite and `>= 0` when `Some`.
    /// Included in both the budget estimate and `actual_cost` (gh#107).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub per_request: Option<f64>,
    /// Optional USD per 1,000 CACHED input tokens (prompt caching / prefix
    /// cache). `Cost::from_usage_with_fee_and_cached` prices the cached-read
    /// portion of `TokenUsage` at this rate when set; when `None`, cached
    /// reads bill at the full input rate (gh#203 — before this, the field
    /// existed in config but nothing reported cache tokens to price).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_per_1k: Option<f64>,
    /// Optional USD per 1,000 cache-write tokens (#241 S3d). When `None`,
    /// cache writes bill at the full input rate; when `Some`, at this rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_per_1k: Option<f64>,
}

/// Deserialization shadow for [`ModelPricing`], so [`ModelPricing::validate`]
/// runs at the boundary. A price that cannot be compared must not load at all:
/// a `NaN` makes the routing comparator intransitive and a negative price wins
/// the cheapest slot under `sort: price`.
#[derive(Deserialize)]
struct ModelPricingRaw {
    input_per_1k: f64,
    output_per_1k: f64,
    #[serde(default)]
    per_request: Option<f64>,
    #[serde(default)]
    cached_input_per_1k: Option<f64>,
    #[serde(default)]
    cache_write_per_1k: Option<f64>,
}

impl TryFrom<ModelPricingRaw> for ModelPricing {
    type Error = String;
    fn try_from(raw: ModelPricingRaw) -> Result<Self, Self::Error> {
        let p = ModelPricing {
            input_per_1k: raw.input_per_1k,
            output_per_1k: raw.output_per_1k,
            per_request: raw.per_request,
            cached_input_per_1k: raw.cached_input_per_1k,
            cache_write_per_1k: raw.cache_write_per_1k,
        };
        p.validate()?;
        Ok(p)
    }
}

impl ModelPricing {
    /// `Err(reason)` when this pricing cannot be used to COMPARE candidates.
    ///
    /// Rejects non-finite and negative values. A `NaN` makes the routing
    /// comparator intransitive — `sort_by` panics on that — and a negative
    /// price sorts FIRST under `sort: price`, winning the cheapest slot with a
    /// number that is not a price.
    ///
    /// **Zero is valid**: `Some(0.0)` is an explicit zero, distinct from
    /// `pricing: None` (unknown). An unknown price sorts last under price
    /// ordering and fails a budgeted admission, so an unpriced model can
    /// never win cheapest-first routing or pass a budget on the strength of
    /// being free when it is merely unpriced (gh#107).
    ///
    /// **A large finite value is valid**: any magnitude threshold would be
    /// invented, the routing layer already fences the overflow it can cause,
    /// and a prohibitive price is a legitimate way to park a model last.
    pub fn validate(&self) -> Result<(), String> {
        let check = |name: &str, v: f64| -> Result<(), String> {
            if !v.is_finite() {
                return Err(format!("{name} must be a finite number, got {v}"));
            }
            if v < 0.0 {
                return Err(format!("{name} must not be negative, got {v}"));
            }
            Ok(())
        };
        check("input_per_1k", self.input_per_1k)?;
        check("output_per_1k", self.output_per_1k)?;
        if let Some(per_request) = self.per_request {
            check("per_request", per_request)?;
        }
        if let Some(cached) = self.cached_input_per_1k {
            check("cached_input_per_1k", cached)?;
        }
        if let Some(write) = self.cache_write_per_1k {
            check("cache_write_per_1k", write)?;
        }
        Ok(())
    }

    /// True when no token-denominated rate is non-zero (`input_per_1k`,
    /// `output_per_1k`, `cached_input_per_1k`, and `cache_write_per_1k`
    /// when set). The cost is then the flat `per_request` fee and needs
    /// no usage.
    pub fn is_flat(&self) -> bool {
        self.input_per_1k == 0.0
            && self.output_per_1k == 0.0
            && self.cached_input_per_1k.is_none_or(|rate| rate == 0.0)
            && self.cache_write_per_1k.is_none_or(|rate| rate == 0.0)
    }
}

/// Optional catalog metadata for a model: free-tier terms plus attribute tags
/// (auth mechanism, cost band, locality). Absent ⇒ `None` ⇒ today's behaviour
/// (no free-tier accounting, no attribute-derived tiering). Pure config; not
/// persisted. See `docs/superpowers/specs/2026-08-07-sp-cat-catalog-design.md`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CatalogMeta {
    /// Free-tier terms, when the model offers a free allowance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free: Option<FreeTier>,
    /// How the model is authenticated (API key, OAuth CLI, keyless).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_type: Option<AuthType>,
    /// Explicit cost band; when absent it is derived from `pricing`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_band: Option<CostBand>,
    /// Where the model runs (local vs cloud).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locality: Option<Locality>,
    /// Arbitrary attribute labels (e.g. `"reasoning"`, `"frontier"`) used by
    /// tier predicates to derive membership on labels beyond the fixed
    /// attributes above. Absent ⇒ `[]` (backward-compatible; no tag-derived
    /// tiering).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// Free-tier terms for a model: the recurrence shape, any token allowances, an
/// optional shared-pool key (models that draw from one provider allowance
/// dedupe by this key), ToS clarity, and whether prompts train the provider.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FreeTier {
    pub free_type: FreeType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monthly_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_tokens: Option<u64>,
    /// Shared-allowance key: models sharing a provider free pool carry the same
    /// `pool_key` so budget audits count the pool once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_key: Option<String>,
    pub tos: TosVerdict,
    #[serde(default)]
    pub trains_on_prompts: bool,
}

/// The recurrence/shape of a free allowance.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum FreeType {
    RecurringDaily,
    RecurringMonthly,
    RecurringCredit,
    RecurringUncapped,
    OneTimeInitial,
    Keyless,
    Discontinued,
}

/// How clear the provider's terms of service are about free-tier use.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum TosVerdict {
    Ok,
    Caution,
    Ambiguous,
}

/// How a model is authenticated.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum AuthType {
    ApiKey,
    OauthCli,
    Keyless,
}

/// Coarse blended cost band (derived from pricing unless overridden).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum CostBand {
    Free,
    Low,
    Mid,
    High,
}

/// Where the model executes.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Locality {
    Local,
    Cloud,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelConfig {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_model_id: Option<String>,
    pub provider: String,
    pub capabilities: Vec<Capability>,
    pub context_window: u32,
    pub max_output_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
    /// Model lineage for panel distinctness (e.g. `"gemma"`, `"qwen"`,
    /// `"claude"`). Operator-declared and distinct from `provider` (the
    /// backend): `gemma4` and `qwen3` share `provider = "ollama"` but differ in
    /// family. `None` ⇒ the model id is treated as its own family for
    /// `distinct_by: family` panel checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    /// Optional catalog metadata (free-tier terms + attribute tags). Absent ⇒
    /// `None` ⇒ today's behaviour; kept serde-defaulted so existing configs
    /// deserialize unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<CatalogMeta>,
    /// Whether the model honors `Payload::Chat::response_format` (gh#97).
    /// `false` ⇒ the capability gate skips this candidate for a
    /// schema-constrained request with a recorded reason (never silently
    /// downgraded). Defaults `true` (backwards compatible: unknown means
    /// admit — the adapter still returns `Unsupported` when it truly
    /// cannot, and that falls back after gh#103).
    #[serde(default = "default_true")]
    pub supports_structured_output: bool,
    /// Whether the model honors tool calling (gh#97/#103). `false` ⇒ skip
    /// for a tool-bearing request. Defaults `true` (see above).
    #[serde(default = "default_true")]
    pub supports_tool_calling: bool,
    /// Whether the model accepts image attachments (gh#103). `false` ⇒
    /// skip for an image-bearing request. Defaults `true` (see above).
    #[serde(default = "default_true")]
    pub supports_vision: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackTrigger {
    RateLimit,
    Timeout,
    ProviderError,
    ModelUnavailable,
    BudgetExceeded,
}

/// Which plane a chain step runs on (gh#37): `Local` is on-device (llama.cpp,
/// ONNX engines), `Cloud` is a hosted provider. Bound per chain entry so a
/// split-plane chain records where each attempt ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Plane {
    /// On-device / in-process execution.
    Local,
    /// A hosted provider (the default for entries authored before this field
    /// existed: local is the special, explicitly-marked case).
    #[default]
    Cloud,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChainEntry {
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub router: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_model_id: Option<String>,
    pub priority: u8,
    /// Which plane this step runs on. `#[serde(default)]` so configs authored
    /// before gh#37 parse unchanged (as [`Plane::Cloud`]).
    #[serde(default)]
    pub plane: Plane,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FallbackChainConfig {
    pub id: String,
    pub capability: Capability,
    pub models: Vec<ChainEntry>,
    pub fallback_triggers: Vec<FallbackTrigger>,
}

/// How a [`PanelConfig`] requires its member slots to differ, so a fan-out
/// panel actually queries *distinct* experts rather than collapsing onto one
/// model. See `Gateway::execute_panel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DistinctBy {
    /// No distinctness requirement (e.g. a best-of-N / judge-selects panel).
    #[default]
    None,
    /// Slot primaries must be distinct model ids.
    Model,
    /// Slot primaries must be distinct model *families* (e.g. `gemma` vs `qwen`)
    /// — the axis that matters for consensus independence. See
    /// [`ModelConfig::family`].
    Family,
}

/// One member of a [`PanelConfig`]: a reference to an existing fallback chain,
/// so the slot inherits that chain's primary model plus its fallback legs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PanelSlot {
    /// Name of a chain in [`GatewayConfig::chains`] to run for this slot.
    pub chain: String,
    /// Human role label (e.g. `"proposer"`, `"challenger"`, `"reviewer"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// System prompt applied to **this slot only**, layered after any base
    /// request system prompt — so each debater can take a distinct persona
    /// (e.g. `"argue in favour"` vs `"red-team the proposal"`) instead of every
    /// slot receiving the identical request. Mirrors [`RoleSpec::system_prompt`]
    /// for the synthesizer/judge. No effect on non-chat capabilities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
}

/// A fan-out "panel": N slots (each a chain) run concurrently for one request,
/// returning all N answers for downstream aggregation (consensus / ensemble /
/// best-of-N). See `Gateway::execute_panel`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PanelConfig {
    pub id: String,
    pub capability: Capability,
    pub slots: Vec<PanelSlot>,
    /// Distinctness enforced at formation time, before any inference.
    #[serde(default)]
    pub distinct_by: DistinctBy,
    /// When `true`, also enforce `distinct_by` at **runtime** (gh#21): after
    /// fan-out, a successful slot whose family a prior slot already produced is
    /// **dropped** (its result becomes an error) rather than returned, so no two
    /// returned slots share a family even when per-slot fallback converges.
    /// Default `false` — non-strict: keep both and only record the overlap in
    /// `PanelResponse::collisions`. No effect when `distinct_by` is `None`.
    #[serde(default)]
    pub strict: bool,
}

/// One non-fan-out role in a consensus workflow (synthesizer or judge): the
/// chain that runs it plus an optional system prompt shaping the role.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleSpec {
    /// Name of a chain in [`GatewayConfig::chains`] to run this role.
    pub chain: String,
    /// System prompt prepended for this role (e.g. "Merge the proposals…").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
}

/// A consensus workflow: a fan-out debate ([`PanelConfig`]) whose outputs are
/// merged by a `synthesizer` and optionally evaluated by an independent
/// `judge`. See `Gateway::execute_consensus`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsensusConfig {
    pub id: String,
    pub capability: Capability,
    /// The debating members (fan-out), family-distinct via the panel's `distinct_by`.
    pub panel: PanelConfig,
    /// Merges the debaters' outputs into one answer.
    pub synthesizer: RoleSpec,
    /// Optional single final evaluator; must be family-independent of every
    /// debater (enforced before any inference). Mutually exclusive with
    /// `judge_quorum`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge: Option<RoleSpec>,
    /// Optional final evaluator **quorum** (gh#20): a family-distinct panel of
    /// judges that each score the synthesis, for a vote/tally instead of one
    /// judge. Mutually exclusive with `judge`; every quorum member must also be
    /// family-independent of every debater. Per-judge personas come from each
    /// slot's [`PanelSlot::system_prompt`]. `None` ⇒ no quorum.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_quorum: Option<PanelConfig>,
}

// ---------------------------------------------------------------------------
// Subscription/quota constraints (AUTH). Operator-configured, provided at
// gateway init alongside routers/models/chains. Empty ⇒ no enforcement.
// See docs/design/subscription-quota-auth.md.
// ---------------------------------------------------------------------------

/// The unit a [`QuotaLimit`] is counted in. Dollars are integer milli-USD
/// (`cost_usd × 1000`) so quota counters stay integer; the f64 `Cost` USD path
/// is unaffected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeterUnit {
    Requests,
    InputTokens,
    OutputTokens,
    TotalTokens,
    CostUsdMillis,
}

/// Rolling window a [`QuotaLimit`] applies over (start = `now − period`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Window {
    Day,
    Week,
    Month,
}

/// A single "at most `limit` of `unit` per `window`" cap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaLimit {
    pub unit: MeterUnit,
    pub window: Window,
    pub limit: u64,
}

/// The constraints for one subscription tier: limits that apply across all
/// modalities, plus optional per-capability (modality) additions.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TierConstraints {
    #[serde(default)]
    pub quota: Vec<QuotaLimit>,
    #[serde(default)]
    pub per_capability: HashMap<Capability, Vec<QuotaLimit>>,
}

/// Operator-configured constraint catalog. Empty ⇒ nothing is enforced
/// (today's behaviour). A request's `AuthContext.tier` selects a `TierConstraints`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConstraintsConfig {
    /// Per-tier constraint sets, keyed by tier label.
    #[serde(default)]
    pub tiers: HashMap<String, TierConstraints>,
    /// Applied when a request carries no tier, or a tier absent from `tiers`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<TierConstraints>,
    /// Require an `AuthContext` on every call (gh#241 S17): when set,
    /// an anonymous request is refused (`InvalidRequest`) before any
    /// provider call. Defaults off; the flag requires identity, not a
    /// cap — an identified call with no limits still serves.
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_auth: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GatewayConfig {
    #[serde(default)]
    pub routers: HashMap<String, RouterConfig>,
    #[serde(default)]
    pub models: HashMap<String, ModelConfig>,
    #[serde(default)]
    pub chains: HashMap<String, FallbackChainConfig>,
    /// Subscription/quota constraints (AUTH). Default empty ⇒ no enforcement.
    #[serde(default)]
    pub constraints: ConstraintsConfig,
    /// Named fan-out panels, addressable by id via [`crate::types::request::InferenceRequest::panel`]
    /// and `Gateway::execute_panel_addressed`. Default empty (gh#19).
    #[serde(default)]
    pub panels: HashMap<String, PanelConfig>,
    /// Named consensus workflows, addressable by id via
    /// [`crate::types::request::InferenceRequest::consensus`] and
    /// `Gateway::execute_consensus_addressed`. Default empty (gh#19).
    #[serde(default)]
    pub consensus: HashMap<String, ConsensusConfig>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn router_config_debug_redacts_api_key() {
        let cfg = RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: "https://x".into(),
            api_key_env: None,
            api_key: Some("sk-super-secret".into()),
            bearer_token: None,
            enabled: true,
            timeout_ms: None,
            headers: HashMap::new(),
        };
        let dbg = format!("{cfg:?}");
        assert!(
            !dbg.contains("sk-super-secret"),
            "api_key must not leak in Debug: {dbg}"
        );
        assert!(
            dbg.contains("***"),
            "Debug should mark the key as set: {dbg}"
        );
    }

    #[test]
    fn router_config_plane_defaults_to_cloud_and_parses_local() {
        // gh#237: configs authored before the field parse unchanged (Cloud);
        // an on-device router declares itself Local (snake_case wire form).
        let absent: RouterConfig = serde_json::from_str(r#"{"url":"https://x"}"#).unwrap();
        assert_eq!(absent.plane, Plane::Cloud);
        let local: RouterConfig =
            serde_json::from_str(r#"{"url":"https://x","plane":"local"}"#).unwrap();
        assert_eq!(local.plane, Plane::Local);
    }

    #[test]
    fn router_config_serde_roundtrip() {
        let config = RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: "https://api.openai.com/v1".to_string(),
            api_key_env: Some("OPENAI_API_KEY".to_string()),
            api_key: None,
            bearer_token: None,
            enabled: true,
            timeout_ms: Some(30000),
            headers: HashMap::from([("X-Custom".to_string(), "value".to_string())]),
        };

        let json = serde_json::to_string(&config).unwrap();
        // gh#201: `None` serializes absent, so a config without the field is
        // byte-identical before and after deserialization.
        assert!(
            !json.contains("\"adapter\":"),
            "a None adapter must be omitted: {json}"
        );
        let deserialized: RouterConfig = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.url, "https://api.openai.com/v1");
        assert_eq!(deserialized.api_key_env, Some("OPENAI_API_KEY".to_string()));
        assert!(deserialized.enabled);
        assert_eq!(deserialized.timeout_ms, Some(30000));
        assert_eq!(deserialized.headers.get("X-Custom").unwrap(), "value");
        assert!(deserialized.adapter.is_none());
    }

    #[test]
    fn router_config_adapter_kind_roundtrips() {
        // gh#201: an explicit adapter kind — the second-router-per-kind case —
        // serializes and deserializes faithfully.
        let config = RouterConfig {
            adapter: Some("openai".to_string()),
            plane: Default::default(),
            url: "https://api.groq.com/openai/v1".to_string(),
            api_key_env: None,
            api_key: None,
            bearer_token: None,
            enabled: true,
            timeout_ms: None,
            headers: HashMap::new(),
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"adapter\":\"openai\""), "{json}");
        let deserialized: RouterConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.adapter, Some("openai".to_string()));

        // And in a config file: an absent key deserializes to None (the
        // facade then treats the router id as the kind).
        let legacy: RouterConfig =
            serde_json::from_str(r#"{"url": "https://api.example.com"}"#).unwrap();
        assert!(legacy.adapter.is_none());
    }

    #[test]
    fn router_config_defaults() {
        let json = r#"{"url": "https://api.example.com"}"#;
        let config: RouterConfig = serde_json::from_str(json).unwrap();

        assert_eq!(config.url, "https://api.example.com");
        assert!(config.enabled);
        assert!(config.api_key_env.is_none());
        assert!(config.api_key.is_none());
        assert!(config.timeout_ms.is_none());
        assert!(config.headers.is_empty());
    }

    #[test]
    fn model_config_catalog_defaults_absent_and_roundtrips() {
        let json = r#"{"id":"m","provider":"p","capabilities":["text_chat"],"context_window":8000,"max_output_tokens":1000}"#;
        let m: ModelConfig = serde_json::from_str(json).unwrap();
        assert!(m.catalog.is_none()); // backward-compatible: existing configs deserialize unchanged
        let meta = CatalogMeta {
            free: Some(FreeTier {
                free_type: FreeType::RecurringDaily,
                monthly_tokens: Some(60_000_000),
                credit_tokens: None,
                pool_key: Some("gemini-flash".into()),
                tos: TosVerdict::Ok,
                trains_on_prompts: true,
            }),
            auth_type: Some(AuthType::ApiKey),
            cost_band: None,
            locality: Some(Locality::Cloud),
            tags: vec![],
        };
        let m2 = ModelConfig {
            catalog: Some(meta),
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
            ..m.clone()
        };
        let s = serde_json::to_string(&m2).unwrap();
        let back: ModelConfig = serde_json::from_str(&s).unwrap();
        let f = back.catalog.as_ref().unwrap().free.as_ref().unwrap();
        assert_eq!(f.pool_key.as_deref(), Some("gemini-flash"));
        assert!(matches!(f.free_type, FreeType::RecurringDaily));
        assert_eq!(
            back.catalog.as_ref().unwrap().auth_type,
            Some(AuthType::ApiKey)
        );
    }

    #[test]
    fn catalog_meta_tags_default_absent_and_roundtrip() {
        // Backward-compatible: a CatalogMeta JSON without `tags` deserializes to
        // an empty tag list (absent ⇒ []), so existing catalogs keep working.
        let meta: CatalogMeta = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(meta.tags, Vec::<String>::new());

        // A JSON carrying tags roundtrips faithfully.
        let meta: CatalogMeta = serde_json::from_str(r#"{"tags":["reasoning"]}"#).unwrap();
        assert_eq!(meta.tags, vec!["reasoning".to_string()]);
        let s = serde_json::to_string(&meta).unwrap();
        let back: CatalogMeta = serde_json::from_str(&s).unwrap();
        assert_eq!(back.tags, vec!["reasoning".to_string()]);
    }

    #[test]
    fn model_config_serde_roundtrip() {
        let config = ModelConfig {
            id: "claude-sonnet".to_string(),
            api_model_id: Some("claude-3-5-sonnet-20241022".to_string()),
            provider: "anthropic".to_string(),
            family: Some("claude".to_string()),
            capabilities: vec![Capability::TextChat, Capability::TextEmbed],
            context_window: 200000,
            max_output_tokens: 8192,
            pricing: Some(ModelPricing {
                input_per_1k: 0.003,
                output_per_1k: 0.015,
                per_request: None,
                cached_input_per_1k: None,
                cache_write_per_1k: None,
            }),
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        };

        let json = serde_json::to_string(&config).unwrap();
        let deserialized: ModelConfig = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.id, "claude-sonnet");
        assert_eq!(deserialized.capabilities.len(), 2);
        assert_eq!(deserialized.capabilities[0], Capability::TextChat);
        assert_eq!(deserialized.capabilities[1], Capability::TextEmbed);
        assert!(deserialized.pricing.is_some());
    }

    #[test]
    fn fallback_chain_serde_roundtrip() {
        let chain = FallbackChainConfig {
            id: "chat-primary".to_string(),
            capability: Capability::TextChat,
            models: vec![
                ChainEntry {
                    model: "claude-sonnet".to_string(),
                    router: Some("anthropic".to_string()),
                    api_model_id: None,
                    priority: 1,
                    plane: Default::default(),
                },
                ChainEntry {
                    model: "gpt-4o".to_string(),
                    router: Some("openai".to_string()),
                    api_model_id: None,
                    priority: 2,
                    plane: Default::default(),
                },
            ],
            fallback_triggers: vec![FallbackTrigger::RateLimit, FallbackTrigger::Timeout],
        };

        let json = serde_json::to_string(&chain).unwrap();
        let deserialized: FallbackChainConfig = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.id, "chat-primary");
        assert_eq!(deserialized.models.len(), 2);
        assert_eq!(deserialized.models[0].priority, 1);
        assert_eq!(deserialized.fallback_triggers.len(), 2);
    }

    #[test]
    fn fallback_trigger_snake_case_serde() {
        let trigger = FallbackTrigger::RateLimit;
        let json = serde_json::to_string(&trigger).unwrap();
        assert_eq!(json, r#""rate_limit""#);

        let deserialized: FallbackTrigger = serde_json::from_str(r#""rate_limit""#).unwrap();
        assert_eq!(deserialized, FallbackTrigger::RateLimit);
    }

    #[test]
    fn gateway_config_default_is_empty() {
        let config = GatewayConfig::default();
        assert!(config.routers.is_empty());
        assert!(config.models.is_empty());
        assert!(config.chains.is_empty());
    }

    #[test]
    fn router_config_api_key_field_serializes() {
        let config = RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: "https://api.example.com".to_string(),
            api_key_env: None,
            api_key: Some("sk-literal".to_string()),
            bearer_token: None,
            enabled: true,
            timeout_ms: None,
            headers: HashMap::new(),
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"api_key\":\"sk-literal\""));

        let parsed: RouterConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.api_key.as_deref(), Some("sk-literal"));
    }

    #[test]
    fn router_config_omits_api_key_when_none() {
        let config = RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: "https://api.example.com".to_string(),
            api_key_env: Some("X_KEY".to_string()),
            api_key: None,
            bearer_token: None,
            enabled: true,
            timeout_ms: None,
            headers: HashMap::new(),
        };
        let json = serde_json::to_string(&config).unwrap();
        // "api_key_env" would contain "api_key" as a substring, so check the
        // exact JSON key form instead.
        assert!(!json.contains("\"api_key\":"));
    }

    #[test]
    fn constraints_default_when_absent() {
        // A config without a `constraints` key deserializes to an empty catalog
        // (⇒ no enforcement), so existing configs keep working unchanged.
        let json = r#"{"routers":{},"models":{},"chains":{}}"#;
        let cfg: GatewayConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.constraints.tiers.is_empty());
        assert!(cfg.constraints.default.is_none());
    }

    #[test]
    fn panels_and_consensus_default_when_absent() {
        // A config without `panels`/`consensus` keys deserializes to empty maps,
        // so existing configs keep working unchanged (gh#19).
        let json = r#"{"routers":{},"models":{},"chains":{}}"#;
        let cfg: GatewayConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.panels.is_empty());
        assert!(cfg.consensus.is_empty());
    }

    #[test]
    fn panels_and_consensus_roundtrip() {
        let mut cfg = GatewayConfig::default();
        cfg.panels.insert(
            "board".to_string(),
            PanelConfig {
                id: "board".to_string(),
                capability: Capability::TextChat,
                slots: vec![
                    PanelSlot {
                        chain: "a".to_string(),
                        label: Some("proposer".to_string()),
                        system_prompt: Some("argue for".to_string()),
                    },
                    PanelSlot {
                        chain: "b".to_string(),
                        label: None,
                        system_prompt: None,
                    },
                ],
                distinct_by: DistinctBy::Family,
                strict: false,
            },
        );
        cfg.consensus.insert(
            "debate".to_string(),
            ConsensusConfig {
                id: "debate".to_string(),
                capability: Capability::TextChat,
                panel: PanelConfig {
                    id: "debate-panel".to_string(),
                    capability: Capability::TextChat,
                    slots: vec![PanelSlot {
                        chain: "a".to_string(),
                        label: None,
                        system_prompt: None,
                    }],
                    distinct_by: DistinctBy::Family,
                    strict: false,
                },
                synthesizer: RoleSpec {
                    chain: "s".to_string(),
                    system_prompt: Some("merge".to_string()),
                },
                judge: Some(RoleSpec {
                    chain: "j".to_string(),
                    system_prompt: None,
                }),
                judge_quorum: None,
            },
        );

        let json = serde_json::to_string(&cfg).unwrap();
        let back: GatewayConfig = serde_json::from_str(&json).unwrap();

        let board = back.panels.get("board").expect("board panel");
        assert_eq!(board.slots.len(), 2);
        assert_eq!(board.distinct_by, DistinctBy::Family);
        assert_eq!(board.slots[0].system_prompt.as_deref(), Some("argue for"));

        let debate = back.consensus.get("debate").expect("debate consensus");
        assert_eq!(debate.panel.slots.len(), 1);
        assert_eq!(debate.synthesizer.system_prompt.as_deref(), Some("merge"));
        assert!(debate.judge.is_some());
    }

    #[test]
    fn constraints_config_roundtrip_with_per_capability() {
        let mut tiers = HashMap::new();
        tiers.insert(
            "pro".to_string(),
            TierConstraints {
                quota: vec![
                    QuotaLimit {
                        unit: MeterUnit::Requests,
                        window: Window::Day,
                        limit: 1000,
                    },
                    QuotaLimit {
                        unit: MeterUnit::TotalTokens,
                        window: Window::Week,
                        limit: 1_000_000,
                    },
                ],
                per_capability: HashMap::from([(
                    Capability::ImageGenerate,
                    vec![QuotaLimit {
                        unit: MeterUnit::Requests,
                        window: Window::Day,
                        limit: 50,
                    }],
                )]),
            },
        );
        let cfg = GatewayConfig {
            constraints: ConstraintsConfig {
                tiers,
                default: None,
                require_auth: false,
            },
            ..Default::default()
        };

        let json = serde_json::to_string(&cfg).unwrap();
        // Enum units/windows and the Capability map key serialize snake_case.
        assert!(json.contains("\"requests\"") && json.contains("\"day\""));
        assert!(json.contains("image_generate"));

        let back: GatewayConfig = serde_json::from_str(&json).unwrap();
        let pro = back.constraints.tiers.get("pro").expect("pro tier");
        assert_eq!(pro.quota.len(), 2);
        assert_eq!(pro.quota[0].unit, MeterUnit::Requests);
        assert_eq!(pro.quota[1].window, Window::Week);
        assert_eq!(pro.per_capability[&Capability::ImageGenerate][0].limit, 50);
    }

    fn pricing(input: f64, output: f64, per_request: Option<f64>) -> ModelPricing {
        ModelPricing {
            input_per_1k: input,
            output_per_1k: output,
            per_request,
            cached_input_per_1k: None,
            cache_write_per_1k: None,
        }
    }

    #[test]
    fn pricing_validate_rejects_negative_and_non_finite_but_accepts_zero() {
        let ok = |p: ModelPricing| assert!(p.validate().is_ok(), "{p:?} must be valid");
        let bad = |p: ModelPricing, needle: &str| {
            let e = p.validate().expect_err("must be rejected");
            assert!(
                e.contains(needle),
                "the error must name the offending field and value; got {e:?}"
            );
        };

        // Zero is an EXPLICIT price, distinct from `pricing: None`, and SP-ROUTE-1
        // Task 8 pinned that the two tie under `sort: price`. Rejecting it would
        // break shipped, tested behaviour.
        ok(pricing(0.0, 0.0, None));
        ok(pricing(0.0008, 0.004, Some(0.0)));
        // Deliberately accepted — see the spec. Any magnitude threshold is invented,
        // and a prohibitive price is a legitimate way to park a model last.
        ok(pricing(1e300, 1e300, Some(1e300)));

        bad(pricing(-0.001, 0.004, None), "input_per_1k");
        bad(pricing(0.001, -0.004, None), "output_per_1k");
        bad(pricing(0.001, 0.004, Some(-1.0)), "per_request");
        bad(pricing(f64::NAN, 0.004, None), "input_per_1k");
        bad(pricing(0.001, f64::INFINITY, None), "output_per_1k");
        bad(
            pricing(0.001, 0.004, Some(f64::NEG_INFINITY)),
            "per_request",
        );
    }

    #[test]
    fn a_negative_price_fails_to_deserialize_and_the_error_names_the_field() {
        let err = serde_json::from_str::<ModelPricing>(
            r#"{"input_per_1k": -0.001, "output_per_1k": 0.004}"#,
        )
        .expect_err("a negative price must not load");
        let msg = err.to_string();
        assert!(msg.contains("input_per_1k"), "must name the field: {msg}");
        assert!(msg.contains("-0.001"), "must name the value: {msg}");
    }

    /// An explicit zero and a large finite price both still load. These are the two
    /// non-rejections the spec makes deliberately; pinning them stops either
    /// drifting into a silent threshold.
    #[test]
    fn an_explicit_zero_and_a_large_finite_price_still_deserialize() {
        let zero: ModelPricing =
            serde_json::from_str(r#"{"input_per_1k": 0.0, "output_per_1k": 0.0}"#).unwrap();
        assert_eq!(zero.input_per_1k, 0.0);

        let big: ModelPricing =
            serde_json::from_str(r#"{"input_per_1k": 1e300, "output_per_1k": 1e300}"#).unwrap();
        assert_eq!(big.input_per_1k, 1e300);
    }

    /// `serde_json` already refuses a literal `NaN` and an out-of-range `1e400`.
    /// Pinned so a future format change (or a hand-rolled visitor) cannot quietly
    /// start accepting them.
    #[test]
    fn a_non_finite_literal_is_refused_by_the_format_itself() {
        assert!(
            serde_json::from_str::<ModelPricing>(
                r#"{"input_per_1k": NaN, "output_per_1k": 0.004}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<ModelPricing>(
                r#"{"input_per_1k": 1e400, "output_per_1k": 0.004}"#
            )
            .is_err()
        );
    }

    /// A format that CAN express a non-finite value must still be rejected by our
    /// rule rather than relying on the format.
    ///
    /// This does NOT round-trip through `Deserialize` — `serde_json` cannot
    /// represent an infinity (see `a_non_finite_literal_is_refused_by_the_format_itself`
    /// for what it does with a literal that reads as one), and no other
    /// serde-format dev-dependency exists in this workspace that carries
    /// `f64::INFINITY` faithfully through a round trip, so adding one is out of
    /// scope for this slice (no new dependencies). This instead pins the rule
    /// the `TryFrom` seam delegates to directly, so the seam's correctness rests
    /// on `pricing_validate_rejects_negative_and_non_finite_but_accepts_zero`
    /// plus the `try_from`-deletion mutation check, not on this test alone.
    #[test]
    fn a_non_finite_value_is_rejected_by_our_own_rule() {
        let bad = ModelPricing {
            input_per_1k: f64::INFINITY,
            output_per_1k: 0.004,
            per_request: None,
            cached_input_per_1k: None,
            cache_write_per_1k: None,
        };
        assert!(
            bad.validate().is_err(),
            "the rule, not the format, must reject an infinity"
        );
    }

    #[test]
    fn pricing_is_flat_only_when_every_token_rate_is_zero() {
        assert!(pricing(0.0, 0.0, Some(0.04)).is_flat());
        assert!(
            pricing(0.0, 0.0, None).is_flat(),
            "an explicit zero is a flat fee of nothing"
        );
        assert!(!pricing(0.0008, 0.0, Some(0.04)).is_flat());
        assert!(!pricing(0.0, 0.004, None).is_flat());

        let cached = |rate: f64| ModelPricing {
            cached_input_per_1k: Some(rate),
            cache_write_per_1k: None,
            ..pricing(0.0, 0.0, Some(0.04))
        };
        assert!(
            !cached(0.0001).is_flat(),
            "a cached-read rate is a token rate"
        );
        assert!(cached(0.0).is_flat());
    }

    /// Serialization is UNCHANGED — a valid pricing round-trips byte-identically.
    #[test]
    fn a_valid_pricing_round_trips_unchanged() {
        let p = ModelPricing {
            input_per_1k: 0.0008,
            output_per_1k: 0.004,
            per_request: Some(0.01),
            cached_input_per_1k: None,
            cache_write_per_1k: None,
        };
        let json = serde_json::to_string(&p).unwrap();
        let back: ModelPricing = serde_json::from_str(&json).unwrap();
        assert_eq!(back.input_per_1k, p.input_per_1k);
        assert_eq!(back.output_per_1k, p.output_per_1k);
        assert_eq!(back.per_request, p.per_request);
    }

    #[test]
    fn require_auth_defaults_off_and_old_configs_load() {
        // gh#241 S17: an old payload without the field loads as off.
        let old: ConstraintsConfig =
            serde_json::from_str(r#"{"tiers":{},"default":null}"#).unwrap();
        assert!(!old.require_auth);
        let absent: ConstraintsConfig = serde_json::from_str(r#"{"tiers":{}}"#).unwrap();
        assert!(!absent.require_auth);
        let on: ConstraintsConfig =
            serde_json::from_str(r#"{"tiers":{},"require_auth":true}"#).unwrap();
        assert!(on.require_auth);
        // Off serialises by omission (byte-identical legacy shape).
        let json = serde_json::to_string(&old).unwrap();
        assert!(!json.contains("require_auth"), "{json}");
    }

    #[test]
    fn a_cache_write_rate_round_trips_and_is_validated() {
        let mut p = pricing(0.010, 0.030, Some(0.0));
        p.cache_write_per_1k = Some(0.0125);
        let back: ModelPricing = serde_json::to_value(&p)
            .and_then(serde_json::from_value)
            .expect("cache-write rate round-trips");
        assert_eq!(back.cache_write_per_1k, Some(0.0125));
        assert!(back.validate().is_ok());

        p.cache_write_per_1k = Some(-0.001);
        let err = p
            .validate()
            .expect_err("negative cache-write rate rejected");
        assert!(err.to_string().contains("cache_write_per_1k"), "{err}");

        p.cache_write_per_1k = Some(f64::NAN);
        let err = p.validate().expect_err("NaN cache-write rate rejected");
        assert!(err.to_string().contains("cache_write_per_1k"), "{err}");
    }

    #[test]
    fn an_old_pricing_without_it_still_loads() {
        let json = r#"{
            "input_per_1k": 0.010,
            "output_per_1k": 0.030,
            "per_request": 0.0,
            "currency": "USD"
        }"#;
        let p: ModelPricing = serde_json::from_str(json).expect("old pricing JSON loads");
        assert_eq!(p.cache_write_per_1k, None);
    }
}
