use super::*;

impl super::Gateway {
    /// Run a consensus workflow: fan out a debate
    /// ([`execute_panel`](Self::execute_panel)), merge the debaters' answers with
    /// a synthesizer chain, then optionally have an **independent** judge chain
    /// evaluate the synthesis.
    ///
    /// Validated up front (no inference): the judge's primary family must differ
    /// from every debater's — a judge sharing a debater's family inherits its
    /// bias — on top of the panel's own `distinct_by` enforcement. Returns
    /// [`GatewayError::InvalidConfig`] on an independence/config violation, and a
    /// [`GatewayError::ProviderError`] only if *every* debater fails (nothing to
    /// synthesize). Non-streaming — a consensus is aggregate.
    ///
    /// gh#39: the qlty complexity smell here is accepted — this is linear
    /// debate → synthesize → judge orchestration, already split across
    /// `execute_panel`, validation loops, and merge helpers. Splitting it
    /// further would contort, not clarify.
    pub async fn execute_consensus(
        &self,
        spec: &crate::types::config::ConsensusConfig,
        input: &str,
    ) -> Result<crate::consensus::ConsensusResult, GatewayError> {
        self.execute_consensus_inner(spec, input, None).await
    }

    /// Run a consensus workflow **for** `origin` (gh#241 S18): every leg —
    /// debaters, synthesizer, judge — inherits the origin's full identity
    /// (inherit_caller), so each leg is charged to
    /// the caller, counted against their caps, and carries their
    /// session/project. This is the entry point a per-caller caller (the
    /// orchestrator's S19 resolver) must use; [`Self::execute_consensus`] above
    /// stays the anonymous form.
    pub async fn execute_consensus_for(
        &self,
        spec: &crate::types::config::ConsensusConfig,
        input: &str,
        origin: &InferenceRequest,
    ) -> Result<crate::consensus::ConsensusResult, GatewayError> {
        self.execute_consensus_inner(spec, input, Some(origin))
            .await
    }

    /// The consensus body, optionally addressed by a caller request
    /// (`caller`, gh#240 S8 / gh#241 S18): when present, every leg's request
    /// inherits the caller's FULL identity — auth, session, project, and
    /// credentials — via inherit_caller, so every leg
    /// charges the caller. `None` (the unaddressed entry point) leaves
    /// every leg anonymous, exactly as before 240.
    async fn execute_consensus_inner(
        &self,
        spec: &crate::types::config::ConsensusConfig,
        input: &str,
        caller: Option<&InferenceRequest>,
    ) -> Result<crate::consensus::ConsensusResult, GatewayError> {
        fn inherit(req: &mut InferenceRequest, caller: Option<&InferenceRequest>) {
            if let Some(caller) = caller {
                crate::consensus::inherit_caller(req, caller);
            }
        }
        let cfg = self.config.read().await.clone();

        // Judge independence: the judge's family must differ from every debater's.
        if let Some(judge) = &spec.judge {
            let judge_family = crate::panel::chain_primary_family(&cfg, &judge.chain)?;
            for slot in &spec.panel.slots {
                let debater_family = crate::panel::chain_primary_family(&cfg, &slot.chain)?;
                if debater_family == judge_family {
                    return Err(GatewayError::InvalidConfig(format!(
                        "consensus '{}': judge chain '{}' shares family '{}' with debater chain '{}'; the judge must be independent",
                        spec.id, judge.chain, judge_family, slot.chain
                    )));
                }
            }
        }

        // Judge quorum (gh#20): mutually exclusive with a single judge, and
        // every quorum member must likewise be independent of every debater.
        if spec.judge.is_some() && spec.judge_quorum.is_some() {
            return Err(GatewayError::InvalidConfig(format!(
                "consensus '{}': set either `judge` or `judge_quorum`, not both",
                spec.id
            )));
        }
        if let Some(quorum) = &spec.judge_quorum {
            for jslot in &quorum.slots {
                let judge_family = crate::panel::chain_primary_family(&cfg, &jslot.chain)?;
                for slot in &spec.panel.slots {
                    let debater_family = crate::panel::chain_primary_family(&cfg, &slot.chain)?;
                    if debater_family == judge_family {
                        return Err(GatewayError::InvalidConfig(format!(
                            "consensus '{}': judge-quorum chain '{}' shares family '{}' with debater chain '{}'; every quorum member must be independent",
                            spec.id, jslot.chain, judge_family, slot.chain
                        )));
                    }
                }
            }
        }

        // 1. Debate — fan out the panel (this also forms + enforces distinctness).
        let mut debate_req =
            crate::consensus::build_chat_request(spec.capability.clone(), input, None);
        inherit(&mut debate_req, caller);
        // The workflow's identity gate runs ONCE, before any leg is charged
        // (gh#241 S18): under require_auth an anonymous consensus refuses
        // here and nowhere reaches a provider; configured limits without a
        // holding store fail closed the same way a single call's preflight
        // would. Legs re-check per execute — this is the fail-fast surface.
        super::util::validate_auth(&cfg.constraints, &debate_req)?;
        self.preflight_limits(&cfg, &debate_req)?;
        let panel = self.execute_panel(&debate_req, &spec.panel).await?;
        // A caller REFUSAL in any slot aborts the whole workflow (gh#241
        // S18): caps are the caller's, not the debaters' — synthesizing on
        // from the survivors would spend past the cap the refusal just
        // enforced. The scan collects EVERY served leg first (the panel
        // already ran concurrently; paid legs past the refused slot are
        // still named), then returns the first refusal seen. Non-refusal
        // slot failures stay per-slot results, exactly as before.
        let mut served: Vec<kernel::types::cost::Attribution> = Vec::new();
        let mut refusal: Option<GatewayError> = None;
        let mut slots = Vec::with_capacity(panel.slots.len());
        for slot in panel.slots {
            match slot.result {
                Ok(resp) => {
                    if let Some(a) = &resp.attribution {
                        served.push((**a).clone());
                    }
                    slots.push(crate::panel::PanelSlotResult {
                        label: slot.label,
                        chain: slot.chain,
                        family: slot.family,
                        result: Ok(resp),
                    });
                }
                Err(e)
                    if matches!(
                        e,
                        GatewayError::QuotaExceeded { .. } | GatewayError::InvalidRequest { .. }
                    ) =>
                {
                    if refusal.is_none() {
                        refusal = Some(e);
                    }
                }
                Err(e) => slots.push(crate::panel::PanelSlotResult {
                    label: slot.label,
                    chain: slot.chain,
                    family: slot.family,
                    result: Err(e),
                }),
            }
        }
        if let Some(source) = refusal {
            return Err(crate::consensus::abort_workflow(source, served));
        }
        let panel = crate::panel::PanelResponse {
            slots,
            total_cost: panel.total_cost,
            collisions: panel.collisions,
        };
        if panel.slots.iter().all(|s| s.result.is_err()) {
            return Err(GatewayError::ProviderError {
                adapter: spec.id.clone(),
                message: "consensus: every debater failed".to_string(),
                status: None,
            });
        }

        // 2. Synthesize — one chain merges the debaters' answers.
        let debate_block = crate::consensus::render_debate(&panel);
        let mut synth_req = crate::consensus::build_chat_request(
            spec.capability.clone(),
            &debate_block,
            spec.synthesizer.system_prompt.clone(),
        );
        inherit(&mut synth_req, caller);
        synth_req.chain = Some(spec.synthesizer.chain.clone());
        let synthesis = match self.execute(&synth_req).await {
            Ok(r) => r,
            Err(e) => return Err(crate::consensus::abort_workflow(e, served)),
        };
        if let Some(a) = &synthesis.attribution {
            served.push((**a).clone());
        }
        let synthesis_output = crate::consensus::text_of(&synthesis);

        // 3. Judge (optional) — a single independent judge, or a quorum panel.
        let judge_input =
            format!("Debate:\n{debate_block}\n\nProposed synthesis:\n{synthesis_output}");
        let (judgment, judgment_output, judge_quorum) = if let Some(judge) = &spec.judge {
            let mut judge_req = crate::consensus::build_chat_request(
                spec.capability.clone(),
                &judge_input,
                judge.system_prompt.clone(),
            );
            inherit(&mut judge_req, caller);
            judge_req.chain = Some(judge.chain.clone());
            let j = match self.execute(&judge_req).await {
                Ok(r) => r,
                Err(e) => return Err(crate::consensus::abort_workflow(e, served)),
            };
            let jo = crate::consensus::text_of(&j);
            (Some(j), Some(jo), None)
        } else if let Some(quorum) = &spec.judge_quorum {
            // Fan the synthesis out to the judge quorum; each member's persona
            // (system prompt) comes from its own slot (gh#18), and formation
            // enforces the quorum's own family-distinctness.
            let mut quorum_req =
                crate::consensus::build_chat_request(spec.capability.clone(), &judge_input, None);
            inherit(&mut quorum_req, caller);
            let panel = match self.execute_panel(&quorum_req, quorum).await {
                Ok(p) => p,
                Err(e) => return Err(crate::consensus::abort_workflow(e, served)),
            };
            (None, None, Some(panel))
        } else {
            (None, None, None)
        };

        // 4. Aggregate cost across debate + synthesis + judgment (single or quorum).
        let mut total_cost = panel.total_cost.clone();
        for resp in [Some(&synthesis), judgment.as_ref()].into_iter().flatten() {
            if let Some(c) = &resp.actual_cost {
                total_cost.input_tokens += c.input_tokens;
                total_cost.output_tokens += c.output_tokens;
                total_cost.total_tokens += c.total_tokens;
                total_cost.input_cost += c.input_cost;
                total_cost.output_cost += c.output_cost;
                total_cost.total_cost += c.total_cost;
            }
        }
        if let Some(q) = &judge_quorum {
            total_cost.input_tokens += q.total_cost.input_tokens;
            total_cost.output_tokens += q.total_cost.output_tokens;
            total_cost.total_tokens += q.total_cost.total_tokens;
            total_cost.input_cost += q.total_cost.input_cost;
            total_cost.output_cost += q.total_cost.output_cost;
            total_cost.total_cost += q.total_cost.total_cost;
        }

        Ok(crate::consensus::ConsensusResult {
            debate: panel.slots,
            synthesis,
            synthesis_output,
            judgment,
            judgment_output,
            judge_quorum,
            total_cost,
        })
    }

    /// Resolve a named consensus workflow from
    /// [`GatewayConfig::consensus`](crate::types::config::GatewayConfig::consensus)
    /// by [`request.consensus`](InferenceRequest::consensus) and run it via
    /// [`execute_consensus`](Self::execute_consensus) (gh#19).
    ///
    /// The workflow's prompt is taken from the request payload (the chat
    /// messages' text). `request.consensus` must be set; an unset field, an
    /// unknown id, or a payload with no text input is
    /// [`GatewayError::InvalidConfig`].
    pub async fn execute_consensus_addressed(
        &self,
        request: &InferenceRequest,
    ) -> Result<crate::consensus::ConsensusResult, GatewayError> {
        let id = request.consensus.as_deref().ok_or_else(|| {
            GatewayError::InvalidConfig("request.consensus is not set".to_string())
        })?;
        let spec =
            {
                let config = self.config.read().await;
                config.consensus.get(id).cloned().ok_or_else(|| {
                    GatewayError::InvalidConfig(format!("unknown consensus '{id}'"))
                })?
            };
        let input = request_input_text(&request.payload).ok_or_else(|| {
            GatewayError::InvalidConfig("consensus request payload has no text input".to_string())
        })?;
        // Addressed consensus rebuilds its legs from the prompt text
        // alone, so a `response_format` or `tool_choice` on the
        // payload cannot be honoured (gh#239 S10) — refuse it here
        // rather than silently dropping the constraint the caller
        // sent to bind the output.
        if let crate::types::request::Payload::Chat {
            response_format,
            tool_choice,
            ..
        } = &request.payload
        {
            if response_format.is_some() {
                return Err(GatewayError::InvalidRequest {
                    message: "addressed consensus cannot honour response_format;                               use execute or execute_stream"
                        .to_string(),
                });
            }
            if tool_choice.is_some() {
                return Err(GatewayError::InvalidRequest {
                    message: "addressed consensus cannot honour tool_choice;                               use execute or execute_stream"
                        .to_string(),
                });
            }
        }
        self.execute_consensus_inner(&spec, &input, Some(request))
            .await
    }
}
