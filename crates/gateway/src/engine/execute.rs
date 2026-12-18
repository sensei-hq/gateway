use super::*;
use crate::gates::lockout::LockReason;
use crate::selection::{SelectedModel, SelectionResult};
use crate::types::config::FallbackTrigger;
use crate::types::cost::{Cost, CostEstimate};
use crate::types::error::{HumanAction, StructuredOutputFailure};
use crate::types::trace::{
    Attempt, CandidateInfo, ExecutionLocation, ExecutionTrace, RoutingDecision, SkippedInfo,
    TraceStatus,
};

/// Outcome of one per-attempt step in the fallback-chain walk — the seam a
/// later plan extends. Lets the top-level `execute` loop read as: for each
/// candidate, run [`Gateway::attempt_candidate`] and act on the outcome, i.e.
/// return the response, continue to the next candidate, or break to exhaustion
/// handling.
pub(super) enum StepOutcome {
    /// The candidate produced a terminal response, together with the ledger row it
    /// recorded. `execute` returns the response — filling in the routing decision
    /// and writing the row's trace, neither of which this step can know — and the
    /// row travels WITH the outcome rather than through a side channel, so the two
    /// cannot disagree about which call is being described.
    /// Boxed to keep the enum small (the other variants carry no data).
    /// The `bool` is the row write's verdict (gh#241 S13): `execute`
    /// commits the reservation only when the row was accepted.
    Done(Box<(InferenceResponse, InferenceCall, bool)>),
    /// The candidate answered but the reply violates the request's
    /// output contract (gh#239 S5): the walk stores the rejection
    /// and breaks — never falls back. The exhaustion path records
    /// the failed row from the rejected attempt (its tokens and
    /// cost), writes the trace, commits the hold, and returns the
    /// rejection as the terminal error.
    Rejected(Box<crate::types::error::StructuredOutputRejection>),
    /// The candidate failed in a way that permits stepping down the chain (no
    /// adapter registered, or an error whose `should_trigger_fallback` is true);
    /// `execute` continues to the next candidate.
    FallBack,
    /// The candidate failed with a terminal limit (401 / credits, gh#196): the
    /// failure is scoped to `router` — the credential behind that router —
    /// rather than to the whole chain. `execute` continues to the next
    /// candidate, skipping the rest of `router`'s candidates without attempting
    /// them and trying any candidate on another router with its own credential.
    DeadRouter { router: String, reason: LockReason },
    /// The candidate failed and fallback is not allowed for this error;
    /// `execute` breaks and proceeds to exhaustion handling.
    Stop,
}

impl super::Gateway {
    /// Execute an inference request, walking the fallback chain on failure.
    ///
    /// Returns `GatewayError::NotConfigured` if no config has been set.
    ///
    /// gh#39: the qlty complexity smell here is accepted — the numbered steps
    /// (select → validate → walk) are the readability. The per-attempt step
    /// already lives in `attempt_candidate`.
    #[tracing::instrument(
        skip(self, request),
        fields(
            capability = ?request.capability,
            chain = ?request.chain,
            correlation_id = request.correlation_id.as_deref().unwrap_or("")
        )
    )]
    pub async fn execute(
        &self,
        request: &InferenceRequest,
    ) -> Result<InferenceResponse, GatewayError> {
        // 1. Clone config from RwLock
        let config = self.config.read().await.clone();

        if config.routers.is_empty() && config.models.is_empty() && config.chains.is_empty() {
            return Err(GatewayError::NotConfigured);
        }

        // Everything that can refuse the request before a candidate is gated or
        // tried, in one fixed order, so the caller hears about its own mistake
        // rather than about a walk that could not succeed (see
        // `engine::util::preflight`).
        super::util::preflight(&config, request)?;
        // Enforceability before selection (gh#241 S14): limits that
        // cannot be enforced (no store; dollar cap on a soft store)
        // refuse HERE, ahead of selection work — the reserve below
        // re-resolves and holds.
        let _ = self.preflight_limits(&config, request)?;

        // Compile the output contract once per call, before any
        // reservation or provider call (gh#239 S5): an invalid schema
        // is refused here, before the walk spends anything.
        let contract = crate::structured::OutputContract::for_payload(&request.payload)?;

        // 2. Build SelectionCriteria from request — the ONE construction site
        // (shared with streaming and the `selected_pricing` probe).
        let input_tokens = estimate_input_tokens(&request.payload);
        let criteria = Self::selection_criteria_for(request);

        // 3. Select all candidates
        let svc = self.selection_service(&config);
        let mut result = svc.select_all(&criteria);
        // Under a dollar cap, unpriced candidates are withheld before
        // the hold is computed (gh#241 S14) — they cannot be priced
        // into a reservation.
        Self::withhold_unpriced(&mut result, &config, request);

        // 4. No candidates? Selection admitted nothing. If every skip was a gate
        // (health-lock / cooling / breaker-open / model-lockout / over-budget /
        // over-context-window), this is an `AllGated` rather than a bare
        // `NoCandidates` — a durable pause when any of those gates is TIMED, and a
        // human-action failure when every one is terminal
        // (`exhaustion::all_gated_error` takes `resume_after` from the timed ones
        // alone; over-window is always terminal, since no deadline makes a window
        // bigger). Only an all-structural (misconfig / wrong-capability /
        // nothing-configured) selection stays `NoCandidates`.
        if result.all_candidates.is_empty() {
            tracing::warn!("no candidates available for request");
            if let Some(gated) = super::exhaustion::all_gated_error(&result.skipped, &[]) {
                return Err(gated);
            }
            // Carry the per-candidate reasons rather than discarding them. An
            // all-structural selection is exactly where the caller has no other
            // channel: `AllGated` at least names a deadline or a remedy, while a
            // bare `NoCandidates` used to name only the capability — so a typo'd
            // `only: { routers: [...] }` was undiagnosable.
            return Err(GatewayError::NoCandidates {
                capability: request.capability.clone(),
                skipped: super::exhaustion::render_skipped(&result.skipped),
            });
        }

        tracing::debug!(
            candidates = result.all_candidates.len(),
            "selected candidates for request"
        );

        // Quota pre-flight (AUTH): reserve this call's capacity, refusing
        // an over-quota subject before any provider call. `None` without
        // auth / matching constraints; the reservation is ended below —
        // `commit_quota` once a terminal row is recorded, `release_quota`
        // when none is.
        let attemptable: &[crate::selection::SelectedModel] = if request.allow_fallback {
            &result.all_candidates
        } else {
            &result.all_candidates[..1]
        };
        let reservation = self
            .reserve_quota(&config, request, input_tokens, attemptable)
            .await?;

        // 5. Get fallback triggers from chain (or empty)
        let fallback_triggers = result
            .chain
            .as_ref()
            .map(|c| c.fallback_triggers.as_slice())
            .unwrap_or(&[]);

        // 6. Walk candidates in order. When the caller disables fallback
        // (`allow_fallback = false`), attempt only the primary candidate — the
        // failure branches below then have nothing to step down to, so a failed
        // primary returns its error rather than walking the chain.
        let max_attempts = if request.allow_fallback {
            result.all_candidates.len()
        } else {
            1
        };
        let mut attempts: Vec<Attempt> = Vec::new();
        // Per-attempt gate contributions, aggregated at exhaustion into `AllGated`
        // (a recoverable limit that just locked its endpoint contributes a timed
        // resume instant; a terminal one a human-action; a hard fault vetoes
        // all-gated). Kept alongside `attempts` and consumed only at exhaustion.
        let mut contributions: Vec<super::exhaustion::GateContribution> = Vec::new();
        // Routers a terminal failure (401 / credits) has just shown to need a
        // human — the credential behind each is dead (gh#196). A later
        // candidate on one of these routers is skipped without being attempted
        // (it would fail on the same credential): this is the selection-time
        // model-lockout skip, applied to the walk, not a silent retry. A
        // candidate on any OTHER router keeps going — its credential is
        // untouched by the failure. Maps router → the remedy the terminal
        // failure named, so each skip contributes the same gate as the failure
        // behind it.
        let mut dead_routers: std::collections::HashMap<String, HumanAction> =
            std::collections::HashMap::new();
        // How many candidates the walk skipped this way (they count as walked
        // for the `attempted_all` guard below, like selection-time skips do).
        let mut terminal_skips: usize = 0;
        // One attribution identity per call (gh#241 S6b), whether or
        // not a store is attached; earlier attempts' charges fold
        // into the terminal row's `charged_usd_micros`.
        let mut rejected: Option<Box<crate::types::error::StructuredOutputRejection>> = None;
        let call_id = Uuid::new_v4();
        let mut prior_charged_micros: u64 = 0;
        // The last failure's attribution inputs (gh#241 S7), captured
        // where the error still exists; consumed at exhaustion.
        let mut failure_facts: Option<super::attribution::FailureFacts> = None;

        // Abandon settlement (gh#241 S15): armed here, told each
        // dispatched candidate below, disarmed by every terminal path
        // once its row is built. A cancelled/abandoned `execute`
        // future drops it and the in-flight attempt settles as a row.
        let abandon_guard =
            super::attribution::AbandonGuard::new(self.store.clone(), reservation.clone());

        for (sequence, candidate) in (1_u8..).zip(result.all_candidates.iter().take(max_attempts)) {
            if let Some(action) = dead_routers.get(&candidate.router) {
                tracing::debug!(
                    sequence,
                    router = %candidate.router,
                    model = %candidate.model,
                    "candidate on a terminally-failed router; skipping without attempting"
                );
                contributions.push(super::exhaustion::GateContribution::Terminal(*action));
                terminal_skips += 1;
                continue;
            }
            abandon_guard.dispatching(super::attribution::AbandonFacts {
                request: request.clone(),
                candidate: candidate.clone(),
                call_id,
                usage: None,
                presumption: super::util::hold_usd(
                    candidate,
                    super::util::estimate_input_tokens_pessimistic(&request.payload),
                    match &request.payload {
                        crate::types::request::Payload::Chat { max_tokens, .. } => *max_tokens,
                        _ => None,
                    },
                )
                .unwrap_or(0.0),
                prior_charged_micros,
                started: std::time::Instant::now(),
                fallback_sequence: sequence.saturating_sub(1),
                credential_source: None,
            });
            let outcome = self
                .attempt_candidate(
                    request,
                    candidate,
                    sequence,
                    fallback_triggers,
                    &mut attempts,
                    &mut contributions,
                    call_id,
                    &mut prior_charged_micros,
                    &mut failure_facts,
                    contract.as_ref(),
                    reservation.iter().map(|r| r.id).collect(),
                    &abandon_guard,
                )
                .await;
            abandon_guard.idle();
            match outcome {
                StepOutcome::Done(boxed) => {
                    let (mut response, call, accepted) = *boxed;
                    // AC10 — carry the routing decision out to the caller.
                    // `attempt_candidate` sees one candidate and cannot know why
                    // that candidate came first, so the attachment belongs here,
                    // where `result` is still in scope. Without this line the
                    // whole of Task 11 is a field populated in `SelectionResult`
                    // and read by nobody. Pinned by
                    // `tests::the_routing_decision_reaches_the_inference_response`.
                    response.routing = result.decision.clone().map(Box::new);
                    // The trace, written here for the same reason the decision is
                    // attached here: it needs that decision AND the row the walk just
                    // recorded, and this is the only place both exist. Pinned by
                    // `decision_tests::a_recorded_trace_carries_the_ranking_revision_and_the_filtered_models`.
                    self.record_trace(build_trace(
                        &call,
                        &result,
                        TraceOutcome {
                            status: if response.success {
                                TraceStatus::Success
                            } else {
                                TraceStatus::Failed
                            },
                            attempts: &response.attempts,
                            estimated_cost: response.estimated_cost.clone(),
                            actual_cost: response.actual_cost.clone(),
                            routing: response.routing.as_deref().cloned(),
                        },
                        request.correlation_id.as_deref(),
                    ))
                    .await;
                    // Settlement (gh#241 S13): the row was accepted →
                    // commit the hold (after the record, never before,
                    // or a concurrent reserve between would slip in);
                    // refused → leave the hold to expire or be ended
                    // by the row when it lands.
                    super::settle_quota(&self.store, &reservation, Some(&call), accepted).await;
                    return Ok(response);
                }
                StepOutcome::Rejected(rejection) => {
                    rejected = Some(rejection);
                    break;
                }
                StepOutcome::FallBack => continue,
                StepOutcome::DeadRouter { router, reason } => {
                    dead_routers
                        .insert(router, super::exhaustion::human_action_for_terminal(reason));
                    continue;
                }
                StepOutcome::Stop => break,
            }
        }

        // 7. All candidates exhausted. If a readiness probe is attached, a chain
        // can fail purely because its model(s) are still provisioning: consult the
        // probe for the attempted candidates in priority order and degrade the
        // first still-in-flight one to a terminal `ModelNotReady` (which never
        // triggers fallback) instead of the generic `AllAttemptsFailed`. With no
        // probe attached this block is skipped and behaviour is byte-identical.
        if rejected.is_none()
            && let Some(probe) = &self.probe
        {
            for attempt in &attempts {
                let phase = probe.phase(&attempt.model).await;
                if phase.is_in_flight() {
                    // No row is recorded on this path, so the hold rolls
                    // back rather than converting to usage. Disarm
                    // first (gh#241 S15): the release below is the
                    // settlement, not the guard's.
                    abandon_guard.disarm();
                    for r in &reservation {
                        super::release_quota(&self.store, &Some(r.clone())).await;
                    }
                    return Err(GatewayError::ModelNotReady {
                        model: attempt.model.clone(),
                        phase,
                    });
                }
            }
        }

        // Aggregate selection-skips + per-attempt contributions: if every
        // candidate was gated (health-skip or classified limit) and none
        // hard-failed, this exhaustion is a durable `AllGated` pause; otherwise
        // it stays the generic `AllAttemptsFailed`. Built from `&result.skipped`
        // + `&contributions` (not `attempts`), so it can be computed before
        // `attempts` is moved into `AllAttemptsFailed` below.
        //
        // Guard: only aggregate to `AllGated` when the walk actually reached
        // every candidate it was willing to try (attempted or terminally
        // skipped, `attempts.len() + terminal_skips == max_attempts`). A
        // non-fallback `Stop` breaks early and can leave later, still-eligible
        // candidates un-attempted (neither skipped nor contributed) — those are
        // NOT gated, so the "every candidate gated" invariant fails and this
        // stays `AllAttemptsFailed` (a `Stop` on the LAST candidate still counts
        // as attempted-all, so `[A(429→over), B(auth→stop)]` is correctly
        // all-gated when B is the only candidate left). A terminal failure no
        // longer `Stop`s (gh#196): it skips its own router and walks on, so a
        // same-router remainder is dead-router-skipped — walked, not un-attempted.
        let attempted_all = attempts.len() + terminal_skips == max_attempts;
        let gated = if attempted_all {
            super::exhaustion::all_gated_error(&result.skipped, &contributions)
        } else {
            None
        };

        let errors = attempts
            .iter()
            .filter_map(|a| {
                a.error
                    .as_ref()
                    .map(|e| format!("[{}:{}] {}", a.adapter, a.model, e))
            })
            .collect::<Vec<_>>()
            .join("; ");
        // A rejection is not an exhaustion (gh#239 S5): its own warn
        // already fired at the rejected attempt, and this generic line
        // would misdescribe a billed, answered call as a walk failure.
        if rejected.is_none() {
            tracing::warn!(
                attempts = attempts.len(),
                errors = %errors,
                "all attempts failed"
            );
        }

        // Best-effort record of the failed terminal call (observability + request
        // counting), attributed to the last attempted candidate — and its trace,
        // because a call that never reached a candidate is the one whose
        // explanation is hardest to reconstruct afterwards: the ledger row names
        // only the last error, `order` is what it WOULD have tried, and the
        // withheld list is the only record of what the gates refused. Both lists
        // are the walk's own outcome, not a response's — an exhausted walk has no
        // response to read them from (see [`TraceOutcome`]).
        // The failed call's attribution (gh#241 S7): the last
        // attempted candidate, found by the existing router-and-model
        // lookup, costed by the failure the walk captured. The row
        // below is its projection, so `err.attribution()` exists
        // exactly when a failed row was built.
        let failed_attribution = attempts.last().and_then(|last| {
            let candidate = result
                .all_candidates
                .iter()
                .find(|c| c.router == last.adapter && c.model == last.model)?;
            let facts = failure_facts.as_ref();
            let outcome = facts.map_or(
                super::attribution::Outcome::Failed(super::attribution::Billing::NotBilled),
                |f| f.outcome,
            );
            let presumption = facts.map_or_else(
                || {
                    super::util::hold_usd(
                        candidate,
                        super::util::estimate_input_tokens_pessimistic(&request.payload),
                        None,
                    )
                },
                |f| f.presumption,
            );
            let prior = facts.map_or(prior_charged_micros, |f| f.prior_charged_micros);
            let mut attribution = Box::new(super::attribution::attribute(
                call_id,
                candidate,
                &last.api_model_id,
                facts
                    .and_then(|f| f.usage.as_ref())
                    .or(last.tokens.as_ref()),
                outcome,
                presumption,
                prior,
            ));
            attribution.credential_source = last.credential_source;
            Some(attribution)
        });
        let failed_call = match (&failed_attribution, attempts.last()) {
            (Some(attribution), Some(last)) => Some(super::attribution::ledger_row(
                attribution,
                super::attribution::RowFacts {
                    request,
                    status: CallStatus::Failed,
                    error_type: last.error.clone(),
                    duration_ms: last.duration_ms,
                    fallback_sequence: last.sequence.saturating_sub(1),
                    credential_source: last.credential_source,
                    reservations: reservation.iter().map(|r| r.id).collect(),
                },
            )),
            _ => None,
        };
        // The exhaustion outcome is decided and its row (if any)
        // built: disarm before the write (gh#241 S15).
        abandon_guard.disarm();
        let mut row_accepted = false;
        if let Some(call) = &failed_call {
            row_accepted = self.record_call(call).await;
            self.record_trace(build_trace(
                call,
                &result,
                TraceOutcome {
                    status: TraceStatus::Failed,
                    attempts: &attempts,
                    // Nothing was served, so there is normally no cost to
                    // report: the walk's per-attempt costs stay on
                    // `attempts`, where a failed attempt's own `cost` is
                    // `None` too. A zero here would read as "free". A
                    // structured-output rejection (gh#239 S5) is the one
                    // exception: the provider billed the refused reply,
                    // so its cost is the trace's actual cost.
                    estimated_cost: None,
                    actual_cost: rejected.as_ref().and_then(|r| r.attribution.cost.clone()),
                    routing: result.decision.clone(),
                },
                request.correlation_id.as_deref(),
            ))
            .await;
        }
        // End the reservation by the settlement rule (gh#241 S13):
        // recorded row → commit; refused write → hold left to expire;
        // no attempt ever ran → roll back.
        super::settle_quota(
            &self.store,
            &reservation,
            failed_call.as_ref(),
            row_accepted,
        )
        .await;

        // A held rejection (gh#239 S5) is the terminal error: its row
        // and trace are recorded above through the same builder as any
        // exhaustion, and it returns ahead of the gated/failure
        // construction below.
        if let Some(rejection) = rejected {
            return Err(GatewayError::StructuredOutputInvalid(rejection));
        }

        // SP-OPS-1.3: carry the retryability the walk already classified, instead of
        // discarding it. `HardFailure` is the non-limit class (5xx / network /
        // unclassified) — the one that may clear on its own. Without any, exhaustion was
        // reached the OTHER way: every candidate is gated (a terminal limit
        // dead-routers its router and the remainder is skipped, gh#196), so
        // `gated` is `Some(AllGated)` here and `retryable` never reaches the
        // `AllAttemptsFailed` below — and waiting cannot fix that. Computed from
        // `contributions` rather than sniffed
        // from `errors`, so a provider rewording a message cannot change the verdict.
        // `InputRejected` contributions are not `HardFailure` (SP-DEC-3 D5): an
        // exhaustion made only of them is `retryable: false`.
        let retryable = contributions
            .iter()
            .any(|c| matches!(c, super::exhaustion::GateContribution::HardFailure));

        let attempt_count = attempts.len();
        let err = match gated {
            Some(g) => super::attribution::attach(g, attempts, failed_attribution),
            None => super::attribution::attach(
                GatewayError::AllAttemptsFailed {
                    attempts: attempt_count,
                    errors,
                    attempts_detail: Vec::new(),
                    retryable,
                    attribution: None,
                },
                attempts,
                failed_attribution,
            ),
        };
        Err(err)
    }

    /// Run one per-attempt step of the fallback-chain walk against a single
    /// resolved `candidate`: dispatch the request, then either return the
    /// successful response (filling cost and recording the terminal call), reject
    /// a contract-violating reply (gh#239 S5, `StepOutcome::Rejected`), or
    /// record a failed [`Attempt`] and signal whether `execute` should fall back
    /// to the next candidate or stop. Pushes each attempt onto `attempts` in the
    /// same order/content the inline loop did. The per-attempt seam a later plan
    /// extends.
    ///
    /// `StepOutcome::Done` carries the row a successful attempt persisted, because
    /// `execute` — not this function — writes the call's trace: the trace needs the
    /// routing decision, which does not exist until the walk is over (see
    /// [`build_trace`]).
    #[tracing::instrument(
        skip(self, request, candidate, attempts, contributions, call_id, prior_charged_micros, failure_facts, contract, reservation_ids, abandon),
        fields(
            sequence,
            router = %candidate.router,
            model = %candidate.model,
            correlation_id = request.correlation_id.as_deref().unwrap_or("")
        )
    )]
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn attempt_candidate(
        &self,
        request: &InferenceRequest,
        candidate: &SelectedModel,
        sequence: u8,
        fallback_triggers: &[FallbackTrigger],
        attempts: &mut Vec<Attempt>,
        contributions: &mut Vec<super::exhaustion::GateContribution>,
        call_id: Uuid,
        prior_charged_micros: &mut u64,
        failure_facts: &mut Option<super::attribution::FailureFacts>,
        contract: Option<&crate::structured::OutputContract>,
        reservation_ids: Vec<Uuid>,
        abandon: &super::attribution::AbandonGuard,
    ) -> StepOutcome {
        let start = Instant::now();

        tracing::debug!(
            sequence,
            adapter = %candidate.router,
            model = %candidate.model,
            "attempting candidate"
        );

        // The model sent is always the selected candidate's resolved
        // `api_model_id` — the one selection priced and the attempt records —
        // never `request.model`. On a direct request that field is the registry
        // key selection resolved the candidate FROM; beside a chain it is refused
        // before the walk (`engine::util::validate_model_pin`).
        let model = Some(candidate.api_model_id.clone());
        let endpoint = candidate.endpoint_key();
        // What this attempt presents: the router's own credential, or the
        // caller's when the request carries one for this router (gh#240). A
        // tenant-aware consumer resolves the caller's key and sends it with the
        // request, so the engine stays tenant-agnostic. An attempt that cannot
        // be given a credential fails like any other and is recorded below.
        let auth = super::credential::AttemptAuth::resolve(request, candidate);
        // Whose credential that is, for the attempt and the ledger row. `None`
        // only when the attempt was refused before it had one.
        let credential_source = auth.as_ref().ok().map(|auth| auth.source());
        abandon.note_credential_source(credential_source);
        let outcome = match auth {
            Err(e) => Some(Err(e)),
            // Dispatch by capability to the matching registry map + typed
            // method. `None` means no adapter is registered for this
            // router+capability — handled the same as the legacy
            // no-adapter-registered path below. A 401 on a bearer-marked router
            // comes back as `TokenExpired` (gh#36), so nothing below records or
            // classifies it as a bad key. A per-request deadline (gh#96) bounds
            // the attempt: an overrun ends as GatewayError::Timeout and walks
            // the chain like any timeout.
            Ok(auth) => match request.timeout_ms {
                Some(ms) => {
                    let fut = self.dispatch_capability(request, &candidate.router, model, &auth);
                    match tokio::time::timeout(std::time::Duration::from_millis(ms), fut).await {
                        Ok(o) => o,
                        Err(_) => Some(Err(GatewayError::Timeout {
                            adapter: candidate.router.clone(),
                            model: candidate.model.clone(),
                            duration_ms: ms,
                        })),
                    }
                }
                None => {
                    self.dispatch_capability(request, &candidate.router, model, &auth)
                        .await
                }
            },
        };

        let outcome = match outcome {
            Some(o) => o,
            None => {
                tracing::warn!(
                    sequence,
                    adapter = %candidate.router,
                    model = %candidate.model,
                    will_fall_back = true,
                    "no adapter registered for router; trying next candidate"
                );
                attempts.push(Attempt {
                    sequence,
                    adapter: candidate.router.clone(),
                    model: candidate.model.clone(),
                    api_model_id: candidate.api_model_id.clone(),
                    status: AttemptStatus::Failed,
                    duration_ms: start.elapsed().as_millis() as u64,
                    tokens: None,
                    cost: None,
                    error: Some(format!(
                        "no adapter registered for router '{}'",
                        candidate.router
                    )),
                    fallback_triggered: false,
                    location: Some(candidate_location(candidate)),
                    credential_source,
                });
                // A missing adapter is a hard/structural failure, not a gate — so
                // it vetoes all-gated (`[A(no adapter), B(locked)]` ⇒
                // AllAttemptsFailed, not AllGated).
                contributions.push(super::exhaustion::GateContribution::HardFailure);
                return StepOutcome::FallBack;
            }
        };

        match outcome {
            Ok(mut response) => {
                let duration_ms = start.elapsed().as_millis() as u64;
                let output_tokens = response.usage.as_ref().map(|u| u.output_tokens);
                let _ = self.record_outcome(&crate::gates::AttemptOutcome {
                    endpoint: &endpoint,
                    router: &candidate.router,
                    success: true,
                    error: None,
                    duration_ms,
                    output_tokens,
                    phase: crate::gates::AttemptPhase::Complete,
                });

                // Fill cost through the one costing rule (gh#241 S5):
                // the pre-call estimate from selection, and the actual
                // cost — `Some` for a flat-priced usage-less call, `None`
                // when the cost is unknown (Unmetered/Unpriced).
                response.estimated_cost = candidate.cost_estimate.clone();
                let presumption = super::util::hold_usd(
                    candidate,
                    super::util::estimate_input_tokens_pessimistic(&request.payload),
                    None,
                );
                let mut attribution = Box::new(super::attribution::attribute(
                    call_id,
                    candidate,
                    &candidate.api_model_id,
                    response.usage.as_ref(),
                    super::attribution::Outcome::Served,
                    presumption,
                    *prior_charged_micros,
                ));
                attribution.credential_source = credential_source;
                response.actual_cost = attribution.cost.clone();

                // Output-contract enforcement (gh#239 S5): after the
                // healthy-endpoint recording and the cost fill above,
                // a reply to a `response_format` request is validated
                // unless it is a degraded placeholder (`success:
                // false`) or an intermediate tool turn (§4.1). A
                // violation is terminal — the provider billed this
                // generation, so the rejection carries its attribution
                // and the walk never falls back to a second billed
                // attempt. The rejected attempt's tokens and cost are
                // what the exhaustion path builds the failed row from,
                // so the two attributions are built with the same
                // inputs and cannot disagree.
                if let Some(contract) = contract
                    && response.success
                    && !is_tool_turn(request, &response)
                    && let Err(failure) =
                        contract.check(response.content.as_deref(), response.finish_reason)
                {
                    let kind = match &failure {
                        StructuredOutputFailure::Empty => "empty",
                        StructuredOutputFailure::Truncated => "truncated",
                        StructuredOutputFailure::NotJson { .. } => "not_json",
                        StructuredOutputFailure::SchemaMismatch { .. } => "schema_mismatch",
                        // `#[non_exhaustive]`: a future failure kind
                        // logs as `other` until it earns a token here.
                        _ => "other",
                    };
                    tracing::warn!(
                        sequence,
                        adapter = %candidate.router,
                        model = %candidate.model,
                        api_model_id = %candidate.api_model_id,
                        kind,
                        "structured output rejected; not falling back"
                    );
                    let mut rejection_attribution = Box::new(super::attribution::attribute(
                        call_id,
                        candidate,
                        &candidate.api_model_id,
                        response.usage.as_ref(),
                        super::attribution::Outcome::Failed(super::attribution::Billing::NotBilled),
                        presumption,
                        *prior_charged_micros,
                    ));
                    rejection_attribution.credential_source = credential_source;
                    attempts.push(Attempt {
                        sequence,
                        adapter: candidate.router.clone(),
                        model: candidate.model.clone(),
                        api_model_id: candidate.api_model_id.clone(),
                        status: AttemptStatus::Failed,
                        duration_ms,
                        tokens: response.usage.clone(),
                        cost: rejection_attribution.cost.as_ref().map(|c| c.total_cost),
                        error: Some(format!("structured_output_invalid: {failure}")),
                        fallback_triggered: false,
                        location: Some(candidate_location(candidate)),
                        credential_source,
                    });
                    return StepOutcome::Rejected(Box::new(
                        crate::types::error::StructuredOutputRejection::new(
                            candidate.router.clone(),
                            candidate.model.clone(),
                            candidate.api_model_id.clone(),
                            failure,
                            response.finish_reason,
                            rejection_attribution,
                            // Clone, not take: the walk's `attempts`
                            // still carries this attempt for the
                            // exhaustion path below, which builds the
                            // failed row from its last entry.
                            attempts.clone(),
                        ),
                    ));
                }

                let cost = response.actual_cost.as_ref().map(|c| c.total_cost);
                tracing::info!(
                    sequence,
                    adapter = %candidate.router,
                    model = %candidate.model,
                    duration_ms,
                    cost = ?cost,
                    "inference succeeded"
                );

                attempts.push(Attempt {
                    sequence,
                    adapter: candidate.router.clone(),
                    model: candidate.model.clone(),
                    api_model_id: candidate.api_model_id.clone(),
                    status: AttemptStatus::Success,
                    duration_ms,
                    tokens: response.usage.clone(),
                    cost,
                    error: None,
                    fallback_triggered: false,
                    location: Some(candidate_location(candidate)),
                    credential_source,
                });

                response.attempts = std::mem::take(attempts);
                response.model = Some(candidate.model.clone());

                // Best-effort record of the successful terminal call so
                // burn-rate/spend (and, on the AUTH track, quota) have data.
                // The row is a projection of the attribution (gh#241
                // S6b): `attribution.rs::ledger_row` is the only place
                // the engine builds one, so row and response cannot
                // disagree about cost, basis or charge.
                let call = super::attribution::ledger_row(
                    &attribution,
                    super::attribution::RowFacts {
                        request,
                        status: CallStatus::Success,
                        error_type: None,
                        duration_ms,
                        fallback_sequence: sequence.saturating_sub(1),
                        credential_source,
                        reservations: reservation_ids.clone(),
                    },
                );
                // Outcome decided, row built: disarm BEFORE awaiting
                // the write, so a drop mid-write cannot write a
                // second (abandoned) row (gh#241 S15).
                abandon.disarm();
                let accepted = self.record_call(&call).await;
                response.attribution = Some(attribution);

                // The row rides the outcome so `execute` can link this call's trace
                // to it — see the variant's own note.
                StepOutcome::Done(Box::new((response, call, accepted)))
            }
            Err(err) => {
                let duration_ms = start.elapsed().as_millis() as u64;
                // Capture the instant the recorder pipeline just wrote (for a
                // recoverable limit that locked this endpoint) so the exhaustion
                // aggregation can attribute a timed resume to this attempt.
                // An `InputRejected` reaches no recorder and writes nothing
                // (`dispatch_outcome`, SP-DEC-3 D5); `classify` is `None` for it, so
                // `should_trigger_fallback` (always `true` for it) decides the walk.
                let written_until = self.record_outcome(&crate::gates::AttemptOutcome {
                    endpoint: &endpoint,
                    router: &candidate.router,
                    success: false,
                    error: Some(&err),
                    duration_ms,
                    output_tokens: None,
                    phase: crate::gates::AttemptPhase::Complete,
                });

                // Classify drives the in-flight fallover so the walk and the next-request
                // lockout agree (design §3.1): a recoverable provider limit (429 / 403-quota)
                // falls over on THIS request; a terminal one (401 / credits) is scoped to
                // this candidate's router (gh#196) — same-router candidates are skipped and
                // other-router candidates are tried; a non-limit error keeps the configured
                // trigger semantics.
                let classification = crate::gates::lockout::classify(&err);
                let should_fallback = match classification {
                    Some(reason) => reason.is_recoverable(),
                    None => err.should_trigger_fallback(fallback_triggers),
                };
                // `Some` exactly when `classify` returned a terminal reason: the
                // walk continues, but this router's remaining candidates are
                // dead (the credential behind the router) and skipped un-attempted.
                let terminal_reason = match classification {
                    Some(reason) if reason.is_terminal() => Some(reason),
                    _ => None,
                };
                let will_fall_back = should_fallback || terminal_reason.is_some();

                tracing::warn!(
                    sequence,
                    adapter = %candidate.router,
                    model = %candidate.model,
                    duration_ms,
                    error = %err,
                    will_fall_back,
                    "inference attempt failed"
                );

                // Cost this attempt through the one costing rule
                // (gh#241 S6b): a served-then-rejected response
                // (InputRejected holding its usage, S3e) keeps the
                // tokens and cost it was billed; an outcome-unknown
                // failure charges its presumption into the call's
                // running total for the terminal row.
                let presumption = super::util::hold_usd(
                    candidate,
                    super::util::estimate_input_tokens_pessimistic(&request.payload),
                    None,
                );
                let attempt_usage = match &err {
                    GatewayError::InputRejected { usage, .. } => usage.clone(),
                    _ => None,
                };
                let outcome =
                    super::attribution::Outcome::Failed(super::attribution::billing_of(&err));
                let (attempt_cost, _basis, attempt_charged) = super::attribution::cost_of(
                    candidate.model_config.pricing.as_ref(),
                    attempt_usage.as_ref(),
                    outcome,
                    presumption,
                );
                *failure_facts = Some(super::attribution::FailureFacts {
                    outcome,
                    usage: attempt_usage.clone(),
                    presumption,
                    prior_charged_micros: *prior_charged_micros,
                });
                *prior_charged_micros = prior_charged_micros.saturating_add(attempt_charged);

                attempts.push(Attempt {
                    sequence,
                    adapter: candidate.router.clone(),
                    model: candidate.model.clone(),
                    api_model_id: candidate.api_model_id.clone(),
                    status: AttemptStatus::Failed,
                    duration_ms,
                    tokens: attempt_usage,
                    cost: attempt_cost.map(|c| c.total_cost),
                    error: Some(err.to_string()),
                    fallback_triggered: will_fall_back,
                    location: Some(candidate_location(candidate)),
                    credential_source,
                });
                contributions.push(super::exhaustion::contribution_for(&err, written_until));

                if should_fallback {
                    StepOutcome::FallBack
                } else if let Some(reason) = terminal_reason {
                    StepOutcome::DeadRouter {
                        router: candidate.router.clone(),
                        reason,
                    }
                } else {
                    StepOutcome::Stop
                }
            }
        }
    }
}

/// What a call's own record contributes to its trace, beyond the selection detail
/// [`build_trace`] reads from `result`.
///
/// Two callers, and they cannot share one value: a served call has an
/// [`InferenceResponse`] (its attempts, its costs, the routing decision attached to
/// it), while an exhausted walk has attempts and the order it was handed but **no
/// response at all**. Reusing one builder over a fabricated response would put a
/// zero next to `TraceStatus::Failed` — "this failed call cost $0.00" — and invite a
/// reader to trust the rest of its fields.
struct TraceOutcome<'a> {
    /// Whether a candidate answered. The trace's own statement, and the reader's
    /// first question: a failed trace is the only one whose `attempts` are all
    /// failures.
    status: TraceStatus,
    /// Every step the walk took, in order — the record "what did it try" as
    /// opposed to `routing.order`'s "what would it try".
    attempts: &'a [Attempt],
    /// The pre-call estimate selection priced, when a response carried one.
    estimated_cost: Option<CostEstimate>,
    /// What the provider actually charged. `None` for an exhausted walk: nothing
    /// was served, so there is no cost — not a zero cost.
    actual_cost: Option<Cost>,
    /// The order selection handed the walk. `None` when no strategy ran (a direct
    /// router+model call orders nothing); kept `None` rather than invented, because
    /// a `Some` here claims a strategy made a decision about this call.
    routing: Option<RoutingDecision>,
}

/// Where a candidate's attempt ran (gh#37): the chain entry's plane. Region is
/// `None` — no config surface carries one yet; the field exists so a future
/// region-aware routing can fill it without another trace migration.
/// Whether `response` is an intermediate tool turn the output
/// contract must not validate (gh#239 §4.1): the request declared at
/// least one tool, `tool_choice` is not `Some(ToolChoice::None)`, and
/// the reply carries tool calls. Every other reply to a contract
/// request is checked — including a tool-call reply to a request
/// that declared no tools, which then fails as `Empty` for want of
/// text content.
fn is_tool_turn(request: &InferenceRequest, response: &InferenceResponse) -> bool {
    if response.tool_calls.is_empty() {
        return false;
    }
    matches!(
        &request.payload,
        crate::types::request::Payload::Chat {
            tools,
            tool_choice,
            ..
        } if !tools.is_empty()
            && *tool_choice != Some(crate::types::request::ToolChoice::None)
    )
}

fn candidate_location(candidate: &SelectedModel) -> ExecutionLocation {
    ExecutionLocation {
        plane: candidate.plane,
        region: None,
    }
}

/// Snapshot one recorded call as an [`ExecutionTrace`], linked to the ledger row
/// `call` names.
///
/// **The production writer `ExecutionTrace` did not have.** Every field of that
/// struct was previously unfilled because nothing in the workspace built one
/// outside a test helper; SP-ROUTE-1 shipped `ExecutionTrace::routing` as forward
/// provision and said so. The engine is the only place that can fill it: the
/// `candidates` and `skipped` lists are selection's own detail (a store decorator
/// and an API route both never see them), and `routing` is the decision `execute`
/// attaches to the response immediately before calling this — which is what makes
/// the ranking's CATEGORY and REVISION durable per call rather than only in a boot
/// log.
///
/// Called for BOTH outcomes a walk can reach: a served candidate, and an exhausted
/// chain. A failed call is not a lesser trace — it is the one where the order and
/// the attempts are all a reader has, since there is no winner to ask about.
///
/// `request_id` is the call's own id, matching the API's
/// `routes::chat::build_trace`: this describes deliberately the same call the
/// sibling ledger row records, not a second event. The two are linked explicitly
/// by `inference_call_id` for the readers that walk from a call to its trace.
fn build_trace(
    call: &InferenceCall,
    result: &SelectionResult,
    outcome: TraceOutcome<'_>,
    correlation_id: Option<&str>,
) -> StoredTrace {
    let created_at = call.recorded_at;
    let trace = ExecutionTrace {
        // Caller's id when set (gh#106: links the trace back to the
        // orchestrator run/effect), else the ledger row's own id.
        request_id: correlation_id
            .map(|s| s.to_string())
            .unwrap_or_else(|| call.id.to_string()),
        capability: call.capability.clone(),
        status: outcome.status,
        // The call's own figure rather than a second measurement, so the trace and
        // the row it describes cannot disagree about how long the call took.
        duration_ms: call.duration_ms,
        candidates: result
            .all_candidates
            .iter()
            .map(|c| CandidateInfo {
                model: c.model.clone(),
                router: c.router.clone(),
                priority: c.priority,
            })
            .collect(),
        skipped: result
            .skipped
            .iter()
            .map(|s| SkippedInfo {
                model: s.model.clone(),
                router: s.router.clone(),
                reason: s.reason.to_string(),
            })
            .collect(),
        attempts: outcome.attempts.to_vec(),
        estimated_cost: outcome.estimated_cost,
        actual_cost: outcome.actual_cost,
        // PROPAGATE, never default: this is the field's whole reason to exist.
        routing: outcome.routing,
        // Where the call was served (gh#37): the successful attempt's
        // location, so the ledger names one plane even when the chain spanned
        // both. Per-step truth stays on `attempts`.
        location: outcome
            .attempts
            .iter()
            .find(|a| a.status == AttemptStatus::Success)
            .and_then(|a| a.location.clone()),
        created_at,
    };
    StoredTrace {
        id: Uuid::new_v4(),
        inference_call_id: Some(call.id),
        trace,
        created_at,
    }
}
