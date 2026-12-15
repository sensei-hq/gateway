use serde::{Deserialize, Serialize};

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
///   `input_tokens` and carries no rate of its own: it keeps its
///   pre-#203 billing (i.e. it is reported, not priced).
/// - `reasoning_tokens` — thinking/reasoning tokens (OpenAI
///   `completion_tokens_details.reasoning_tokens`, Gemini
///   `thoughtsTokenCount`). A subset of `output_tokens` where the
///   provider counts it there (OpenAI); otherwise the provider's own
///   thinking count. Billed at the output rate.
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
            per_request_fee,
        )
    }

    /// `from_usage` pricing cached reads at `cached_per_1k` (gh#203):
    /// `input_cost = (input − cached_read) × input + cached_read × cached`,
    /// clamped so a provider count that overshoots `input_tokens` can
    /// never bill negative fresh input. `None` bills cached reads at
    /// the full input rate (the pre-#203 formula).
    /// Cache-write and reasoning counts carry no rate of their own:
    /// writes stay outside `input_tokens` (unbilled, as before),
    /// reasoning rides inside `output_tokens` at the output rate.
    pub fn from_usage_with_cached(
        usage: &TokenUsage,
        input_per_1k: f64,
        output_per_1k: f64,
        cached_per_1k: Option<f64>,
    ) -> Self {
        Self::from_usage_with_fee_and_cached(usage, input_per_1k, output_per_1k, cached_per_1k, 0.0)
    }

    /// `from_usage_with_cached` plus the model's flat per-request fee.
    pub fn from_usage_with_fee_and_cached(
        usage: &TokenUsage,
        input_per_1k: f64,
        output_per_1k: f64,
        cached_per_1k: Option<f64>,
        per_request_fee: f64,
    ) -> Self {
        let fresh_input = usage.input_tokens.saturating_sub(usage.cached_read_tokens);
        let cached_rate = cached_per_1k.unwrap_or(input_per_1k);
        let input_cost = (fresh_input as f64 / 1000.0) * input_per_1k
            + (usage.cached_read_tokens as f64 / 1000.0) * cached_rate;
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
    fn cost_cache_write_tokens_are_not_billed() {
        // Cache writes keep their pre-#203 billing: they sit outside
        // input_tokens and carry no rate of their own, so they cost $0.
        let usage = TokenUsage {
            input_tokens: 1000,
            output_tokens: 500,
            total_tokens: 1500,
            cached_read_tokens: 100,
            cache_write_tokens: 900,
            reasoning_tokens: 0,
        };
        let cost = Cost::from_usage_with_cached(&usage, 0.010, 0.030, Some(0.001));
        let expected_input = (900.0 / 1000.0) * 0.010 + (100.0 / 1000.0) * 0.001;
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
