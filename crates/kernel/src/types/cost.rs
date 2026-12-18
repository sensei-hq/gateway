use serde::{Deserialize, Serialize};

use super::config::ModelPricing;

/// Token counts reported by a provider for one call (gh#203).
///
/// `input_tokens` / `output_tokens` / `total_tokens` keep their
/// historical semantics. The three breakdown fields are subsets of
/// those totals where the provider reports them, and `0` where it does
/// not — never fabricated:
///
/// - `cached_read_tokens` — input served from the provider's prompt
///   cache/prefix cache. **Included in** `input_tokens` on every
///   adapter (adapters normalise: Anthropic reports cache reads
///   separately, so the adapter adds them in). Priced at
///   `cached_input_per_1k` when configured, else at the full input
///   rate (see [`Cost::from_usage_with_cached`]).
/// - `cache_write_tokens` — input written into the prompt cache
///   (Anthropic `cache_creation_input_tokens`). Sits **outside**
///   `input_tokens` but is billed work (#241 S3c): priced at the input
///   rate (or `cache_write_per_1k` when configured, S3d).
/// - `reasoning_tokens` — thinking/reasoning tokens (OpenAI
///   `completion_tokens_details.reasoning_tokens`, Gemini
///   `thoughtsTokenCount`). A subset of `output_tokens` where the
///   provider counts it there (OpenAI); on Gemini it is counted outside
///   `candidatesTokenCount`, so the adapter adds it into `output_tokens`
///   (#241 S3a). Either way it is billed at the output rate.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub total_tokens: u32,
    /// Input tokens served from the prompt cache (subset of `input_tokens`).
    #[serde(default)]
    pub cached_read_tokens: u32,
    /// Input tokens written into the prompt cache (NOT part of `input_tokens`).
    #[serde(default)]
    pub cache_write_tokens: u32,
    /// Reasoning/thinking tokens, where the provider reports them.
    #[serde(default)]
    pub reasoning_tokens: u32,
}

/// Nano-dollars in a dollar: the grain below which a float difference is
/// representation noise, not money.
const NANOS_PER_USD: f64 = 1e9;

/// Micro-dollars in a dollar: the unit dollar caps are charged in.
const MICROS_PER_USD: f64 = 1e6;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cost {
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub total_tokens: u32,
    pub input_cost: f64,
    pub output_cost: f64,
    pub total_cost: f64,
    pub currency: String,
}

impl Cost {
    pub fn zero() -> Self {
        Self {
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            input_cost: 0.0,
            output_cost: 0.0,
            total_cost: 0.0,
            currency: "USD".to_string(),
        }
    }

    pub fn from_usage(usage: &TokenUsage, input_per_1k: f64, output_per_1k: f64) -> Self {
        Self::from_usage_with_fee(usage, input_per_1k, output_per_1k, 0.0)
    }

    /// `from_usage` plus the model's flat per-request fee (gh#107):
    /// `total_cost = input_cost + output_cost + per_request_fee`.
    pub fn from_usage_with_fee(
        usage: &TokenUsage,
        input_per_1k: f64,
        output_per_1k: f64,
        per_request_fee: f64,
    ) -> Self {
        Self::from_usage_with_fee_and_cached(
            usage,
            input_per_1k,
            output_per_1k,
            None,
            None,
            per_request_fee,
        )
    }

    /// `from_usage` pricing cached reads at `cached_per_1k` (gh#203):
    /// `input_cost = (input − cached_read) × input + cached_read × cached`,
    /// clamped so a provider count that overshoots `input_tokens` can
    /// never bill negative fresh input. `None` bills cached reads at
    /// the full input rate (the pre-#203 formula).
    /// Cache writes are billed at the input rate here (#241 S3c — the
    /// provider charged for writing them); [`Cost::from_pricing`] bills
    /// them at `cache_write_per_1k` when configured (#241 S3d). Reasoning
    /// rides inside `output_tokens` at the output rate.
    pub fn from_usage_with_cached(
        usage: &TokenUsage,
        input_per_1k: f64,
        output_per_1k: f64,
        cached_per_1k: Option<f64>,
    ) -> Self {
        Self::from_usage_with_fee_and_cached(
            usage,
            input_per_1k,
            output_per_1k,
            cached_per_1k,
            None,
            0.0,
        )
    }

    /// `from_usage_with_cached` plus the model's flat per-request fee.
    pub fn from_usage_with_fee_and_cached(
        usage: &TokenUsage,
        input_per_1k: f64,
        output_per_1k: f64,
        cached_per_1k: Option<f64>,
        cache_write_per_1k: Option<f64>,
        per_request_fee: f64,
    ) -> Self {
        let fresh_input = usage.input_tokens.saturating_sub(usage.cached_read_tokens);
        let cached_rate = cached_per_1k.unwrap_or(input_per_1k);
        let write_rate = cache_write_per_1k.unwrap_or(input_per_1k);
        let input_cost = (fresh_input as f64 / 1000.0) * input_per_1k
            + (usage.cached_read_tokens as f64 / 1000.0) * cached_rate
            + (usage.cache_write_tokens as f64 / 1000.0) * write_rate;
        let output_cost = (usage.output_tokens as f64 / 1000.0) * output_per_1k;
        Self {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            total_tokens: usage.total_tokens,
            input_cost,
            output_cost,
            total_cost: input_cost + output_cost + per_request_fee,
            currency: "USD".to_string(),
        }
    }

    /// A cost that is the flat fee alone (zero tokens). `Cost::flat(0.0)`
    /// equals [`Cost::zero`].
    pub fn flat(request_fee: f64) -> Self {
        Self {
            total_cost: request_fee,
            ..Self::zero()
        }
    }

    /// The flat per-request part: `total_cost - input_cost - output_cost`,
    /// rounded to the nano-dollar so float noise reads as `0.0`, never
    /// negative.
    pub fn request_fee(&self) -> f64 {
        let left = self.total_cost - self.input_cost - self.output_cost;
        let fee = (left * NANOS_PER_USD).round() / NANOS_PER_USD;
        if fee > 0.0 { fee } else { 0.0 }
    }

    /// The one costing formula: usage priced by an operator's
    /// [`ModelPricing`]. Equal to [`Cost::from_usage_with_fee_and_cached`]
    /// fed the pricing's fields: `input_cost` covers fresh input, cached
    /// reads (at `cached_input_per_1k`, else the input rate) and cache
    /// writes (at `cache_write_per_1k`, else the input rate),
    /// `output_cost` covers `output_tokens`, and `per_request` (else `0.0`)
    /// is the fee.
    pub fn from_pricing(usage: &TokenUsage, pricing: &ModelPricing) -> Self {
        Self::from_usage_with_fee_and_cached(
            usage,
            pricing.input_per_1k,
            pricing.output_per_1k,
            pricing.cached_input_per_1k,
            pricing.cache_write_per_1k,
            pricing.per_request.unwrap_or(0.0),
        )
    }
}

/// How far a call's reported cost can be trusted, and what a cap was charged
/// for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostBasis {
    /// Computed from operator pricing and the usage the provider reported, or
    /// a flat fee. As exact as the reported usage. `cost` is `Some`.
    Priced,
    /// The model has no pricing configured. Cost is unknown and is never
    /// reported as zero.
    Unpriced,
    /// Token-priced model, call served, adapter reported no usage. Cost is
    /// unknown; caps are charged the serving candidate's presumption.
    Unmetered,
    /// The attempt failed after dispatch and whether the provider billed is
    /// unknowable (a timeout, a fault after a stream started, an abandoned
    /// call). Caps are charged the candidate's presumption. `cost`, when
    /// present, prices the usage that was reported before the failure and is
    /// a lower bound.
    Presumed,
    /// The attempt failed before any generation could be billed, and reported
    /// no usage. Nothing is charged and no cost is reported.
    Unbilled,
}

/// One call's itemized attribution: the response-side projection of its
/// ledger row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attribution {
    /// The id of the ledger row recorded for this call. Generated once per
    /// call, whether or not a store is attached. Use it as the idempotency
    /// key for a debit.
    pub call_id: uuid::Uuid,
    /// The router that served the call: the configured endpoint that was
    /// called and that bills. It is the chain entry's router when the entry
    /// overrides the model's default, the same value an attempt and the
    /// ledger row record as their adapter.
    pub router: String,
    /// Config model id.
    pub model: String,
    /// The model id that was dispatched to the provider.
    pub api_model_id: String,
    /// `None` means the adapter reported none. It is never fabricated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    /// `None` when the cost is unknown or nothing was billed; see
    /// [`CostBasis`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    pub cost_basis: CostBasis,
    /// The selection-time estimate in USD ([`CostEstimate::estimated`]).
    /// `None` for an unpriced model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_estimated: Option<f64>,
    /// What this call charged against dollar caps, in micro-USD, rounded up.
    /// Includes earlier attempts of the same call that were charged.
    /// Computed once by the engine, which writes the same figure on the
    /// call's ledger row.
    pub charged_usd_micros: u64,
    /// Whose credential served the call (gh#240, absorbed here per
    /// the sequencing resolutions): the consumer's wallet can choose
    /// not to debit a call served on the caller's own key. `None`
    /// when the attempt was refused before credential resolution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_source: Option<super::credential::CredentialSource>,
}

/// Round a micro-dollar figure up to an integer, ignoring float noise below
/// a nano-dollar: `((micro * 1000.0).round() / 1000.0).ceil()`.
///
/// A plain `ceil` charges one phantom micro-dollar on a call priced at
/// exactly 21 000, because its `f64` total comes back as
/// `21000.000000000004`. Rounding to the nano-dollar first removes that
/// noise and still charges any real fraction as a whole micro-dollar.
///
/// NaN, infinity and negative input return `u64::MAX`: a figure that cannot
/// be trusted never reads as free. Sum charged micros with `saturating_add`.
pub fn ceil_micros(micro_usd: f64) -> u64 {
    if !micro_usd.is_finite() || micro_usd < 0.0 {
        return u64::MAX;
    }
    // `as` saturates, so a finite figure past the integer range pins at
    // `u64::MAX` too.
    ((micro_usd * 1000.0).round() / 1000.0).ceil() as u64
}

/// [`ceil_micros`] of a figure in dollars: `ceil_micros(usd * 1e6)`.
pub fn usd_to_micros_ceil(usd: f64) -> u64 {
    ceil_micros(usd * MICROS_PER_USD)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CostEstimate {
    pub estimated: f64,
    pub minimum: f64,
    pub maximum: f64,
    pub currency: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Budget {
    pub daily_limit: f64,
    pub monthly_limit: f64,
    pub alert_threshold: f32,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            daily_limit: 5.0,
            monthly_limit: 50.0,
            alert_threshold: 0.8,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_zero() {
        let cost = Cost::zero();
        assert_eq!(cost.total_cost, 0.0);
        assert_eq!(cost.currency, "USD");
        assert_eq!(cost.input_tokens, 0);
        assert_eq!(cost.output_tokens, 0);
        assert_eq!(cost.total_tokens, 0);
    }

    #[test]
    fn cost_from_usage() {
        let usage = TokenUsage {
            input_tokens: 1000,
            output_tokens: 500,
            total_tokens: 1500,
            cached_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
        };
        // Haiku pricing
        let cost = Cost::from_usage(&usage, 0.0008, 0.004);

        assert_eq!(cost.input_tokens, 1000);
        assert_eq!(cost.output_tokens, 500);
        assert_eq!(cost.total_tokens, 1500);
        assert!((cost.input_cost - 0.0008).abs() < f64::EPSILON);
        assert!((cost.output_cost - 0.002).abs() < f64::EPSILON);
        assert!((cost.total_cost - 0.0028).abs() < f64::EPSILON);
        assert_eq!(cost.currency, "USD");
    }

    #[test]
    fn cost_from_usage_zero_tokens() {
        let usage = TokenUsage::default();
        let cost = Cost::from_usage(&usage, 0.003, 0.015);

        assert_eq!(cost.input_tokens, 0);
        assert_eq!(cost.output_tokens, 0);
        assert_eq!(cost.total_tokens, 0);
        assert_eq!(cost.input_cost, 0.0);
        assert_eq!(cost.output_cost, 0.0);
        assert_eq!(cost.total_cost, 0.0);
    }

    #[test]
    fn cost_from_usage_with_cached_rate() {
        // input_tokens INCLUDES the cached-read count; the cached portion
        // is billed at the cached rate, the rest at the full input rate.
        let usage = TokenUsage {
            input_tokens: 1000,
            output_tokens: 500,
            total_tokens: 1500,
            cached_read_tokens: 800,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
        };
        let cost = Cost::from_usage_with_cached(&usage, 0.010, 0.030, Some(0.001));

        let expected_input = (200.0 / 1000.0) * 0.010 + (800.0 / 1000.0) * 0.001;
        let expected_output = (500.0 / 1000.0) * 0.030;
        assert!((cost.input_cost - expected_input).abs() < 1e-12);
        assert!((cost.output_cost - expected_output).abs() < 1e-12);
        assert!((cost.total_cost - expected_input - expected_output).abs() < 1e-12);
    }

    #[test]
    fn cost_cached_falls_back_to_input_rate_without_cached_price() {
        // With no cached rate configured, cached reads bill at the full
        // input rate — byte-identical to the pre-#203 formula.
        let usage = TokenUsage {
            input_tokens: 1000,
            output_tokens: 500,
            total_tokens: 1500,
            cached_read_tokens: 800,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
        };
        let cost = Cost::from_usage_with_cached(&usage, 0.010, 0.030, None);
        assert!((cost.input_cost - 0.010).abs() < 1e-12);
        assert!((cost.total_cost - 0.025).abs() < 1e-12);
    }

    #[test]
    fn cache_writes_use_their_own_rate_when_configured() {
        use crate::types::config::ModelPricing;
        let mut pricing = ModelPricing {
            input_per_1k: 0.010,
            output_per_1k: 0.030,
            per_request: Some(0.0),
            cached_input_per_1k: Some(0.001),
            cache_write_per_1k: Some(0.002),
        };
        let usage = TokenUsage {
            cache_write_tokens: 5000,
            ..TokenUsage::default()
        };
        let cost = Cost::from_pricing(&usage, &pricing);
        assert!(
            (cost.total_cost - 0.010).abs() < 1e-9,
            "5k writes at $0.002/1k = $0.010, got input {} total {}",
            cost.input_cost,
            cost.total_cost
        );
        assert!((cost.input_cost - 0.010).abs() < 1e-9);

        // Validation still guards the rate the formula trusts.
        pricing.cache_write_per_1k = Some(-1.0);
        assert!(pricing.validate().is_err());
    }

    #[test]
    fn cache_writes_are_billed_at_the_input_rate() {
        // #241 S3c: cache writes sit outside input_tokens but are billed
        // work — the provider charged for writing them — so the shared
        // formula prices them at the input rate.
        let usage = TokenUsage {
            input_tokens: 1000,
            output_tokens: 500,
            total_tokens: 1500,
            cached_read_tokens: 100,
            cache_write_tokens: 900,
            reasoning_tokens: 0,
        };
        let cost = Cost::from_usage_with_cached(&usage, 0.010, 0.030, Some(0.001));
        let expected_input =
            (900.0 / 1000.0) * 0.010 + (100.0 / 1000.0) * 0.001 + (900.0 / 1000.0) * 0.010;
        assert!(
            (cost.input_cost - expected_input).abs() < 1e-12,
            "fresh input + cached reads + cache writes at the input rate: {} vs {expected_input}",
            cost.input_cost
        );
    }

    #[test]
    fn cost_cache_write_tokens_are_billed_at_the_input_rate() {
        // #241 S3c supersedes the pre-#203 billing: cache writes sit
        // outside input_tokens but are billed at the input rate.
        let usage = TokenUsage {
            input_tokens: 1000,
            output_tokens: 500,
            total_tokens: 1500,
            cached_read_tokens: 100,
            cache_write_tokens: 900,
            reasoning_tokens: 0,
        };
        let cost = Cost::from_usage_with_cached(&usage, 0.010, 0.030, Some(0.001));
        let expected_input =
            (900.0 / 1000.0) * 0.010 + (100.0 / 1000.0) * 0.001 + (900.0 / 1000.0) * 0.010;
        assert!((cost.input_cost - expected_input).abs() < 1e-12);
    }

    #[test]
    fn cost_from_usage_ignores_breakdown_fields() {
        // The pre-existing entry points bill input at the full rate
        // regardless of breakdown counts (delegating with no cached rate).
        let usage = TokenUsage {
            input_tokens: 1000,
            output_tokens: 500,
            total_tokens: 1500,
            cached_read_tokens: 800,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
        };
        let cost = Cost::from_usage(&usage, 0.010, 0.030);
        assert!((cost.input_cost - 0.010).abs() < 1e-12);
    }

    #[test]
    fn a_flat_cost_is_the_fee_alone() {
        let cost = Cost::flat(0.04);
        assert_eq!(cost.input_tokens, 0);
        assert_eq!(cost.output_tokens, 0);
        assert_eq!(cost.total_tokens, 0);
        assert_eq!(cost.input_cost, 0.0);
        assert_eq!(cost.output_cost, 0.0);
        assert_eq!(cost.total_cost, 0.04);
        assert_eq!(cost.currency, "USD");

        assert_eq!(
            serde_json::to_value(Cost::flat(0.0)).unwrap(),
            serde_json::to_value(Cost::zero()).unwrap()
        );
    }

    #[test]
    fn the_request_fee_is_what_is_left_after_tokens_and_ignores_float_noise() {
        let usage = TokenUsage {
            input_tokens: 1000,
            output_tokens: 500,
            total_tokens: 1500,
            ..Default::default()
        };
        let with_fee = Cost::from_usage_with_fee(&usage, 0.0008, 0.004, 0.04);
        assert_eq!(with_fee.request_fee(), 0.04);
        assert_eq!(Cost::flat(0.04).request_fee(), 0.04);

        // No fee: 0.1 + 0.2 - 0.1 - 0.2 is 5.5e-17 in f64, which is not a fee.
        let hand_built = |input_cost: f64, output_cost: f64, total_cost: f64| Cost {
            input_cost,
            output_cost,
            total_cost,
            ..Cost::zero()
        };
        let no_fee = hand_built(0.1, 0.2, 0.1 + 0.2);
        assert_ne!(
            no_fee.total_cost - no_fee.input_cost - no_fee.output_cost,
            0.0
        );
        assert_eq!(no_fee.request_fee(), 0.0);
        assert_eq!(Cost::from_usage(&usage, 0.0008, 0.004).request_fee(), 0.0);

        // A total below its own parts is never a negative fee.
        let short = hand_built(0.1, 0.2, 0.25).request_fee();
        assert_eq!(short, 0.0);
        assert!(short.is_sign_positive());
    }

    #[test]
    fn from_pricing_matches_the_existing_constructor() {
        let usage = TokenUsage {
            input_tokens: 1000,
            output_tokens: 500,
            total_tokens: 1500,
            cached_read_tokens: 800,
            cache_write_tokens: 0,
            reasoning_tokens: 120,
        };
        let assert_same = |pricing: ModelPricing| {
            let got = Cost::from_pricing(&usage, &pricing);
            let want = Cost::from_usage_with_fee_and_cached(
                &usage,
                pricing.input_per_1k,
                pricing.output_per_1k,
                pricing.cached_input_per_1k,
                pricing.cache_write_per_1k,
                pricing.per_request.unwrap_or(0.0),
            );
            assert_eq!(
                serde_json::to_value(&got).unwrap(),
                serde_json::to_value(&want).unwrap(),
                "pricing {pricing:?}"
            );
        };
        assert_same(ModelPricing {
            input_per_1k: 0.010,
            output_per_1k: 0.030,
            per_request: Some(0.04),
            cached_input_per_1k: Some(0.001),
            cache_write_per_1k: None,
        });
        assert_same(ModelPricing {
            input_per_1k: 0.010,
            output_per_1k: 0.030,
            per_request: None,
            cached_input_per_1k: None,
            cache_write_per_1k: None,
        });
    }

    #[test]
    fn cost_basis_serialises_snake_case() {
        for (basis, wire) in [
            (CostBasis::Priced, "priced"),
            (CostBasis::Unpriced, "unpriced"),
            (CostBasis::Unmetered, "unmetered"),
            (CostBasis::Presumed, "presumed"),
            (CostBasis::Unbilled, "unbilled"),
        ] {
            assert_eq!(serde_json::to_value(basis).unwrap(), wire);
            let back: CostBasis = serde_json::from_value(wire.into()).unwrap();
            assert_eq!(back, basis);
        }
    }

    #[test]
    fn an_attribution_round_trips_and_omits_absent_parts() {
        let usage = TokenUsage {
            input_tokens: 1000,
            output_tokens: 500,
            total_tokens: 1500,
            cached_read_tokens: 800,
            cache_write_tokens: 200,
            reasoning_tokens: 150,
        };
        let full = Attribution {
            credential_source: None,
            call_id: uuid::Uuid::new_v4(),
            router: "anthropic-direct".into(),
            model: "sonnet".into(),
            api_model_id: "claude-sonnet-4-5".into(),
            cost: Some(Cost::from_usage_with_fee(&usage, 0.003, 0.015, 0.04)),
            usage: Some(usage),
            cost_basis: CostBasis::Priced,
            cost_estimated: Some(0.05),
            charged_usd_micros: 50_500,
        };
        let json = serde_json::to_value(&full).unwrap();
        let back: Attribution = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(back.call_id, full.call_id);
        assert_eq!(serde_json::to_value(&back).unwrap(), json);

        let bare = Attribution {
            usage: None,
            cost: None,
            cost_basis: CostBasis::Unbilled,
            cost_estimated: None,
            charged_usd_micros: 0,
            ..full
        };
        let json = serde_json::to_value(&bare).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "call_id": bare.call_id,
                "router": "anthropic-direct",
                "model": "sonnet",
                "api_model_id": "claude-sonnet-4-5",
                "cost_basis": "unbilled",
                "charged_usd_micros": 0,
            }),
            "an absent part is left out, not written as null"
        );
        let back: Attribution = serde_json::from_value(json).unwrap();
        assert!(back.usage.is_none());
        assert!(back.cost.is_none());
        assert!(back.cost_estimated.is_none());
        assert_eq!(back.cost_basis, CostBasis::Unbilled);
    }

    #[test]
    fn micro_rounding_charges_any_real_fraction_and_ignores_float_noise() {
        assert_eq!(ceil_micros(21000.000000000004), 21_000);
        assert_eq!(ceil_micros(0.4), 1);
        assert_eq!(ceil_micros(2.4), 3);
        assert_eq!(ceil_micros(0.0), 0);
        assert_eq!(ceil_micros(-0.0), 0);

        assert_eq!(usd_to_micros_ceil(0.021), 21_000);
        assert_eq!(usd_to_micros_ceil(0.000_000_4), 1);
        assert_eq!(usd_to_micros_ceil(0.0), 0);
    }

    #[test]
    fn an_untrustworthy_figure_saturates_instead_of_reading_as_free() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.5, -1e-12] {
            assert_eq!(ceil_micros(bad), u64::MAX, "ceil_micros({bad})");
            assert_eq!(
                usd_to_micros_ceil(bad),
                u64::MAX,
                "usd_to_micros_ceil({bad})"
            );
        }
        // A finite figure past the integer range pins at the ceiling too.
        assert_eq!(ceil_micros(1e300), u64::MAX);
        assert_eq!(usd_to_micros_ceil(f64::MAX), u64::MAX);
    }

    #[test]
    fn token_usage_deserializes_old_wire_json() {
        // Pre-#203 wire JSON carried only the three counts; the new
        // breakdown fields must default to zero.
        let json = r#"{"input_tokens":1000,"output_tokens":500,"total_tokens":1500}"#;
        let usage: TokenUsage = serde_json::from_str(json).unwrap();
        assert_eq!(usage.input_tokens, 1000);
        assert_eq!(usage.output_tokens, 500);
        assert_eq!(usage.total_tokens, 1500);
        assert_eq!(usage.cached_read_tokens, 0);
        assert_eq!(usage.cache_write_tokens, 0);
        assert_eq!(usage.reasoning_tokens, 0);
    }

    #[test]
    fn token_usage_roundtrips_breakdown_fields() {
        let usage = TokenUsage {
            input_tokens: 1000,
            output_tokens: 500,
            total_tokens: 1500,
            cached_read_tokens: 800,
            cache_write_tokens: 200,
            reasoning_tokens: 150,
        };
        let json = serde_json::to_string(&usage).unwrap();
        let back: TokenUsage = serde_json::from_str(&json).unwrap();
        assert_eq!(back.cached_read_tokens, 800);
        assert_eq!(back.cache_write_tokens, 200);
        assert_eq!(back.reasoning_tokens, 150);
    }

    #[test]
    fn budget_default() {
        let budget = Budget::default();
        assert_eq!(budget.daily_limit, 5.0);
        assert_eq!(budget.monthly_limit, 50.0);
        assert_eq!(budget.alert_threshold, 0.8);
    }

    #[test]
    fn cost_estimate_serde_roundtrip() {
        let estimate = CostEstimate {
            estimated: 0.05,
            minimum: 0.01,
            maximum: 0.10,
            currency: "USD".to_string(),
            model: "claude-sonnet".to_string(),
        };

        let json = serde_json::to_string(&estimate).unwrap();
        let deserialized: CostEstimate = serde_json::from_str(&json).unwrap();

        assert!((deserialized.estimated - 0.05).abs() < f64::EPSILON);
        assert!((deserialized.minimum - 0.01).abs() < f64::EPSILON);
        assert!((deserialized.maximum - 0.10).abs() < f64::EPSILON);
        assert_eq!(deserialized.currency, "USD");
        assert_eq!(deserialized.model, "claude-sonnet");
    }
}
