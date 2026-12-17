//! The engine's one costing rule (gh#241 S5): `(cost, basis, charged
//! micros)` for one attempt, from what the adapter reported and how
//! the operator priced the model. See §2.9 of
//! `docs/superpowers/specs/2026-12-15-gh241-cost-attribution-caller-caps.md`.

use kernel::types::config::ModelPricing;
use kernel::types::cost::{Attribution, Cost, CostBasis, TokenUsage};
use kernel::types::credential::CredentialSource;
use kernel::types::error::GatewayError;
use kernel::types::request::InferenceRequest;
use kernel::types::trace::Attempt;
use uuid::Uuid;

use crate::selection::SelectedModel;
use crate::store::{CallStatus, InferenceCall};

/// Whether a failed attempt could have been billed by the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Billing {
    /// The failure happened before any generation could be billed.
    NotBilled,
    /// A generation may have been billed; whether it was — and what
    /// it cost — is unknowable from the error.
    Unknown,
}

/// How one attempt ended, for [`cost_of`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    /// The provider answered; the reply is the call's result.
    Served,
    /// The attempt failed with this billing knowledge.
    Failed(Billing),
}

/// `Unknown` for `Timeout`, and for a `Network` error that is not a
/// connect failure (the request may have reached the provider);
/// `NotBilled` for everything else, including the no-adapter path.
/// A fault after a stream was acquired passes `Unknown` directly.
pub(super) fn billing_of(err: &GatewayError) -> Billing {
    match err {
        GatewayError::Timeout { .. } => Billing::Unknown,
        GatewayError::Network(e) if !e.is_connect() => Billing::Unknown,
        _ => Billing::NotBilled,
    }
}

/// `(cost, basis, charged micros)` for one attempt, per the §2.9
/// table. `presumption` is the candidate's hold figure in USD;
/// `None` for an unpriced candidate. Charged micros are what dollar
/// caps are charged for this attempt — summed over the walk by the
/// caller with `saturating_add`.
pub(super) fn cost_of(
    pricing: Option<&ModelPricing>,
    usage: Option<&TokenUsage>,
    outcome: Outcome,
    presumption: Option<f64>,
) -> (Option<Cost>, CostBasis, u64) {
    use kernel::types::cost::usd_to_micros_ceil;
    // Row 1: failed before billing, nothing reported — unbilled even
    // when the candidate is priced.
    if outcome == Outcome::Failed(Billing::NotBilled) && usage.is_none() {
        return (None, CostBasis::Unbilled, 0);
    }
    // Row 2: no pricing — unknown whatever was reported, never zero.
    let Some(pricing) = pricing else {
        return (None, CostBasis::Unpriced, 0);
    };
    match outcome {
        // Row 3: served, or served-then-rejected holding its usage.
        Outcome::Served | Outcome::Failed(Billing::NotBilled) => match usage {
            Some(usage) => {
                let cost = Cost::from_pricing(usage, pricing);
                let charged = usd_to_micros_ceil(cost.total_cost);
                (Some(cost), CostBasis::Priced, charged)
            }
            // Rows 4–5: served without usage.
            None if pricing.is_flat() => {
                let fee = pricing.per_request.unwrap_or(0.0);
                let charged = usd_to_micros_ceil(fee);
                (Some(Cost::flat(fee)), CostBasis::Priced, charged)
            }
            None => (
                None,
                CostBasis::Unmetered,
                presumption.map_or(0, usd_to_micros_ceil),
            ),
        },
        // Row 6: billing outcome unknown. Reported usage prices as a
        // lower bound; the presumption covers what the usage misses.
        Outcome::Failed(Billing::Unknown) => {
            let cost = usage.map(|u| Cost::from_pricing(u, pricing));
            let charged = presumption.map_or(0, usd_to_micros_ceil).max(
                cost.as_ref()
                    .map_or(0, |c| usd_to_micros_ceil(c.total_cost)),
            );
            (cost, CostBasis::Presumed, charged)
        }
    }
}

/// The response-side projection of one call's ledger row (gh#241
/// S6b): the costing rule's verdict for the serving attempt, with
/// earlier attempts' charges folded in by `prior_charged_micros`.
#[allow(clippy::too_many_arguments)]
pub(super) fn attribute(
    call_id: Uuid,
    candidate: &SelectedModel,
    dispatched_model: &str,
    usage: Option<&TokenUsage>,
    outcome: Outcome,
    presumption: Option<f64>,
    prior_charged_micros: u64,
) -> Attribution {
    let (cost, cost_basis, charged) = cost_of(
        candidate.model_config.pricing.as_ref(),
        usage,
        outcome,
        presumption,
    );
    Attribution {
        call_id,
        router: candidate.router.clone(),
        model: candidate.model.clone(),
        api_model_id: dispatched_model.to_string(),
        usage: usage.cloned(),
        cost,
        cost_basis,
        cost_estimated: candidate.cost_estimate.as_ref().map(|e| e.estimated),
        charged_usd_micros: prior_charged_micros.saturating_add(charged),
        credential_source: None,
    }
}

/// The per-call facts `ledger_row` cannot derive from the attribution
/// (gh#241 S6b). `credential_source` is the serving attempt's source
/// (gh#240), absorbed here per the sequencing resolutions.
pub(super) struct RowFacts<'a> {
    pub request: &'a InferenceRequest,
    pub status: CallStatus,
    pub error_type: Option<String>,
    pub duration_ms: u64,
    pub fallback_sequence: u8,
    pub credential_source: Option<CredentialSource>,
    /// The reservation ids this row settles (gh#241 S13).
    pub reservations: Vec<Uuid>,
}

/// The only place the engine builds an `InferenceCall` (gh#241 S6b):
/// the row is a projection of the attribution, so the two cannot
/// drift.
pub(super) fn ledger_row(a: &Attribution, facts: RowFacts<'_>) -> InferenceCall {
    InferenceCall {
        id: a.call_id,
        session_id: facts.request.session_id,
        project_id: facts.request.project_id,
        capability: facts.request.capability.clone(),
        chain_id: facts.request.chain.clone(),
        adapter: a.router.clone(),
        model: a.model.clone(),
        api_model_id: Some(a.api_model_id.clone()),
        input_tokens: a.usage.as_ref().map(|u| u.input_tokens),
        output_tokens: a.usage.as_ref().map(|u| u.output_tokens),
        cost_usd: a.cost.as_ref().map_or(0.0, |c| c.total_cost),
        cost_estimated: a.cost_estimated,
        duration_ms: facts.duration_ms,
        status: facts.status,
        error_type: facts.error_type,
        fallback_sequence: facts.fallback_sequence,
        recorded_at: chrono::Utc::now(),
        subject_id: facts.request.auth.as_ref().map(|au| au.subject_id),
        tier: facts.request.auth.as_ref().and_then(|au| au.tier.clone()),
        run_id: None,
        credential_source: facts.credential_source,
        cost_basis: Some(a.cost_basis),
        charged_usd_micros: Some(a.charged_usd_micros),
        reservations: facts.reservations,
    }
}

/// Attach the attempted walk and its attribution to an exhaustion
/// error (gh#241 S7): `AllAttemptsFailed` and `AllGated` carry both;
/// any other error passes through unchanged.
pub(super) fn attach(
    err: GatewayError,
    attempts: Vec<Attempt>,
    a: Option<Box<Attribution>>,
) -> GatewayError {
    match err {
        GatewayError::AllAttemptsFailed {
            attempts: count,
            errors,
            retryable,
            ..
        } => GatewayError::AllAttemptsFailed {
            attempts: count,
            errors,
            attempts_detail: attempts,
            retryable,
            attribution: a,
        },
        GatewayError::AllGated {
            resume_after,
            skipped,
            human_action,
            ..
        } => GatewayError::AllGated {
            resume_after,
            skipped,
            human_action,
            attempts_detail: attempts,
            attribution: a,
        },
        other => other,
    }
}

/// What the walk needs to attribute a failed call (gh#241 S7):
/// captured at failure time, when the error (and its billing class)
/// still exists — `Attempt` keeps only its rendered string.
pub(super) struct FailureFacts {
    pub outcome: Outcome,
    pub usage: Option<TokenUsage>,
    pub presumption: Option<f64>,
    /// Charged micros from attempts before the failing one.
    pub prior_charged_micros: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token_priced() -> ModelPricing {
        ModelPricing {
            input_per_1k: 0.010,
            output_per_1k: 0.030,
            per_request: None,
            cached_input_per_1k: None,
        }
    }

    fn flat(fee: f64) -> ModelPricing {
        ModelPricing {
            input_per_1k: 0.0,
            output_per_1k: 0.0,
            per_request: Some(fee),
            cached_input_per_1k: None,
        }
    }

    fn usage() -> TokenUsage {
        TokenUsage {
            input_tokens: 1000,
            output_tokens: 500,
            total_tokens: 1500,
            ..TokenUsage::default()
        }
    }

    #[test]
    fn a_failure_before_billing_without_usage_is_unbilled_even_when_priced() {
        let (cost, basis, charged) = cost_of(
            Some(&token_priced()),
            None,
            Outcome::Failed(Billing::NotBilled),
            Some(0.5),
        );
        assert!(cost.is_none());
        assert_eq!(basis, CostBasis::Unbilled);
        assert_eq!(charged, 0);
    }

    #[test]
    fn unpriced_is_unpriced_whatever_the_usage() {
        for (outcome, usage) in [
            (Outcome::Served, Some(usage())),
            (Outcome::Served, None),
            (Outcome::Failed(Billing::NotBilled), Some(usage())),
            (Outcome::Failed(Billing::Unknown), Some(usage())),
            (Outcome::Failed(Billing::Unknown), None),
        ] {
            let (cost, basis, charged) = cost_of(None, usage.as_ref(), outcome, None);
            assert!(cost.is_none(), "{outcome:?}");
            assert_eq!(basis, CostBasis::Unpriced, "{outcome:?}");
            assert_eq!(charged, 0, "{outcome:?}");
        }
    }

    #[test]
    fn reported_usage_is_priced_from_usage() {
        let pricing = token_priced();
        let (cost, basis, charged) = cost_of(Some(&pricing), Some(&usage()), Outcome::Served, None);
        let cost = cost.expect("priced");
        // 1000 in @ $0.010/1k + 500 out @ $0.030/1k = $0.025.
        assert!(
            (cost.total_cost - 0.025).abs() < 1e-12,
            "{}",
            cost.total_cost
        );
        assert_eq!(basis, CostBasis::Priced);
        assert_eq!(charged, 25_000);
    }

    #[test]
    fn a_served_then_rejected_response_is_priced_from_its_usage() {
        // Failed(NotBilled) with reported usage: the provider billed
        // the response, the adapter rejected it (gh#241 S3e).
        let pricing = token_priced();
        let (cost, basis, charged) = cost_of(
            Some(&pricing),
            Some(&usage()),
            Outcome::Failed(Billing::NotBilled),
            None,
        );
        assert_eq!(basis, CostBasis::Priced);
        assert_eq!(charged, 25_000);
        assert!(cost.is_some());
    }

    #[test]
    fn served_flat_priced_without_usage_costs_the_fee() {
        let (cost, basis, charged) = cost_of(Some(&flat(0.04)), None, Outcome::Served, None);
        let cost = cost.expect("flat fee is a cost");
        assert!((cost.total_cost - 0.04).abs() < 1e-12);
        assert_eq!(basis, CostBasis::Priced);
        assert_eq!(charged, 40_000);
    }

    #[test]
    fn served_token_priced_without_usage_is_unmetered_and_charged_its_presumption() {
        let (cost, basis, charged) =
            cost_of(Some(&token_priced()), None, Outcome::Served, Some(0.02));
        assert!(cost.is_none());
        assert_eq!(basis, CostBasis::Unmetered);
        assert_eq!(charged, 20_000);
    }

    #[test]
    fn an_outcome_unknown_failure_is_presumed_and_charged_its_presumption() {
        let (cost, basis, charged) = cost_of(
            Some(&token_priced()),
            None,
            Outcome::Failed(Billing::Unknown),
            Some(0.02),
        );
        assert!(cost.is_none());
        assert_eq!(basis, CostBasis::Presumed);
        assert_eq!(charged, 20_000);
    }

    #[test]
    fn a_presumed_failure_with_reported_usage_keeps_the_cost_as_a_lower_bound() {
        let pricing = token_priced();
        let (cost, basis, charged) = cost_of(
            Some(&pricing),
            Some(&usage()),
            Outcome::Failed(Billing::Unknown),
            Some(0.010),
        );
        let cost = cost.expect("reported usage prices as a lower bound");
        assert!((cost.total_cost - 0.025).abs() < 1e-12);
        assert_eq!(basis, CostBasis::Presumed);
        // max(presumption $0.010, cost $0.025) = $0.025.
        assert_eq!(charged, 25_000);
    }

    #[test]
    fn timeouts_and_non_connect_transport_errors_are_outcome_unknown() {
        assert_eq!(
            billing_of(&GatewayError::Timeout {
                adapter: "a".into(),
                model: "m".into(),
                duration_ms: 100,
            }),
            Billing::Unknown
        );
        assert_eq!(
            billing_of(&GatewayError::ProviderError {
                adapter: "a".into(),
                message: "x".into(),
                status: Some(429),
            }),
            Billing::NotBilled
        );
        assert_eq!(
            billing_of(&GatewayError::Authentication {
                adapter: "a".into(),
                message: "x".into(),
            }),
            Billing::NotBilled
        );
        // A constructed reqwest error is hard to build faithfully;
        // the connect classification is pinned by `is_connect` itself
        // (reqwest), and the match arm is exercised by the engine's
        // timeout test in S7.
    }
}
