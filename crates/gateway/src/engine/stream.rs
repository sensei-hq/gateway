use super::*;

impl super::Gateway {
    /// Execute an inference request as a token stream.
    ///
    /// The streaming analogue of [`Gateway::execute`]. Reuses the same
    /// selection + candidate-walk + circuit-breaker machinery, but forwards
    /// the chosen adapter's [`ChatModel::chat_stream`](crate::adapters::ChatModel::chat_stream)
    /// output as a sequence of [`StreamEvent`]s rather than assembling a
    /// single [`InferenceResponse`].
    ///
    /// # Setup errors (returned before any stream)
    /// - [`GatewayError::NotConfigured`] — the config is empty.
    /// - [`GatewayError::Unsupported`] — the capability is not a chat
    ///   capability. Only [`Capability::TextChat`] / [`Capability::TextComplete`]
    ///   stream.
    /// - [`GatewayError::InvalidRequest`] — the request fails one of the checks
    ///   `execute` also runs before selection: a malformed decision payload,
    ///   a payload that is not a chat payload, two orderings, or a chain beside
    ///   a model with no router.
    /// - [`GatewayError::NoCandidates`] — selection yielded nothing.
    ///
    /// # Fallback semantics
    /// Fallback is **pre-first-byte only**. Candidates are walked in order; a
    /// candidate whose `chat_stream` fails at setup (or whose router has no
    /// registered adapter) is skipped to the next candidate when the chain's
    /// `fallback_triggers` allow it, and a [`StreamEvent::ProviderSwitch`] is
    /// emitted ahead of the next candidate's output so the consumer observes
    /// the switch. A terminal limit (401 / credits, gh#196) is scoped to its
    /// router: same-router candidates are skipped un-attempted and
    /// other-router candidates are still tried. Once a candidate begins
    /// streaming, an error mid-stream is surfaced as a terminal
    /// [`StreamEvent::Error`] and the stream stops — no mid-stream fallback,
    /// since bytes have already been sent.
    ///
    /// # Terminal events
    /// A successful candidate ends with a [`StreamEvent::Done`] carrying the
    /// resolved model, the accumulated [`TokenUsage`], and the dollar cost
    /// (`usage × pricing`, or `0.0` when the model has no pricing). If **every**
    /// candidate fails at setup, the stream emits any accrued `ProviderSwitch`
    /// history followed by a terminal [`StreamEvent::Error`] describing the
    /// exhaustion (rather than returning `Err`), so the caller still observes
    /// the fallback trail.
    #[tracing::instrument(
        skip(self, request),
        fields(
            capability = ?request.capability,
            chain = ?request.chain,
            correlation_id = request.correlation_id.as_deref().unwrap_or("")
        )
    )]
    pub async fn execute_stream(
        &self,
        request: &InferenceRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send>>, GatewayError>
    {
        use futures::StreamExt;

        // 1. Clone config from RwLock.
        let config = self.config.read().await.clone();
        if config.routers.is_empty() && config.models.is_empty() && config.chains.is_empty() {
            return Err(GatewayError::NotConfigured);
        }

        // 2. Only chat capabilities stream.
        if !matches!(
            request.capability,
            Capability::TextChat | Capability::TextComplete
        ) {
            return Err(GatewayError::Unsupported {
                adapter: "gateway".to_string(),
                what: "streaming (chat capabilities only)".to_string(),
            });
        }

        // The same request checks `execute` runs, in the same order and before a
        // stream exists: a request must not be judged differently depending on
        // the entry point (`engine::util::preflight`).
        super::util::preflight(&config, request)?;
        // Enforceability before selection (gh#241 S14), mirroring
        // `execute`: unenforceable limits refuse before selection.
        let _ = self.preflight_limits(&config, request)?;

        // Compile the output contract beside preflight (gh#239 S7): a
        // compile failure is this function's `Err`, before a stream
        // exists and before anything is reserved — the streaming twin
        // of `execute`'s S5 compile.
        let contract = crate::structured::OutputContract::for_payload(&request.payload)?;

        // 3. Build SelectionCriteria from request — the ONE construction site
        // (shared with `execute` and the `selected_pricing` probe). Streaming
        // is where an unfit candidate is worst: the provider's 400 arrives
        // after the caller has already committed to a stream, whereas
        // `execute` can still return an error. Parity pinned by
        // `tests::execute_stream_gates_on_the_context_window_like_execute`.
        let input_tokens = estimate_input_tokens(&request.payload);
        let criteria = Self::selection_criteria_for(request);

        // 4. Select all candidates.
        let svc = self.selection_service(&config);
        let mut result = svc.select_all(&criteria);
        Self::withhold_unpriced(&mut result, &config, request);

        // No candidates? If every skip was a gate (health-lock / cooling /
        // breaker-open / model-lockout / over-budget / over-context-window) this is an
        // `AllGated` rather than a bare `NoCandidates` — a durable pause when any of
        // those gates is TIMED, a human-action failure when all are terminal. Mirrors
        // `execute`'s selection-empty branch. Only an all-structural (misconfig /
        // wrong-capability) selection stays `NoCandidates`.
        if result.all_candidates.is_empty() {
            tracing::warn!("no candidates available for streaming request");
            if let Some(gated) = super::exhaustion::all_gated_error(&result.skipped, &[]) {
                return Err(gated);
            }
            // Same diagnostics as `execute`'s selection-empty branch — a
            // caller's routing filter must be as visible on the streaming
            // entry point as on the unary one.
            return Err(GatewayError::NoCandidates {
                capability: request.capability.clone(),
                skipped: super::exhaustion::render_skipped(&result.skipped),
            });
        }

        // Quota pre-flight (AUTH): reserve this call's capacity — a setup
        // error returned before any stream. The reservation moves into the
        // stream below and is ended (`commit_quota` once a terminal row is
        // recorded, `release_quota` when none is), mirroring `execute`.
        let attemptable: &[crate::selection::SelectedModel] = if request.allow_fallback {
            &result.all_candidates
        } else {
            &result.all_candidates[..1]
        };
        let reservation = self
            .reserve_quota(&config, request, input_tokens, attemptable)
            .await?;

        // Abandon settlement (gh#241 S15): created beside the
        // reservation, moved into the stream; dropping the stream
        // mid-flight drops the guard, which settles the in-flight
        // candidate as a row (or releases when idle).
        let abandon_guard =
            super::attribution::AbandonGuard::new(self.store.clone(), reservation.clone());

        // Owned state moved into the stream (it must be `'static`).
        // Move the selection-skips out for the `'static` closure — consumed only
        // at stream-exhaustion to decide `AllGated` vs a plain terminal error
        // (distinct field from `all_candidates`, so this partial move is fine).
        let skipped_owned: Vec<crate::selection::SkippedCandidate> = result.skipped;
        // Per-attempt gate contributions, aggregated at exhaustion into `AllGated`
        // (a recoverable limit that just locked its endpoint contributes a timed
        // resume instant; a terminal one a human-action; a hard fault vetoes
        // all-gated). Mirrors `execute`'s `contributions`; lives across loop
        // iterations, so it is declared here and moved into the stream closure.
        let mut contributions: Vec<super::exhaustion::GateContribution> = Vec::new();
        // Fallback disabled ⇒ keep only the primary candidate, so `has_more`
        // is always false downstream and no ProviderSwitch/step-down can fire.
        let mut candidates = result.all_candidates;
        if !request.allow_fallback {
            candidates.truncate(1);
        }
        let fallback_triggers = result
            .chain
            .as_ref()
            .map(|c| c.fallback_triggers.clone())
            .unwrap_or_default();
        // The explanation for the order the walk below is about to follow,
        // moved out for the `'static` generator like the pieces above it and
        // attached to the terminal `Done`. `execute` puts this very value on
        // `InferenceResponse::routing`; a streaming caller had nowhere to read
        // it from, so a streamed request routed correctly and could not say
        // why.
        //
        // MOVED, never rebuilt at the attachment site. The generator has
        // `candidates` in scope and could reconstruct something that looks
        // right — SP-ROUTE-1 Task 11 shipped exactly that on the unary path and
        // it survived the whole suite — but `reliability` and `weight` are read
        // from a LIVE performance window inside the strategy, and
        // `strategy::order_group` says outright that a second read is not
        // guaranteed to return what the first one did. A rebuilt decision is a
        // plausible story about the routing rather than a record of it. Pinned
        // by `tests::the_streamed_decision_matches_what_execute_reports`.
        let decision = result.decision;
        let adapters = self.adapters.clone();
        let recorders = self.recorders.clone();
        let store = self.store.clone();
        // The chunk redactor rides into the `'static` stream (it must be
        // applied per chunk inside the walker, before each yield).
        let stream_redactor = self.stream_redactor.clone();
        // The pre-flight `reservation` rides into the `'static` stream so it
        // can be ended at the terminal record sites (see `commit_quota`).
        let request = request.clone();

        let stream = async_stream::stream! {
            // `ProviderSwitch` events accrued from pre-first-byte fallbacks,
            // flushed ahead of the successful candidate's chunks (or ahead of
            // a terminal `Error` when every candidate fails at setup).
            let mut pending_switches: Vec<StreamEvent> = Vec::new();
            let total = candidates.len();
            // Routers a terminal failure (401 / credits) has just shown to need a
            // human — the credential behind each is dead (gh#196). A later
            // candidate on one of these routers is skipped without being attempted
            // (it would fail on the same credential); a candidate on any OTHER
            // router keeps going — its credential is untouched by the failure.
            // Mirrors `execute`'s `dead_routers`. Maps router → the remedy the
            // terminal failure named, so each skip contributes the same gate as
            // the failure behind it.
            let mut dead_routers: std::collections::HashMap<
                String,
                crate::types::error::HumanAction,
            > = std::collections::HashMap::new();
            // The most recent setup failure's code/message, for the terminal
            // event when the walk ends on a dead-router skip of the last
            // candidate (no setup failure then falls through to the in-loop
            // exhaustion branch, whose code/message this reproduces).
            let mut last_fail_code = String::new();
            let mut last_fail_message = String::new();

            // One attribution identity per call (gh#241 S8), whether
            // or not a store is attached; setup failures charge their
            // presumption into the running total the terminal
            // attribution (or its failed row) carries.
            let call_id = Uuid::new_v4();
            let mut prior_charged_micros: u64 = 0;

            for (idx, candidate) in candidates.iter().enumerate() {
                let has_more = idx + 1 < total;
                if let Some(action) = dead_routers.get(&candidate.router) {
                    tracing::debug!(
                        adapter = %candidate.router,
                        model = %candidate.model,
                        "candidate on a terminally-failed router; skipping without attempting"
                    );
                    contributions.push(super::exhaustion::GateContribution::Terminal(*action));
                    continue;
                }
                let endpoint = candidate.endpoint_key();
                // Wall time for THIS candidate's setup/acquisition attempt — not
                // the time to stream to completion (Task 5's job). No tokens
                // exist yet at either dispatch point below, pre- or post-first-byte.
                let attempt_start = Instant::now();

                // The outbound model, exactly as in `execute`: always the
                // candidate's resolved `api_model_id`, never `request.model`.
                let model = Some(candidate.api_model_id.clone());

                // Attempt to obtain a stream for this candidate. Two pre-first-byte
                // failure modes: no adapter registered (always skip to next), or a
                // `chat_stream`/build error (skip only when triggers allow).
                let mut got_stream = None;
                let mut fail_code = String::new();
                let mut fail_message = String::new();
                let mut fail_should_fallback = false;
                // The terminal reason when this setup failure classifies as a
                // terminal limit (401 / credits): the failure dead-routers this
                // candidate's router (gh#196) rather than stopping the walk.
                let mut fail_terminal: Option<crate::gates::lockout::LockReason> = None;
                // The real setup `GatewayError`, retained so it reaches the
                // recorder sinks (cooldown / lockout) and drives exhaustion
                // aggregation. `None` for the no-adapter arm (not a provider
                // fault) — previously the error's string projections were kept
                // but the error itself was dropped, so a stream-setup failure
                // never cooled/locked its router/endpoint.
                let mut fail_error: Option<GatewayError> = None;

                // What this attempt presents, resolved exactly as in `execute`
                // (gh#240): the router's own credential, or the caller's in the
                // slot the router's kind calls for. Resolved before anything
                // can fail, as `execute` does, so that every row this
                // candidate ends in names the same source a unary attempt
                // would: `None` only when the attempt was refused before it
                // had a credential.
                let auth = super::credential::AttemptAuth::resolve(&request, candidate);
                let credential_source = auth.as_ref().ok().map(|auth| auth.source());

                match adapters.chat(&candidate.router).await {
                    None => {
                        fail_code = "no_adapter".to_string();
                        fail_message =
                            format!("no adapter registered for router '{}'", candidate.router);
                        // A missing adapter is not a provider fault; skip to the
                        // next candidate unconditionally (mirrors `execute`).
                        fail_should_fallback = true;
                    }
                    Some(m) => match crate::dispatch::to_chat_request(&request, model) {
                        Err(e) => {
                            fail_code = stream_error_code(&e);
                            fail_message = e.to_string();
                            // Classify-first fallover, identical to `execute` (§3.1):
                            // a recoverable provider limit demotes on THIS request;
                            // a terminal one dead-routers its router (gh#196) and
                            // walks on; a non-limit error keeps the configured
                            // trigger semantics.
                            let classification = crate::gates::lockout::classify(&e);
                            fail_should_fallback = match classification {
                                Some(reason) => reason.is_recoverable(),
                                None => e.should_trigger_fallback(&fallback_triggers),
                            };
                            fail_terminal = match classification {
                                Some(reason) if reason.is_terminal() => Some(reason),
                                _ => None,
                            };
                            fail_error = Some(e);
                        }
                        Ok(chat_req) => {
                            // A 401 on a bearer-marked router comes back as
                            // `TokenExpired` (gh#36), which neither locks nor
                            // falls over.
                            let opened = match auth {
                                Ok(auth) => {
                                    super::dispatch::dispatch_chat_stream(&*m, &auth, &chat_req)
                                        .await
                                }
                                Err(e) => Err(e),
                            };
                            match opened {
                                Ok(s) => got_stream = Some(s),
                                Err(e) => {
                                    fail_code = stream_error_code(&e);
                                    fail_message = e.to_string();
                                    // Classify-first fallover, identical to
                                    // `execute` (§3.1): a recoverable limit demotes
                                    // here; a terminal one dead-routers its router
                                    // (gh#196) and the walk continues.
                                    let classification = crate::gates::lockout::classify(&e);
                                    fail_should_fallback = match classification {
                                        Some(reason) => reason.is_recoverable(),
                                        None => e.should_trigger_fallback(&fallback_triggers),
                                    };
                                    fail_terminal = match classification {
                                        Some(reason) if reason.is_terminal() => Some(reason),
                                        _ => None,
                                    };
                                    fail_error = Some(e);
                                }
                            }
                        }
                    },
                }

                if let Some(mut inner) = got_stream {
                    // A candidate produced a stream: commit to it. Phase
                    // `StreamAcquired` — this is a latency-only observation
                    // (time-to-first-response), NOT the verdict: the completion
                    // outcome for this same attempt always follows, and Task 5
                    // is what dispatches it.
                    let _ = super::dispatch_outcome(
                        &recorders,
                        &crate::gates::AttemptOutcome {
                            endpoint: &endpoint,
                            router: &candidate.router,
                            success: true,
                            error: None,
                            duration_ms: attempt_start.elapsed().as_millis() as u64,
                            output_tokens: None,
                            phase: crate::gates::AttemptPhase::StreamAcquired,
                        },
                    );
                    let stream_start = Instant::now();

                    tracing::debug!(adapter = %candidate.router, model = %candidate.model, "streaming candidate");
                    // Output-contract hold (gh#239 S7): with a contract,
                    // would-be chunks are held — redacted exactly as
                    // today — instead of yielded, and the accrued
                    // ProviderSwitch events are held with them, so a
                    // rejection (or a mid-stream fault) drops everything
                    // and the consumer sees no content and no switch.
                    // Each chunk's PRE-redaction content feeds a
                    // validation buffer that never leaves this generator.
                    let holding = contract.is_some();
                    let mut held: Vec<StreamEvent> = Vec::new();
                    let mut validation_buffer = String::new();
                    let mut saw_tool_calls = false;
                    let mut last_finish_token: Option<String> = None;
                    if holding {
                        held.append(&mut pending_switches);
                    } else {
                        for ev in pending_switches.drain(..) {
                            yield ev;
                        }
                    }

                    // Forward chunks. Accumulate the latest usage (the terminal
                    // chunk carries it) for the final `Done` event.
                    let mut usage_acc: Option<TokenUsage> = None;
                    abandon_guard.dispatching(super::attribution::AbandonFacts {
                        request: request.clone(),
                        candidate: candidate.clone(),
                        call_id,
                        usage: usage_acc.clone(),
                        presumption: super::util::hold_usd(
                            candidate,
                            super::util::estimate_input_tokens_pessimistic(&request.payload),
                            match &request.payload {
                                crate::types::request::Payload::Chat { max_tokens, .. } => {
                                    *max_tokens
                                }
                                _ => None,
                            },
                        )
                        .unwrap_or(0.0),
                        prior_charged_micros,
                        started: attempt_start,
                        fallback_sequence: idx as u8,
                        credential_source,
                    });
                    while let Some(item) = inner.next().await {
                        match item {
                            Ok(chunk) => {
                                if chunk.usage.is_some() {
                                    usage_acc = chunk.usage;
                                    abandon_guard.note_usage(usage_acc.as_ref());
                                }
                                // Yield content and tool-call deltas. A
                                // terminal chunk carrying only `finish_reason`
                                // + usage (no content, no calls) is NOT
                                // yielded — `Done` already carries the
                                // usage — so consumers counting chunks see
                                // the same stream as before gh#103.
                                if holding {
                                    // Pre-redaction text, for validation
                                    // only (gh#239 S7): the buffer never
                                    // leaves this generator, so what the
                                    // consumer eventually sees is still
                                    // the redacted chunk below.
                                    validation_buffer.push_str(&chunk.content);
                                    if !chunk.tool_calls.is_empty() {
                                        saw_tool_calls = true;
                                    }
                                    if chunk.finish_reason.is_some() {
                                        last_finish_token = chunk.finish_reason.clone();
                                    }
                                }
                                if !chunk.content.is_empty() || !chunk.tool_calls.is_empty() {
                                    // Redact at dispatch (gh#208): the wired
                                    // redactor scrubs this chunk's content
                                    // before any consumer sees it — the same
                                    // position and pure-string shape as the
                                    // executor's own dispatch-time redaction.
                                    // Unwired ⇒ identity (today's behaviour).
                                    let content = match &stream_redactor {
                                        Some(redactor) => {
                                            redactor.redact_chunk(&chunk.content)
                                        }
                                        None => chunk.content,
                                    };
                                    let event = StreamEvent::Chunk {
                                        content,
                                        tool_calls: chunk.tool_calls,
                                        finish_reason: chunk.finish_reason,
                                    };
                                    if holding {
                                        held.push(event);
                                    } else {
                                        yield event;
                                    }
                                }
                            }
                            Err(e) => {
                                // Sanitize before anything records, logs or
                                // yields this error (gh#240 S5): the third
                                // sanitize site, beside `dispatch_capability`
                                // and `dispatch_chat_stream`. The attempt's
                                // auth was consumed opening the stream, so it
                                // is resolved again from the same inputs.
                                let e = match super::credential::AttemptAuth::resolve(
                                    &request,
                                    candidate,
                                ) {
                                    Ok(auth) => auth.sanitize(e),
                                    Err(_) => e,
                                };
                                // A stream that dies after first byte is a FAILURE, and
                                // the recorders have to hear about it. Before SP-ROUTE-1
                                // this path returned silently while the acquisition
                                // dispatch had already fired, so an endpoint failing
                                // every stream halfway looked perfectly healthy — which
                                // the default strategy's reliability multiplier would
                                // then have weighted traffic toward.
                                //
                                // The returned deadline is discarded: the caller has
                                // already committed to this stream and there is no
                                // fallback left to schedule. Surfacing it on the yielded
                                // `StreamEvent::Error` would change that event's payload
                                // and is deliberately out of scope (spec §12).
                                let _ = super::dispatch_outcome(
                                    &recorders,
                                    &crate::gates::AttemptOutcome {
                                        endpoint: &endpoint,
                                        router: &candidate.router,
                                        success: false,
                                        error: Some(&e),
                                        // GENERATION time, not the total attempt span the
                                        // completion dispatch below reports — and this is
                                        // the one place the two differ. It is inert either
                                        // way: `output_tokens: None` means it reaches no
                                        // throughput mean, and `StreamCompleted` means it
                                        // reaches no latency mean. It is carried for
                                        // tracing and for the recorders that only classify
                                        // `error`. Anything that starts deriving a RATE
                                        // from this dispatch must switch it to
                                        // `attempt_start` first, or it reintroduces
                                        // exactly the unlike-spans pooling the completion
                                        // dispatch was fixed for.
                                        duration_ms: stream_start.elapsed().as_millis() as u64,
                                        // Deliberately `None`, even if an earlier chunk
                                        // carried `usage` (some providers report tokens on
                                        // their last good chunk before dying). The attempt
                                        // FAILED — a rate derived from a broken, partial
                                        // attempt is not a throughput observation, and
                                        // contributing one would let a later ranking
                                        // average a dead attempt's output into a live rate
                                        // (SP-ROUTE-1 Task 5 review, Minor 3).
                                        output_tokens: None,
                                        // The stream ENDED, badly. This is the attempt's
                                        // one and only verdict — the acquisition dispatch
                                        // deliberately cast none — and the phase keeps its
                                        // duration out of the latency mean.
                                        phase: crate::gates::AttemptPhase::StreamCompleted,
                                    },
                                );
                                // METER THE FAILURE. `execute` writes a
                                // `CallStatus::Failed` row for its analogous
                                // exhaustion ("observability + request
                                // counting"); this arm wrote nothing at all, so
                                // a stream that died after generating real
                                // tokens was recorded NOWHERE — unary 1 row,
                                // streamed 0, same adapter. Task 1 fixed only
                                // the success path; this is the same defect on
                                // the failure path (whole-slice review C1).
                                //
                                // Before the `yield`, for the same
                                // stops-polling reason as the success path, and
                                // under the same bounded budget.
                                //
                                // `usage_acc` IS carried here, unlike the
                                // recorder dispatch above which deliberately
                                // sends `output_tokens: None`. The two answer
                                // different questions: a rate derived from a
                                // broken attempt is not a throughput
                                // observation, but the tokens a provider
                                // reported on its last good chunk are tokens it
                                // BILLS. This row is accounting.
                                let presumption = super::util::hold_usd(
                                    candidate,
                                    super::util::estimate_input_tokens_pessimistic(
                                        &request.payload,
                                    ),
                                    None,
                                );
                                let mut attribution = Box::new(super::attribution::attribute(
                                    call_id,
                                    candidate,
                                    &candidate.api_model_id,
                                    usage_acc.as_ref(),
                                    super::attribution::Outcome::Failed(
                                        super::attribution::Billing::Unknown,
                                    ),
                                    presumption,
                                    prior_charged_micros,
                                ));
                                attribution.credential_source = credential_source;
                                let failed_call = store.as_ref().map(|_| {
                                    super::attribution::ledger_row(
                                        &attribution,
                                        super::attribution::RowFacts {
                                            request: &request,
                                            status: CallStatus::Failed,
                                            error_type: Some(e.to_string()),
                                            // The TOTAL attempt span, as AC3
                                            // requires of every persisted row on
                                            // both paths (the dispatch above uses
                                            // `stream_start` for a documented
                                            // health-observation reason).
                                            duration_ms: attempt_start
                                                .elapsed()
                                                .as_millis()
                                                as u64,
                                            fallback_sequence: idx as u8,
                                            credential_source,
                                            reservations: reservation.iter().map(|r| r.id).collect(),
                                        },
                                    )
                                });
                                abandon_guard.disarm();
                                let accepted =
                                    record_call_bounded(&store, failed_call.clone()).await;
                                super::settle_quota(
                                    &store,
                                    &reservation,
                                    failed_call.as_ref(),
                                    accepted,
                                )
                                .await;
                                // Mid-stream failure: bytes already sent, so no
                                // fallback — surface and stop.
                                yield StreamEvent::Error {
                                    code: stream_error_code(&e),
                                    message: e.to_string(),
                                    resume_after: None,
                                    attribution: Some(attribution),
                                };
                                return;
                            }
                        }
                    }

                    // The stream finished: no candidate is dispatched
                    // anymore; the completion outcome below disarms.
                    abandon_guard.idle();
                    let tokens = usage_acc.clone().unwrap_or_default();

                    // Throughput is only knowable here. The acquisition dispatch at the
                    // top of this block recorded LATENCY (time until the stream started
                    // producing); this second dispatch records the throughput rate and
                    // this attempt's one verdict, and `AttemptPhase` is what keeps its
                    // duration out of the latency mean.
                    //
                    // `attempt_start`, NOT `stream_start`: `PerformanceRecorder` derives
                    // `tokens_per_sec` from `duration_ms` regardless of phase, and
                    // `execute` writes the SAME `"{router}:{model}"` key with the whole
                    // call's wall time. Reporting generation time alone here pooled two
                    // unlike quantities into one `mean_tokens_per_sec` — the very thing
                    // spec §6.3 forbids for latency — so an identical real rate read
                    // higher purely because it was served streaming, and an endpoint
                    // that was faster END TO END could lose to a slower one. Output
                    // tokens ÷ total attempt wall time is one well-defined quantity on
                    // both paths, and it includes queueing, which is what a caller
                    // choosing a provider actually pays. (The alternative — making
                    // `Complete` contribute no throughput, mirroring the latency rule —
                    // was rejected: it leaves `sort: throughput` measuring nothing for a
                    // non-streaming fleet, degrading it to priority order.)
                    //
                    // MUST run before `yield StreamEvent::Done` below, not after: in an
                    // `async_stream` generator, code placed after a `yield` runs only on
                    // the NEXT poll, and a real consumer that stops polling once it sees
                    // the terminal `Done` (as any sane one does) would never resume this
                    // generator far enough to run a dispatch placed after it — the
                    // verdict would silently vanish (SP-ROUTE-1 Task 5 review, Minor 2).
                    let _ = super::dispatch_outcome(
                        &recorders,
                        &crate::gates::AttemptOutcome {
                            endpoint: &endpoint,
                            router: &candidate.router,
                            success: true,
                            error: None,
                            duration_ms: attempt_start.elapsed().as_millis() as u64,
                            output_tokens: Some(tokens.output_tokens),
                            phase: crate::gates::AttemptPhase::StreamCompleted,
                        },
                    );

                    // Output-contract validation at completion (gh#239
                    // S7): the completion dispatch above has already run
                    // as a success — the endpoint answered. An
                    // intermediate tool turn (declared tools, choice not
                    // `None`, calls carried) is exempt (§4.1); every
                    // other held reply is checked against the unredacted
                    // buffer. A failure drops the held chunks and the
                    // held switches, records the billed failure, commits
                    // the hold, and terminates with a content-free
                    // `structured_output_invalid` error — no `Done`, no
                    // `ProviderSwitch`, no second candidate.
                    if let Some(contract) = &contract {
                        let declared_tools = matches!(
                            &request.payload,
                            crate::types::request::Payload::Chat {
                                tools,
                                tool_choice,
                                ..
                            } if !tools.is_empty()
                                && *tool_choice
                                    != Some(crate::types::request::ToolChoice::None)
                        );
                        let is_tool_turn = saw_tool_calls && declared_tools;
                        let finish_reason = last_finish_token
                            .as_deref()
                            .map(crate::types::io::FinishReason::from_provider_token);
                        if !is_tool_turn
                            && let Err(failure) =
                                contract.check(Some(&validation_buffer), finish_reason)
                        {
                            let presumption = super::util::hold_usd(
                                candidate,
                                super::util::estimate_input_tokens_pessimistic(
                                    &request.payload,
                                ),
                                None,
                            );
                            let mut attribution = Box::new(super::attribution::attribute(
                                call_id,
                                candidate,
                                &candidate.api_model_id,
                                usage_acc.as_ref(),
                                super::attribution::Outcome::Failed(
                                    super::attribution::Billing::NotBilled,
                                ),
                                presumption,
                                prior_charged_micros,
                            ));
                            attribution.credential_source = credential_source;
                            let failed_call = store.as_ref().map(|_| {
                                super::attribution::ledger_row(
                                    &attribution,
                                    super::attribution::RowFacts {
                                        request: &request,
                                        status: CallStatus::Failed,
                                        error_type: Some(format!(
                                            "structured_output_invalid: {failure}"
                                        )),
                                        duration_ms: attempt_start
                                            .elapsed()
                                            .as_millis()
                                            as u64,
                                        fallback_sequence: idx as u8,
                                        credential_source,
                                        reservations: reservation
                                            .iter()
                                            .map(|r| r.id)
                                            .collect(),
                                    },
                                )
                            });
                            // Disarm before the record, like every
                            // other terminal path (gh#241 S13): the
                            // settlement below now owns the hold.
                            abandon_guard.disarm();
                            let accepted =
                                record_call_bounded(&store, failed_call.clone()).await;
                            super::settle_quota(
                                &store,
                                &reservation,
                                failed_call.as_ref(),
                                accepted,
                            )
                            .await;
                            yield StreamEvent::Error {
                                code: "structured_output_invalid".to_string(),
                                message: format!("structured_output_invalid: {failure}"),
                                resume_after: None,
                                attribution: Some(attribution),
                            };
                            return;
                        }
                    }
                    // Release the held events in order (switches first,
                    // then chunks) ahead of the success path's `Done`.
                    for ev in held.drain(..) {
                        yield ev;
                    }

                    let presumption = super::util::hold_usd(
                        candidate,
                        super::util::estimate_input_tokens_pessimistic(&request.payload),
                        None,
                    );
                    let mut attribution = Box::new(super::attribution::attribute(
                        call_id,
                        candidate,
                        &candidate.api_model_id,
                        usage_acc.as_ref(),
                        super::attribution::Outcome::Served,
                        presumption,
                        prior_charged_micros,
                    ));
                    attribution.credential_source = credential_source;

                    // Built before `attribution` moves into the event below.
                    // Best-effort: a store error never surfaces. The row is
                    // a projection of the attribution (gh#241 S8), the
                    // only place the engine builds one — input tokens
                    // stay `None` until usage is actually reported.
                    let call = store.as_ref().map(|_| {
                        super::attribution::ledger_row(
                            &attribution,
                            super::attribution::RowFacts {
                                request: &request,
                                status: CallStatus::Success,
                                error_type: None,
                                // `attempt_start`, NOT `stream_start` — the same
                                // parity the completion dispatch above restored,
                                // on the PERSISTED column (see `execute`).
                                duration_ms: attempt_start.elapsed().as_millis() as u64,
                                fallback_sequence: idx as u8,
                                credential_source,
                                reservations: reservation.iter().map(|r| r.id).collect(),
                            },
                        )
                    });
                    // Before the `yield`, for the reason spelled out above the
                    // completion dispatch: a consumer that stops polling at the
                    // terminal `Done` never resumes this generator, so anything
                    // placed after the yield silently never runs. That cost the
                    // verdict once (SP-ROUTE-1 Task 5 review, Minor 2); here it
                    // cost the BILLING ROW — a streamed request was metered only
                    // when its caller happened to over-poll, while a
                    // non-streaming one always is.
                    //
                    // BOUNDED, and the dispatch above is NOT the precedent for
                    // paying this price unbounded (the whole-slice review's C2
                    // corrected that claim). `dispatch_outcome` is a synchronous
                    // fold over in-memory recorders — it awaits nothing and
                    // charges no I/O. This is an `async` call into a store the
                    // CONSUMER supplies, so putting it ahead of the yield makes
                    // the terminal event wait on somebody else's database. A
                    // stalled pool would then delay `Done` indefinitely, and a
                    // consumer with a per-event timeout would get the full
                    // content and no `Done` at all — losing the tokens, the cost
                    // and the routing decision, and cancelling the in-flight
                    // write so no row lands either. "Delivered but unbilled"
                    // must not become "not delivered and unbilled".
                    abandon_guard.disarm();
                    let accepted = record_call_bounded(&store, call.clone()).await;
                    // Settlement (gh#241 S13), AFTER the record and BEFORE
                    // the terminal yields — code after a `yield` may
                    // never run (see the note above).
                    super::settle_quota(&store, &reservation, call.as_ref(), accepted).await;
                    yield StreamEvent::Done {
                        model: candidate.model.clone(),
                        attribution,
                        routing: decision,
                    };
                    return;
                }

                // Setup failure for this candidate. Dispatch the RETAINED error
                // to every recorder so the cooldown / lockout sinks classify it —
                // a stream-setup failure now cools/locks exactly like `execute`'s
                // failure path (previously the error was dropped here and never
                // reached the sinks). Capture the instant any recorder just wrote
                // (a recoverable limit that locked this endpoint) so exhaustion
                // can attribute a timed resume to this attempt.
                match &fail_error {
                    Some(err) => {
                        // Phase `Complete`: a setup failure is final — no
                        // completion dispatch follows it, streaming or not. An
                        // `InputRejected` is filtered inside `dispatch_outcome` and
                        // maps to its own contribution, exactly as in `execute`
                        // (SP-DEC-3 D5).
                        let written_until = super::dispatch_outcome(
                            &recorders,
                            &crate::gates::AttemptOutcome {
                                endpoint: &endpoint,
                                router: &candidate.router,
                                success: false,
                                error: Some(err),
                                duration_ms: attempt_start.elapsed().as_millis() as u64,
                                output_tokens: None,
                                phase: crate::gates::AttemptPhase::Complete,
                            },
                        );
                        contributions
                            .push(super::exhaustion::contribution_for(err, written_until));
                    }
                    None => {
                        // No adapter registered → a hard/structural failure, not a
                        // gate (vetoes all-gated). Mirrors `execute`: the no-adapter
                        // path dispatches no recorder outcome.
                        contributions.push(super::exhaustion::GateContribution::HardFailure);
                    }
                }
                // A terminal failure dead-routers its router: same-router
                // candidates are skipped from here on; other-router candidates
                // are still tried (gh#196, mirroring `execute`).
                if let Some(reason) = fail_terminal {
                    dead_routers.insert(
                        candidate.router.clone(),
                        super::exhaustion::human_action_for_terminal(reason),
                    );
                }
                let will_fall_back = fail_should_fallback || fail_terminal.is_some();
                last_fail_code = fail_code.clone();
                last_fail_message = fail_message.clone();
                tracing::warn!(
                    adapter = %candidate.router,
                    model = %candidate.model,
                    error = %fail_message,
                    will_fall_back = has_more && will_fall_back,
                    "streaming candidate failed before first byte"
                );

                // Attribute the failed attempt (gh#241 S8/S9): the
                // terminal attribution's charged total includes every
                // attempt the walk made, and an exhausted walk's
                // `Error` carries this attempt's attribution — the
                // same value its failed row is built from below.
                let failure_attribution = {
                    let presumption = super::util::hold_usd(
                        candidate,
                        super::util::estimate_input_tokens_pessimistic(&request.payload),
                        None,
                    );
                    let fail_usage = match &fail_error {
                        Some(GatewayError::InputRejected { usage, .. }) => usage.clone(),
                        _ => None,
                    };
                    let outcome = super::attribution::Outcome::Failed(
                        fail_error
                            .as_ref()
                            .map_or(super::attribution::Billing::NotBilled, |e| {
                                super::attribution::billing_of(e)
                            }),
                    );
                    let mut attribution = Box::new(super::attribution::attribute(
                        call_id,
                        candidate,
                        &candidate.api_model_id,
                        fail_usage.as_ref(),
                        outcome,
                        presumption,
                        prior_charged_micros,
                    ));
                    attribution.credential_source = credential_source;
                    prior_charged_micros = attribution.charged_usd_micros;
                    attribution
                };

                // The next candidate this walk will actually try: the first
                // one after this exit whose router is not dead. A terminal
                // failure above has just dead-routered its own router, so a
                // same-router neighbour is skipped, not named by the switch.
                let next_eligible = candidates
                    .iter()
                    .skip(idx + 1)
                    .find(|c| !dead_routers.contains_key(&c.router));
                if has_more && will_fall_back && let Some(next) = next_eligible {
                    pending_switches.push(StreamEvent::ProviderSwitch {
                        from_adapter: candidate.router.clone(),
                        from_model: candidate.model.clone(),
                        to_adapter: next.router.clone(),
                        to_model: next.model.clone(),
                        reason: fail_message.clone(),
                    });
                    continue;
                }

                // METER THE EXHAUSTION — the second unmetered failure (C1).
                // `execute`'s exhaustion branch writes a `CallStatus::Failed`
                // row attributed to the LAST attempted candidate; this path
                // wrote none, so an all-candidates-failed stream produced no
                // record of the request at all. Built here, before the yields
                // below consume `fail_message`, and recorded ahead of the
                // terminal event for the same stops-polling reason as the
                // success path.
                //
                // Field-for-field parity with `execute`'s failed row, including
                // `tokens: None` / `cost: None`: nothing was generated and the
                // provider reported no usage, so "unknown" is the honest value.
                // `Some(0)` would claim knowledge a setup failure does not give
                // us — the request may have been processed and billed before
                // the stream could be established.
                let exhausted_call = store.as_ref().map(|_| {
                    super::attribution::ledger_row(
                        &failure_attribution,
                        super::attribution::RowFacts {
                            request: &request,
                            status: CallStatus::Failed,
                            error_type: Some(fail_message.clone()),
                            duration_ms: attempt_start.elapsed().as_millis() as u64,
                            fallback_sequence: idx as u8,
                            credential_source,
                            reservations: reservation.iter().map(|r| r.id).collect(),
                        },
                    )
                });
                abandon_guard.disarm();
                let accepted =
                    record_call_bounded(&store, exhausted_call.clone()).await;
                super::settle_quota(
                    &store,
                    &reservation,
                    exhausted_call.as_ref(),
                    accepted,
                )
                .await;

                // No further candidates to try (or a non-fallback stop): flush
                // the switch history, then a terminal Error.
                for ev in pending_switches.drain(..) {
                    yield ev;
                }
                // Guard (mirrors `execute`): only aggregate to `AllGated` when no
                // still-eligible candidate remains (`next_eligible.is_none()`) —
                // every candidate was attempted-and-gated or dead-router-skipped.
                // A non-fallback stop that left an untried, still-eligible
                // candidate is NOT all-gated, so it stays a plain terminal error.
                if next_eligible.is_none() {
                    match super::exhaustion::all_gated_error(&skipped_owned, &contributions) {
                        Some(GatewayError::AllGated { resume_after, .. }) => {
                            yield StreamEvent::Error {
                                code: "all_gated".to_string(),
                                message: fail_message,
                                resume_after,
                                attribution: Some(failure_attribution.clone()),
                            };
                        }
                        _ => {
                            yield StreamEvent::Error {
                                code: fail_code,
                                message: fail_message,
                                resume_after: None,
                                attribution: Some(failure_attribution.clone()),
                            };
                        }
                    }
                } else {
                    yield StreamEvent::Error {
                        code: fail_code,
                        message: fail_message,
                        resume_after: None,
                        attribution: Some(failure_attribution),
                    };
                }
                return;
            }

            // The walk ended on a dead-router skip of the last candidate: no
            // candidate streamed and no setup failure fell through to the
            // in-loop exhaustion branch (which returns), so the terminal error
            // is emitted here — every candidate was attempted-and-gated or
            // dead-router-skipped, so the `AllGated` aggregation applies; a
            // hard fault still vetoes it inside `all_gated_error`, as in
            // `execute`.
            for ev in pending_switches.drain(..) {
                yield ev;
            }
            // No row is built on this path, so the hold ends by
            // release (gh#241 S13) — never left neither committed nor
            // released. (Unreachable by construction today — switch
            // targets always attempt — but settlement must not depend
            // on that proof.)
            abandon_guard.disarm();
            for r in &reservation {
                super::release_quota(&store, &Some(r.clone())).await;
            }
            match super::exhaustion::all_gated_error(&skipped_owned, &contributions) {
                Some(GatewayError::AllGated { resume_after, .. }) => {
                    yield StreamEvent::Error {
                        code: "all_gated".to_string(),
                        message: last_fail_message,
                        resume_after,
                        attribution: None,
                    };
                }
                _ => {
                    yield StreamEvent::Error {
                        code: last_fail_code,
                        message: last_fail_message,
                        resume_after: None,
                        attribution: None,
                    };
                }
            }
        };

        Ok(Box::pin(stream))
    }
}

/// Wall-clock ceiling on a single streaming metering write.
///
/// Generous for a healthy store and short enough that a sick one cannot hold a
/// stream open. There is no configuration knob on purpose: this is not a tuning
/// parameter but a liveness guarantee, and a deployment that could raise it
/// would reintroduce exactly the head-of-line block it exists to prevent.
use super::attribution::METERING_WRITE_BUDGET;

/// Persist one metering row, bounded by [`METERING_WRITE_BUDGET`].
///
/// Metering on the streaming path is best-effort, and after the whole-slice
/// review that is true of **latency** as well as of success. The row is written
/// ahead of the terminal event so a consumer that stops polling at `Done` is
/// still billed (AC1); the budget is what stops that ordering from making the
/// terminal event hostage to a consumer-supplied store. Exceeding it drops the
/// row and logs loudly — losing a billing row is bad, losing the caller's
/// tokens, cost and routing decision is worse, and a stream that never
/// terminates is worst.
///
/// `None` store or `None` call is a no-op, which keeps every store-less
/// configuration byte-identical.
async fn record_call_bounded(
    store: &Option<Arc<dyn GatewayStore>>,
    call: Option<InferenceCall>,
) -> bool {
    let (Some(store), Some(call)) = (store, call) else {
        return true;
    };
    match tokio::time::timeout(METERING_WRITE_BUDGET, store.insert_inference_call(&call)).await {
        Ok(Ok(_)) => true,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "failed to record streaming call (metering is best-effort)");
            false
        }
        Err(_) => {
            tracing::warn!(
                budget = ?METERING_WRITE_BUDGET,
                "metering write exceeded its budget; dropping the row to release the terminal event"
            );
            false
        }
    }
}
