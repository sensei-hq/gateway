use crate::selection::SkippedCandidate;
use crate::skip_reason::GateStatus;
use crate::types::error::{GatewayError, HumanAction};
use chrono::{DateTime, Utc};
use std::time::Instant;

/// One attempted candidate's contribution to exhaustion aggregation.
pub(crate) enum GateContribution {
    /// Attempted, failed with a recoverable limit that locked it until `Instant`.
    Timed(Instant),
    /// Attempted, failed with a terminal limit needing caller action.
    Terminal(HumanAction),
    /// Attempted, failed with a non-limit fault (500 / network / unclassified).
    HardFailure,
    /// Attempted, but the candidate cannot serve this request's input
    /// (`GatewayError::InputRejected`, SP-DEC-3 D5). Neither a fault nor a gate:
    /// it does not make exhaustion retryable (the same input fails the same way
    /// again), and it is NEUTRAL to the all-gated decision, like an over-window
    /// skip — beside gated candidates the exhaustion is `AllGated` on THEIR gates
    /// (waiting or a human clears them, and the walk then passes this cheap,
    /// health-neutral rejection); with no gate at all it is
    /// `AllAttemptsFailed { retryable: false }`.
    InputRejected,
}

/// Anchor a monotonic `Instant` deadline to wall-clock. Past/elapsed ⇒ now.
pub(super) fn instant_to_utc(until: Instant) -> DateTime<Utc> {
    let remaining = until.saturating_duration_since(Instant::now());
    Utc::now() + chrono::Duration::from_std(remaining).unwrap_or_else(|_| chrono::Duration::zero())
}

/// The human action a terminal lock reason demands. The ONE mapping, shared by
/// [`contribution_for`] (an attempted candidate's failure) and the walk's
/// dead-router skip (a same-router candidate skipped after a terminal failure
/// on its router, gh#196) — the skip must name the same remedy as the failure
/// that caused it, never a second spelling of the same table.
pub(super) fn human_action_for_terminal(reason: crate::gates::lockout::LockReason) -> HumanAction {
    match reason {
        crate::gates::lockout::LockReason::CreditsExhausted => HumanAction::TopUpCredits,
        _ => HumanAction::RotateCredential, // Auth
    }
}

/// A failed attempt's contribution, from its error + the `Instant` the recorder
/// pipeline just wrote (for a recoverable limit that locked it).
pub(super) fn contribution_for(
    err: &GatewayError,
    written_until: Option<Instant>,
) -> GateContribution {
    use crate::gates::lockout::classify;
    // SP-DEC-3 D5: decided before `classify`, which returns `None` for it and would
    // otherwise land it on `HardFailure` — a retryable fault it is not.
    // `StructuredOutputInvalid` (gh#239 S5) is defensive here: the engine
    // raises it itself as a terminal rejection and it never arrives from
    // an attempt, but a custom adapter returning one must not be read as
    // a retryable hard fault either.
    if matches!(
        err,
        GatewayError::InputRejected { .. } | GatewayError::StructuredOutputInvalid(_)
    ) {
        return GateContribution::InputRejected;
    }
    match classify(err) {
        Some(r) if r.is_recoverable() => match written_until {
            Some(u) => GateContribution::Timed(u),
            // Defensive fallback, not a live path: a recoverable classification
            // always drives `ModelLockoutSink` to write a timed deadline (`Some`),
            // so `written_until == None` here shouldn't occur — treat it as a hard
            // failure (the safe default) rather than a timed lock with no deadline.
            None => GateContribution::HardFailure,
        },
        Some(r) => GateContribution::Terminal(human_action_for_terminal(r)),
        None => GateContribution::HardFailure,
    }
}

/// Render selection's per-candidate rejections as human-readable diagnostics.
///
/// The ONE rendering, shared by `AllGated::skipped` and `NoCandidates::skipped`
/// — the two terminal errors a caller can receive from an empty selection.
/// Extracted when `NoCandidates` grew its own `skipped` field: a second inline
/// `format!` would be free to drift, and an operator comparing a gated failure
/// against a filtered one would be reading two different renderings of the same
/// data.
pub(crate) fn render_skipped(skipped: &[SkippedCandidate]) -> Vec<String> {
    skipped
        .iter()
        .map(|s| format!("{}:{} — {}", s.router, s.model, s.reason))
        .collect()
}

/// Offer `h` as the reported remedy, keeping the first offered — with ONE
/// exception (gh#240 S3c): `ProvideCredential` never displaces another
/// remedy and is displaced by any other. Under `CallerOnly` with a mixed
/// chain, routers without a caller key are selection skips carrying
/// `ProvideCredential`; reporting it first would hide a later caller-key
/// 401's `RotateCredential` from the caller who must act on it. Every
/// other ordering is unchanged.
fn offer_remedy(human: &mut Option<HumanAction>, h: HumanAction) {
    match (*human, h) {
        (None, h) => *human = Some(h),
        (Some(HumanAction::ProvideCredential), h) if h != HumanAction::ProvideCredential => {
            *human = Some(h);
        }
        _ => {}
    }
}

/// Build the terminal error at chain exhaustion. `Some(AllGated)` iff every
/// candidate was gated (health-skip or classified limit) and none hard-failed
/// (an input rejection is neutral — it neither vetoes nor counts as a gate);
/// `None` ⇒ "not all-gated — use the existing terminal error".
pub(crate) fn all_gated_error(
    skipped: &[SkippedCandidate],
    contributions: &[GateContribution],
) -> Option<GatewayError> {
    // An input rejection does NOT veto (SP-DEC-3 D5): beside `[laya(rejected),
    // hosted(breaker-open)]` waiting DOES fix the chain — after `resume_after` the
    // walk passes laya's rejection and the recovered hosted candidate serves it.
    // Vetoing would turn that recoverable pause into a permanent `Fail`.
    if contributions
        .iter()
        .any(|c| matches!(c, GateContribution::HardFailure))
    {
        return None;
    }
    let mut timed: Vec<Instant> = Vec::new();
    let mut human: Option<HumanAction> = None;
    let diagnostics: Vec<String> = render_skipped(skipped);
    let mut any_gate = false;

    for s in skipped {
        match s.reason.gate_status() {
            GateStatus::Timed(u) => {
                any_gate = true;
                timed.push(u);
            }
            GateStatus::Terminal(h) => {
                any_gate = true;
                offer_remedy(&mut human, h);
            }
            GateStatus::Structural => {}
        }
    }
    for c in contributions {
        match c {
            GateContribution::Timed(u) => {
                any_gate = true;
                timed.push(*u);
            }
            GateContribution::Terminal(h) => {
                any_gate = true;
                offer_remedy(&mut human, *h);
            }
            // `HardFailure` vetoed above; `InputRejected` is neutral — not a gate,
            // so it alone never makes `any_gate` true. Listed so a new variant must
            // choose here too.
            GateContribution::HardFailure | GateContribution::InputRejected => {}
        }
    }
    if !any_gate {
        return None;
    }
    let resume_after = timed.into_iter().min().map(instant_to_utc);
    // BOTH, when both are known. `resume_after` decides WHICH KIND of pause the caller
    // takes — `classify_gateway_error` pauses to `t` on `Some(t)` and pauses indefinitely
    // (the HOTL class) on `None` beside a `human_action`, failing only when neither is
    // present — and it is taken from the TIMED gates alone, which is unchanged. Note that
    // this makes `human_action` load-bearing for RECOVERABILITY as of the M1 reversal,
    // not diagnosis alone: an `AllGated` that drops it is a run that dies instead of
    // pausing. `human_action` is still diagnosis in the sense that it names WHAT to do,
    // and it
    // used to be nulled out whenever a wake had been scheduled — "a timed retry wins over
    // the terminal remedy".
    //
    // That discarded information the caller cannot recover, and SP-7a is what made the
    // loss bite. `OverContextWindow` is the first terminal reason no elapsed time can
    // EVER clear: a chain whose one healthy model is too small and whose other model is
    // breaker-open now pauses for the breaker's five minutes, wakes, finds the request
    // still does not fit, and only then fails — never having said that the prompt was
    // always too large. Carrying both says "we will retry at t, AND here is the thing
    // that will still be true then".
    //
    // Not a change to the pause/fail split: the caller keys on `resume_after`, and a
    // remedy beside it is strictly more to read. The one thing it must not do is make an
    // all-TIMED exhaustion claim a remedy it does not have, and it cannot: `human` is
    // only ever set from a `Terminal` status.
    Some(GatewayError::AllGated {
        attempts_detail: Vec::new(),
        attribution: None,
        resume_after,
        skipped: diagnostics,
        human_action: human,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skip_reason::SkipReason;

    fn skipped(reason: SkipReason) -> SkippedCandidate {
        SkippedCandidate {
            model: "m".to_string(),
            router: "r".to_string(),
            reason,
        }
    }

    fn human_action_of(err: Option<GatewayError>) -> Option<HumanAction> {
        match err {
            Some(GatewayError::AllGated { human_action, .. }) => human_action,
            other => panic!("expected AllGated, got {other:?}"),
        }
    }

    #[test]
    fn provide_credential_is_reported_when_it_is_the_only_remedy() {
        let got = human_action_of(all_gated_error(
            &[skipped(SkipReason::CallerCredentialRequired)],
            &[],
        ));
        assert_eq!(got, Some(HumanAction::ProvideCredential));
    }

    #[test]
    fn a_missing_caller_credential_yields_to_a_remedy_from_another_candidate() {
        // Skip first (selection order), contribution second — the order
        // all_gated_error aggregates in.
        let skip_first = human_action_of(all_gated_error(
            &[skipped(SkipReason::CallerCredentialRequired)],
            &[GateContribution::Terminal(HumanAction::RotateCredential)],
        ));
        assert_eq!(
            skip_first,
            Some(HumanAction::RotateCredential),
            "a rejected caller key must be reported, not the missing credential"
        );

        // Contribution carrying ProvideCredential never displaces an
        // earlier remedy either.
        let contribution_second = human_action_of(all_gated_error(
            &[skipped(SkipReason::OverBudget {
                estimated: 1.0,
                budget: 0.5,
            })],
            &[GateContribution::Terminal(HumanAction::ProvideCredential)],
        ));
        assert_eq!(
            contribution_second,
            Some(HumanAction::RaiseBudget),
            "ProvideCredential never displaces another remedy"
        );
    }
}
