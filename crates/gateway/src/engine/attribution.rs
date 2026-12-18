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

use std::sync::Arc;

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
        caller_id: facts
            .request
            .auth
            .as_ref()
            .and_then(|au| au.caller.as_ref())
            .map(|c| c.id),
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
/// How long a bounded metering write may take before the caller
/// gives up on it (gh#241 S13/S15): the terminal event must not wait
/// on a stalled store. The abandoned-row write in [`AbandonGuard`]'s
/// `Drop` runs under the same budget.
pub(super) const METERING_WRITE_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

/// What a dropped in-flight call needs its abandoned row built from
/// (gh#241 S15): everything `attribute` + `ledger_row` read, captured
/// at dispatch time. The usage snapshot refreshes as the stream
/// reports it (`AbandonGuard::note_usage`); the rest is fixed per
/// candidate.
pub(super) struct AbandonFacts {
    pub request: InferenceRequest,
    pub candidate: SelectedModel,
    pub call_id: Uuid,
    pub usage: Option<TokenUsage>,
    pub presumption: f64,
    pub prior_charged_micros: u64,
    pub started: std::time::Instant,
    pub fallback_sequence: u8,
    pub credential_source: Option<CredentialSource>,
}

enum AbandonState {
    /// Reserved, but no candidate is currently dispatched.
    Idle,
    /// A candidate is in flight; dropping now settles it as abandoned.
    Dispatching(Box<AbandonFacts>),
    /// A terminal path decided the outcome (and built its row):
    /// dropping does nothing.
    Disarmed,
}

/// Settles a reserved call its caller abandoned (gh#241 S15):
/// created right after `reserve_quota` at both entry points, told
/// which candidate is currently dispatched, and disarmed by every
/// terminal path once the outcome row is built — before awaiting
/// that row's write, so a drop mid-write never writes a second row.
/// Dropped armed mid-dispatch it spawns the abandoned row
/// (`Failed`/`Unknown`, usage seen so far, charged at the
/// presumption), inserts it within [`METERING_WRITE_BUDGET`], and
/// commits; dropped armed idle it releases. With no runtime handle
/// it does nothing and the hold expires (S13).
pub(super) struct AbandonGuard {
    store: Option<Arc<dyn crate::store::GatewayStore>>,
    reservations: Vec<crate::store::Reservation>,
    state: std::sync::Mutex<AbandonState>,
}

impl AbandonGuard {
    pub(super) fn new(
        store: Option<Arc<dyn crate::store::GatewayStore>>,
        reservations: Vec<crate::store::Reservation>,
    ) -> Self {
        Self {
            store,
            reservations,
            state: std::sync::Mutex::new(AbandonState::Idle),
        }
    }

    /// Mark `facts`' candidate as the one now dispatched.
    pub(super) fn dispatching(&self, facts: AbandonFacts) {
        *self.state.lock().unwrap() = AbandonState::Dispatching(Box::new(facts));
    }

    /// No candidate is dispatched right now (between attempts, or the
    /// stream finished): a drop releases instead of recording.
    pub(super) fn idle(&self) {
        *self.state.lock().unwrap() = AbandonState::Idle;
    }

    /// Refresh the in-flight usage snapshot (stream usage chunks).
    pub(super) fn note_usage(&self, usage: Option<&TokenUsage>) {
        if let AbandonState::Dispatching(facts) = &mut *self.state.lock().unwrap() {
            facts.usage = usage.cloned();
        }
    }

    /// Record the credential source once the attempt resolves it.
    pub(super) fn note_credential_source(&self, source: Option<CredentialSource>) {
        if let AbandonState::Dispatching(facts) = &mut *self.state.lock().unwrap() {
            facts.credential_source = source;
        }
    }

    /// The outcome is decided and its row built: a drop from here on
    /// must not write a second (abandoned) row.
    pub(super) fn disarm(&self) {
        *self.state.lock().unwrap() = AbandonState::Disarmed;
    }
}

impl Drop for AbandonGuard {
    fn drop(&mut self) {
        let state = std::mem::replace(&mut *self.state.lock().unwrap(), AbandonState::Disarmed);
        match state {
            AbandonState::Disarmed => {}
            AbandonState::Idle => {
                if self.reservations.is_empty() {
                    return;
                }
                let Ok(handle) = tokio::runtime::Handle::try_current() else {
                    return;
                };
                let store = self.store.clone();
                let reservations = self.reservations.clone();
                handle.spawn(async move {
                    for r in &reservations {
                        super::release_quota(&store, &Some(r.clone())).await;
                    }
                });
            }
            AbandonState::Dispatching(facts) => {
                let Some(store) = self.store.clone() else {
                    return;
                };
                let Ok(handle) = tokio::runtime::Handle::try_current() else {
                    return;
                };
                let reservations = self.reservations.clone();
                handle.spawn(async move {
                    let mut attribution = Box::new(attribute(
                        facts.call_id,
                        &facts.candidate,
                        &facts.candidate.api_model_id,
                        facts.usage.as_ref(),
                        Outcome::Failed(Billing::Unknown),
                        Some(facts.presumption),
                        facts.prior_charged_micros,
                    ));
                    attribution.credential_source = facts.credential_source;
                    let call = ledger_row(
                        &attribution,
                        RowFacts {
                            request: &facts.request,
                            status: CallStatus::Failed,
                            error_type: Some("abandoned".to_string()),
                            duration_ms: facts.started.elapsed().as_millis() as u64,
                            fallback_sequence: facts.fallback_sequence,
                            credential_source: facts.credential_source,
                            reservations: reservations.iter().map(|r| r.id).collect(),
                        },
                    );
                    let landed = matches!(
                        tokio::time::timeout(
                            METERING_WRITE_BUDGET,
                            store.insert_inference_call(&call),
                        )
                        .await,
                        Ok(Ok(_))
                    );
                    if landed {
                        let store_opt = Some(store);
                        for r in &reservations {
                            super::commit_quota(&store_opt, &Some(r.clone()), &call).await;
                        }
                    } else {
                        tracing::warn!(
                            call_id = %call.id,
                            reservations = ?call.reservations,
                            "abandoned-call row write failed or timed out; hold left to expire (gh#241 S15)"
                        );
                    }
                });
            }
        }
    }
}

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
            cache_write_per_1k: None,
            input_per_1k: 0.010,
            output_per_1k: 0.030,
            per_request: None,
            cached_input_per_1k: None,
        }
    }

    fn flat(fee: f64) -> ModelPricing {
        ModelPricing {
            cache_write_per_1k: None,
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
