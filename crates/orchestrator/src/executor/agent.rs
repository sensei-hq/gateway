//! The agent runtime on the executor: the durable ReAct loop (`drive_agent`) and
//! its per-turn tool execution (`run_agent_tools`). Split out of `super` for
//! readability; both are `impl Executor` methods and share its private state.

use kernel::types::request::{
    InferenceRequest, Message, MessageContent, MessageRole, Payload, ToolCall, ToolDefinition,
};
use orchestrator_core::{
    AgentDefinition, AgentRef, ContextKey, EffectClass, EffectId, JournalEvent, NodeId,
    ObservationMeta, OrchestratorError, ReconcileOutcome, RunId, effect_id, idempotency_key,
};

use super::support::{
    GatewayDisposition, agent_input_hash, build_chat_request, build_chat_request_with_correlation,
    classify_gateway_error, render_input, tool_input_hash,
};
use super::{AgentStep, Executor, Fold};
use crate::agent::prompt::{
    BudgetRefusal, PromptParts, assemble_prompt_parts, available_context_bytes, plan_budget,
    render_unbounded_system, replayed_plan, retained_meets_floor, transcript_estimate,
};

/// The 3-way outcome of one tool effect (or one ReAct turn's tools, §7.3): a
/// value/transcript, a node failure (already journaled `NodeFailed`), or a durable
/// pause (`RunPaused` journaled) — an in-doubt Mutation awaiting resolution.
enum ToolOutcome<T> {
    Ok(T),
    Failed(String),
    Paused(String),
}

/// The invariant-across-turns context of one agent invocation — assembled once
/// (agent lookup, prompt, chain) so the per-turn helpers share it instead of each
/// threading the same values through their signatures.
///
/// It carried a `min_win` — `Gateway::min_context_window(chain)` — until SP-7a. Window
/// fit is now decided by the gateway's `ContextWindowGate`, per CANDIDATE, so the
/// orchestrator no longer reads or holds that number.
struct AgentRun<'a> {
    run: RunId,
    node_id: &'a NodeId,
    chain: String,
    system: String,
    tools: Vec<ToolDefinition>,
    fold: &'a Fold,
    // The acting agent's authorization surface (owned clones, built once per
    // agent-node-run) — the SP-4 s1 gate in `execute_tool_effect` checks each tool
    // call against these: the tool must be LISTED and its grant must COVER the need.
    agent_tools: Vec<String>,
    agent_grants: std::collections::HashMap<String, orchestrator_core::Permissions>,
    /// AG-15: the tools whose every call pauses for a human decision before it runs, and
    /// how long that decision may take (`None` waits indefinitely). See `tool_policy.rs`.
    confirm_tools: Vec<String>,
    confirm_timeout: Option<chrono::Duration>,
    /// AG-15: per-tool call ceilings for this invocation (tool → most calls).
    tool_limits: std::collections::HashMap<String, u32>,
    /// AG-8 #154: the agent's `min_output_tokens` floor. Every turn request of
    /// this invocation carries `max_tokens` at least this value.
    min_output_tokens: Option<u32>,
    /// SP-7b: the MEASURED cut this node's `system` half was rendered under, or `None` when
    /// the prompt was dispatched whole.
    ///
    /// Carried on the run rather than recomputed at the finish because the two are separated
    /// by the entire ReAct loop, and the only other way to answer "was this node degraded?"
    /// down there would be a second fold lookup — which can disagree with the arm that
    /// actually rendered, since `Fold` is built once per drive and never refreshed.
    ///
    /// It is an `Option` rather than a bool because the disclosure needs the FIGURES, not
    /// just the fact. `None` is what makes AC11 true by construction: an in-window turn has
    /// no cut, so `finish_agent` adds no key and there is nothing to warn about.
    context_cut: Option<crate::agent::prompt::ContextCut>,
}

impl Executor {
    /// Run one agent ReAct loop against `node_id` — a top-level `Agent` node's id,
    /// or a `Map`/`Consolidate` child path (`"{map}/{i}"`); the id is the only
    /// thing the loop needs, so the same driver serves both. Each turn is a Pure
    /// `ModelCall` effect (iteration-aware id `effect_id(node_id, turn, 0)`); each
    /// Pure tool call is a Pure effect (`effect_id(node_id, turn, k+1)`). Memoized
    /// turns/tools replay from the journal with no gateway call and no
    /// re-execution (resume without re-spend); an input-hash mismatch halts with
    /// `DeterminismViolation`.
    ///
    /// `top_level` says whether this call is a `NodeKind::Agent` in the RUN's OWN graph, as
    /// opposed to a `Map`/`Consolidate`/`Loop` body, a Loop gate-agent, an `Expand` planner,
    /// or an `Agent` node nested inside a `Subgraph`/`Branch` arm/`Expand`. It exists ONLY
    /// for SP-6 s3's human-backed roles, which are legal at that one position and nowhere
    /// else; see the branch below.
    ///
    /// Only `run_node` can pass `true`, and it passes `!nested` — `drive`'s position flag,
    /// cleared by `drive_nested` — never a literal. Deciding this on the CALLER instead was
    /// a real, shipped bypass; the branch below records what it cost.
    // The per-invocation inputs (run/node/agent/input/context/fold/phase/top_level) are
    // each distinct and passed positionally at six call sites; bundling them behind a
    // struct would only relocate the plumbing, so the arity is allowed here.
    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(
        skip(self, node_id, agent_ref, input, context, fold),
        fields(correlation_id = %run.0, node = %node_id.0)
    )]
    pub(super) async fn drive_agent(
        &self,
        run: RunId,
        node_id: &NodeId,
        agent_ref: &AgentRef,
        input: &serde_json::Value,
        context: &[(ContextKey, serde_json::Value)],
        fold: &Fold,
        phase: Option<&str>,
        top_level: bool,
    ) -> Result<AgentStep, OrchestratorError> {
        let agent: &AgentDefinition = self
            .registry
            .agent(&agent_ref.0)
            .ok_or_else(|| OrchestratorError::UnknownAgent(agent_ref.0.clone()))?;
        let query = render_input(input);
        // **The MODEL path is now this binding's only consumer** — `parts.join()`, ~130
        // lines below. Until SP-6 s4 the human branch below read `parts` too; it calls
        // `human_question_for`, which re-assembles, so the sentence that used to be here
        // ("the human path needs the two halves separate") no longer describes this site.
        // Two things do:
        //
        // 1. **The call stays ABOVE the human branch, and that is behaviour.** Its `?`
        //    raises `UnknownSkillRef`/`UnknownToolRef` — a hard `Err` that aborts the whole
        //    run — before the branch's `!top_level` refusal can journal a `NodeFailed` for
        //    one node. Hoisting it below the branch to skip the now-redundant work on the
        //    human path is the obvious cleanup and it FLIPS that: review applied the hoist
        //    and the whole workspace stayed green while an unresolvable skill stopped
        //    aborting the run. `an_unknown_skill_beats_the_non_top_level_refusal` is now the
        //    guard, so this is pinned by a test rather than by this paragraph.
        //
        // 2. **`_parts`, not `assemble_prompt`**, even though the joined form is all the
        //    model path wants. `assemble_prompt` is `parts` + `join`, and `join` renders the
        //    UNBOUNDED `## Context` section — the string whose size is the whole reason the
        //    human path bounds its two halves separately. Keeping the split here means the
        //    work shared by both paths (resolution, activation, the unknown-ref checks) is
        //    what runs above the branch, and the model-only join is not computed on a path
        //    that must never use it. Every activation and unknown-ref rule still lives in
        //    `assemble_prompt_parts` alone, so the two paths cannot drift on what "the
        //    agent's prompt" means.
        let parts = assemble_prompt_parts(&self.registry, agent, context, &query, None)?;

        // SP-6 s3: a human-backed role answers instead of a model. The branch sits HERE —
        // BEFORE `resolve_chain`, so no chain is resolved, no gateway is touched and zero
        // token spend is STRUCTURAL rather than measured. **This is the authoritative
        // statement of that property for this caller**, and it is a fact about the `return`
        // below, not about the seam: `human_question_for` adds no spend, but it cannot stop
        // a caller resolving a chain the line after, so each caller owes its own placement
        // (s4's gate arm owes it by driving no agent at all). (The assembled prompt is not
        // the WHOLE question — see `HumanQuestion::compose`, which adds the node input and
        // bounds the context section.)
        //
        // It also sits after prompt assembly, but SP-6 s4 moved what that used to buy.
        // s3 composed the question from the `parts` above, so "the human's question is the
        // model path's own prompt assembly" was a property of this branch's POSITION;
        // `human_question_for` now owns that half. The branch still may not move, for the
        // ordering reason recorded on the assembly call above — a misconfigured
        // non-top-level role gets `UnknownSkillRef`, not the `!top_level` refusal.
        //
        // The backing is matched with `matches!` rather than destructured: the SLA comes
        // back from the seam, and binding a second `timeout` here would be the second read
        // of the role's deadline that returning it exists to avoid.
        //
        // `on_agent_started` does NOT fire on this path, deliberately: the hook's
        // signature requires `&ar.chain`, and a human-backed agent by construction never
        // has one. `resolve_chain` would in fact FAIL for the common shape of such a role
        // (`chain: None` with no `(area, kind)` binding), which is why the branch cannot
        // simply sit lower down and skip the call.
        if matches!(
            agent.backed_by,
            orchestrator_core::AgentBacking::Human { .. }
        ) {
            // `AgentStep` has no `From<NodeExec>` conversion, so the mapping is written
            // inline — the same three-arm mapping `run_node` applies to this function's
            // result, in the other direction. `NodeExec::Failed.output` is `None` on every
            // path `run_human_agent`/`fail_human_agent` can return, so nothing is dropped.
            let step = |exec: super::NodeExec| match exec {
                super::NodeExec::Completed(output) => AgentStep::Completed(output),
                super::NodeExec::Failed { message, .. } => AgentStep::Failed(message),
                super::NodeExec::Paused { reason } => AgentStep::Paused(reason),
            };

            if !top_level {
                // Design §5.5: legal ONLY as a top-level `NodeKind::Agent`. `drive_agent`
                // is the shared choke point for six callers, and the five non-top-level
                // ones each mean a DIFFERENT unbuilt feature: N concurrent human asks for a
                // `Map`, the same for a `Consolidate`, a human re-answering every `Loop`
                // iteration, a human deciding loop continuation, and — the sharpest — a
                // human-backed PLANNER, whose answer feeds `parse_plan(text)`, so the
                // person would have to hand-author a machine-parseable plan GRAPH.
                //
                // **`top_level` is a POSITION, not a caller.** The sixth caller,
                // `run_node`'s own `NodeKind::Agent` arm, passes `!nested` — the flag
                // `drive` carries and `drive_nested` clears — rather than a literal `true`.
                // It used to pass the literal, and the whole-slice review showed what that
                // cost: `run_loop` → `drive_nested` → `drive` → `run_node`, so wrapping the
                // very same agent in a one-node `Subgraph` body declared it top-level and
                // delivered "a human re-answers every `Loop` iteration" — one of the four
                // features listed above as unbuilt — with no refusal at all. The same
                // wrapper trick worked through a `Subgraph` node, a `Branch` arm and an
                // `Expand` planner's spliced graph, which is the one an UNTRUSTED planner
                // can author. `non_top_level_sites` now carries a row for each.
                //
                // Enforced HERE, at runtime, rather than in `Graph::validate_dag`, because
                // `validate_dag` cannot see the registry: a graph names an `AgentRef`, and
                // whether that ref is human-backed is a REGISTRY fact. That is a stated
                // limitation of §5.5, not an oversight — which is why the refusal is loud
                // and journaled rather than a silent fallback to the model path.
                //
                // The precheck FIRST, for the same reason `run_human_agent`'s step 0 does
                // it: this refusal is TERMINAL for the node, but the run it kills journals
                // no `RunCompleted`, so `start_inner` never takes its terminal branch and
                // every later wake re-drives the Map child / Loop iteration / planner. A
                // re-derived refusal appends a fresh `NodeFailed` for an already-dead node
                // on each of them — an unboundedly growing journal for a run that cannot
                // make progress. Read the verdict back instead. (Review found this arm
                // doing exactly that: three drives, three rows.)
                if let Some(failed) = self.gate_precheck_by_id(node_id, fold) {
                    return Ok(step(failed));
                }
                // Through `fail_human_agent` rather than a local `append`, so this arm
                // cannot skip the redaction chokepoint every other human-path failure goes
                // through — the `model_output` precedent, and the specific defect s2 shipped
                // when one gate failure arm scrubbed and another did not.
                //
                // **The `Loop` gate is the one site of the six that now has a FIX to name,
                // and the message names it** (SP-6 s4, AC13, design §5.4). The other five
                // each remain an unbuilt feature with nowhere to send their author; a human
                // deciding whether a `Loop` continues is a feature that now EXISTS, one
                // variant across. The cross-refusal shape is `torii`'s — refuse, and name
                // the verb that would work — and it is the whole difference between a rule
                // an author can comply with and one they can only trip over.
                //
                // The clause is attached to the `Loop` gate item of the enumeration rather
                // than appended to the end, deliberately: this message is SHARED by all six
                // sites, and a trailing "use GateSpec::Human instead" would be read as
                // advice by an author who put a human-backed role in a `Map` body, where it
                // is not merely unhelpful but wrong.
                //
                // It does NOT relax the rule. This slice adds no new path into
                // `drive_agent`, `fanout.rs`'s `GateSpec::Agent` arm still passes the
                // literal `false`, and `non_top_level_sites` keeps its row — asserted from
                // two modules now, since
                // `a_human_role_in_gate_spec_agent_still_refuses_and_names_gate_spec_human`
                // drives that row rather than a copy of it.
                return Ok(step(
                    self.fail_human_agent(
                        run,
                        node_id,
                        format!(
                            "human_agent: agent {:?} is human-backed and may only be used \
                             as a top-level Agent node — not as a Map or Consolidate body, \
                             a Loop body, a Loop gate (a person deciding whether a Loop \
                             continues belongs in GateSpec::Human, which takes a menu of \
                             options; GateSpec::Agent drives a MODEL and applies a pure \
                             stop_when predicate to its answer), a planner, or an Agent \
                             node nested inside a Subgraph, a Branch arm or an Expand",
                            agent_ref.0
                        ),
                    )
                    .await?,
                ));
            }

            // AG-8 #141: a human-backed role that LISTS tools becomes a ReAct loop with
            // a human turn — the human answers in the `tool_calls` contract, the calls
            // dispatch through the same journaled pipeline, and the loop converges on the
            // first tool-free round. The `!top_level` refusal above already ran, so this
            // stays top-level-only like the single-ask path. A role with no tools falls
            // through to the single-ask path below verbatim (no loop, byte-identical).
            if !agent.tools.is_empty() {
                return self
                    .run_human_agent_react(
                        run, node_id, agent_ref, agent, &parts, input, context, fold,
                    )
                    .await;
            }

            // The QUESTION and the SLA, through the seam SP-6 s4's human LOOP GATE shares
            // (see [`Executor::human_question_for`], which owns the reasoning that used to
            // sit here). s3 got the model/human no-drift property for free by composing the
            // question a few lines below its own `assemble_prompt_parts` call; s4 does not
            // route through `drive_agent` at all, so the property now lives in a function
            // both call instead of in this branch's proximity to that one.
            //
            // **`assemble_prompt_parts` therefore runs TWICE on this path** — once above,
            // once inside the seam — and that is deliberate. It is pure, so the second call
            // cannot disagree with the first, and it happens on a path that is about to
            // append a durable journal row and pause the whole run; a second `HashMap` hit
            // and a second string build are not the cost here. The obvious alternative —
            // hoisting the assembly below this branch — is NOT behaviour-preserving, and
            // the reason is recorded at that call, together with the test that now pins it:
            // `an_unknown_skill_beats_the_non_top_level_refusal`. Before that test the hoist
            // left the entire workspace green, so this paragraph was the only guard.
            //
            // The seam's timeout is used rather than one bound off `agent.backed_by` here,
            // so there is exactly ONE read of the role's SLA on this path — the same reason
            // it is returned to `run_human_loop_gate` rather than re-read there.
            let (question, timeout) = self.human_question_for(agent_ref, input, context)?;
            return Ok(step(
                self.run_human_agent(run, node_id, agent_ref, &question, timeout, fold)
                    .await?,
            ));
        }

        // `resolve_chain` moved ABOVE the join for SP-7b: the budget is derived from the
        // chain's largest context window, so the chain must be resolved before the
        // `## Context` section is rendered. It is still BELOW the human-backed `return`
        // above, which is the placement that matters — that arm resolves no chain at all, so
        // a human-backed role's zero token spend stays STRUCTURAL rather than measured.
        // Moving this line above that return would destroy the property this function's SP-6
        // s3 comment claims — and it does NOT do so silently, which was worth checking rather
        // than asserting. Hoisting it above the human branch reddens 19 tests in
        // `executor::tests::human_agent`, all with `UnknownChainRef { agent: "reviewer" }`:
        // a human-backed role is declared `chain: None` with no `(area, kind)` binding, so
        // `resolve_chain`'s `?` aborts the whole run before the branch can ask anybody
        // anything. So the guard here is the fixtures' own shape, not this paragraph. What is
        // NOT covered is a human-backed role that happens to HAVE a resolvable chain: for that
        // one the hoist would resolve a chain it must not, and only this comment would notice.
        let chain = self.registry.resolve_chain(agent, phase)?.to_string();

        // SP-7b. The turn's effect id for turn 0 — the same coordinates `agent_turn_output`
        // recomputes below, so the budget is keyed identically on every drive.
        //
        // ONE budget per agent NODE, not one per turn, and the key says so by pinning the
        // turn coordinate at 0. This half of the prompt — `system` — is assembled ONCE, here,
        // above the turn loop, and is turn-invariant; only `messages` grows, and the
        // transcript is out of scope (spec §2). Journaling inside the loop would make
        // `system` a function of the transcript and defeat the invariance the replay argument
        // rests on. See `Fold::context_budgets`.
        let budget_eid = effect_id(&node_id.0, 0, 0);
        let requested_context_bytes: usize = parts.context.iter().map(|(_, b)| b.len()).sum();

        // REPLAY FIRST. A journaled budget is read back and used verbatim, which is what makes
        // the cut a function of journaled state: on that path the window is never read at all,
        // so an operator editing a model's `context_window` between two drives of one run
        // cannot disturb a turn already BUDGETED. `GatewayConfig` carries no version field, so
        // nothing else would catch that edit.
        let journaled = fold.context_budgets.get(&budget_eid);

        // **And the same protection for a turn already dispatched UN-budgeted**, which the
        // integer alone cannot give. AC11 makes an in-window turn journal nothing durable, so
        // the absence of a budget row is indistinguishable from "not budgeted yet" — and this
        // slice made `max_context_window(chain)` an input to the prompt for the FIRST time, so
        // a window that shrinks between drives would retroactively CUT a turn already on the
        // wire: `agent_input_hash` stops matching the memo, `DeterminismViolation` comes back
        // terminal, and `force_wake` matches only `status = 'paused'`. That is the exact
        // unrecoverable class the M1 reversal was done to remove, and restoring the config
        // would not undo it — the spurious `ContextBudgeted` row is appended BEFORE the hash
        // is checked, so every later drive replays the poison.
        //
        // So the DECISION is fenced, not just the integer, and the journal already carries it:
        // the append at the bottom of this match always precedes the turn's `EffectRecorded`,
        // so `memo.contains(budget_eid) && !budgets.contains(budget_eid)` proves turn 0 was
        // dispatched un-budgeted and `parts.join()` is what must be reproduced. The key is the
        // memo's own — `agent_turn_output` computes `effect_id(node, turn, 0)` and this is that
        // id at `turn == 0`. Pinned by
        // `an_unbudgeted_turn_replays_after_the_window_shrinks_under_it`.
        //
        // It also removes the window read and the probe from every replay of an un-budgeted
        // node, which is the common case, though that is a side effect rather than the point.
        let dispatched_unbudgeted = journaled.is_none() && fold.memo.contains_key(&budget_eid);

        // `context_cut` is the MEASURED cut — `Some` on both budgeted arms (the journaled
        // replay and the fresh budget), `None` when the prompt went out whole. It rides on
        // `AgentRun` to the one disclosure channel that fires at the END of the node, the
        // output key, which is the whole ReAct loop away from here. The operator warn does
        // NOT ride: it fires inside the arm that produced the cut, beside the journal append,
        // because `Fold` is built once per drive and never refreshed — anything read back off
        // it here would be a stale answer on the very drive that decided.
        //
        // Only the WRITING drive warns, deliberately. A replay of a budgeted turn re-derives
        // the same cut from the journal, and warning again would report a degradation that
        // is not happening now — the same reasoning that keeps `ContextBudgeted` to one row
        // per node (AC3). The output key does NOT follow that rule and must not: it
        // describes the ANSWER, which is degraded on every drive that returns it — and that
        // is now asserted rather than argued. Until review it was not: `Some(c)` on the
        // journaled-replay arm below could be flipped to `None` with the whole suite green,
        // silently un-disclosing every RESUMED budgeted node.
        // `a_budgeted_turn_replays_after_the_window_changes_underneath_it` pins the mid-run
        // resume; `a_completed_budgeted_run_discloses_the_same_way_when_it_is_read_back` pins
        // the terminal one, which does not come through here at all.
        let (system, tools, context_cut) = match journaled {
            Some(record) => {
                let available = usize::try_from(record.budget_bytes).unwrap_or(usize::MAX);
                // The schemas the WRITING drive dropped, read back rather than re-decided —
                // see `replayed_plan`, which owns the reasoning. Re-running `plan_budget` here
                // made the replayed prompt a function of `CONTEXT_FLOOR_FRACTION`, a constant
                // the spec says exists to be re-tuned.
                let plan = replayed_plan(
                    available,
                    parts.authored.len(),
                    &parts.tools,
                    &record.dropped_tools,
                )
                .ok_or_else(|| {
                    // The plan called for an `OrchestratorError::Internal` here; there is no
                    // such variant. `DeterminismViolation` is the right one on the merits, not
                    // merely the available one: a journaled record that no longer describes
                    // this activation list means an input drifted (the authored text or the
                    // activated schemas), and drifted inputs change the prompt bytes — so
                    // `agent_turn_output` would raise this very error against this very effect
                    // id one step later, off the memo hash. Naming it here makes the two paths
                    // agree instead of inventing a second vocabulary for one condition.
                    OrchestratorError::DeterminismViolation {
                        node: node_id.clone(),
                        effect_id: budget_eid.clone(),
                    }
                })?;
                let (s, t, c) = parts.join_bounded(&plan);
                (s, t, Some(c))
            }
            // Turn 0 is already on the wire and was NOT budgeted, so `join()` is not "today's
            // path" here — it is the reproduction of a decision already taken, and the window
            // must not be read. See `dispatched_unbudgeted` above for why the two conditions
            // together prove it.
            None if dispatched_unbudgeted => {
                let (s, t) = parts.join();
                (s, t, None)
            }
            None => {
                // The window is read ONLY here — on a turn that has never been dispatched at
                // all. Every later drive takes one of the two arms above and never asks the
                // gateway.
                let window = self.gateway.max_context_window(&chain).await;
                // The un-budgeted prompt, priced by the SAME estimator selection will use,
                // over the joined form because that is what would be dispatched.
                // `join` consumes `parts`, so this measures a clone.
                let probe = build_chat_request(
                    &chain,
                    &render_unbounded_system(&parts),
                    vec![Message::text(MessageRole::User, query.as_str())],
                    parts.tools.clone(),
                );
                let unbounded = gateway::estimate_input_tokens_pessimistic(&probe.payload);
                match window {
                    Some(w) if unbounded > w => {
                        // The transcript's own weight comes off the budget rather than being
                        // budgeted: turn 0's transcript is the node input alone, and it is the
                        // one term of `messages` that IS turn-invariant, so charging it here
                        // keeps the reserve honest without making the budget a function of the
                        // growing transcript. What it does NOT buy is room for the transcript
                        // to GROW — see `available_context_bytes`, which records that limit and
                        // names the test that pins it.
                        let transcript = transcript_estimate(&[Message::text(
                            MessageRole::User,
                            query.as_str(),
                        )]);
                        // Can this turn be cut to fit at all, and if not, WHOSE refusal is it?
                        // `available_context_bytes` returning `None` and
                        // `BudgetRefusal::AuthoredOverBudget` are the same answer — no cut fits
                        // — and `FloorUnreachable` is the opposite one: a fitting cut exists at
                        // every context size, and none of them retains enough.
                        let budget = available_context_bytes(w, transcript).map(|available| {
                            plan_budget(
                                available,
                                parts.authored.len(),
                                &parts.tools,
                                &parts.context,
                            )
                            .map(|plan| (available, plan))
                        });
                        match budget {
                            // **No cut fits ⇒ the GATE's refusal, not SP-7b's.** This arm is why
                            // `a_budgeted_over_window_run_pauses_recoverably_rather_than_dying`
                            // and `an_over_every_window_prompt_is_refused_by_the_gate_budgeted_
                            // or_not` still pass unchanged: their fixture is the `authored` ≈
                            // 100% one (spec §3), a 100 000-byte system prompt, and `authored`
                            // is never cut, so no budget SP-7b can compute changes the outcome
                            // — which is what AC5 says.
                            //
                            // Falling through hands the unbounded prompt to selection, which
                            // skips every candidate and pauses with the SAME HOTL class naming
                            // each candidate's own window, its estimate and the remedy. Taking
                            // the floor pause here instead replaces that diagnosis with a
                            // strictly worse one that is also FALSE — it blames the dependency
                            // context and the 25% floor for a refusal neither caused, and names
                            // remedies (shorten the upstream output, split the node) that cannot
                            // work. Review found the first cut of this guard closing that hole
                            // only for `requested_context_bytes == 0`, which left it OPEN for
                            // the same agent plus one 100-byte dependency and made the
                            // diagnosis non-monotonic in the dependency size; keying on the
                            // CAUSE rather than on the context size closes both.
                            //
                            // Nothing is dispatched either way: the prompt is over the LARGEST
                            // window by this arm's own guard, which is the same predicate
                            // `ContextWindowGate` skips a candidate on.
                            None | Some(Err(BudgetRefusal::AuthoredOverBudget)) => {
                                let (s, t) = parts.join();
                                (s, t, None)
                            }
                            // A fitting cut exists and none of them reaches the floor. Refusing
                            // is SP-7b's own — and `None` for the retained figure, because
                            // this arm has RENDERED NOTHING to measure.
                            //
                            // It passed the literal `0` until review, defended by an argument
                            // on the wrong axis: `FloorUnreachable` does imply a floor above
                            // zero and therefore `requested > 0`, but that is a claim about
                            // the OTHER number and says nothing about how much would have
                            // survived. On this slice's own fixture it is wrong by most of the
                            // budget — a 100 023-byte dependency against a 4096-token window
                            // leaves `3 × (4096 − 256 − 2) = 11 514` bytes to render into, and
                            // the refusal is that even ALL of them are under the 25 006 the
                            // 25% floor demands. Stated as that bound rather than as a survivor
                            // count, since a survivor count is the thing this arm cannot know.
                            // "0 of 100 023 survive" reads as a total loss and puts the
                            // operator's remedy — shorten the upstream output by how much? — on
                            // a number nothing measured. Pinned by
                            // `the_planner_floor_refusal_reports_no_retained_figure_it_never_measured`.
                            Some(Err(BudgetRefusal::FloorUnreachable)) => {
                                return self
                                    .pause_context_floor(
                                        run,
                                        node_id,
                                        w,
                                        requested_context_bytes,
                                        None,
                                    )
                                    .await;
                            }
                            Some(Ok((available, plan))) => {
                                let (s, t, c) = parts.join_bounded(&plan);
                                // A plan is not proof of fit — `plan_budget`'s own doc says so
                                // — so the floor is decided on the MEASURED cut, and only here.
                                if !retained_meets_floor(c.requested_bytes, c.retained_bytes) {
                                    return self
                                        .pause_context_floor(
                                            run,
                                            node_id,
                                            w,
                                            c.requested_bytes,
                                            Some(c.retained_bytes),
                                        )
                                        .await;
                                }
                                // Journal BEFORE the model call, and use the LOCAL plan on this
                                // drive. `Fold` is built once per drive from one `journal.load`
                                // and is never refreshed, so reading this back off the fold here
                                // would read a STALE fold and recompute on the writing drive.
                                // This is `drive_expand_with`'s shipped shape: append, then use
                                // the local value.
                                self.append(
                                    run,
                                    JournalEvent::ContextBudgeted {
                                        node: node_id.clone(),
                                        effect_id: budget_eid.clone(),
                                        budget_bytes: available as u64,
                                        source_window: w,
                                        retained_bytes: c.retained_bytes as u64,
                                        dropped_deps: (c.deps_total - c.deps_shown) as u32,
                                        dropped_tools: plan.dropped_tools.clone(),
                                    },
                                )
                                .await?;
                                // SP-7b channel 4 — the operator, and the INSTRUMENT.
                                // `CONTEXT_FLOOR_FRACTION` is a judgment call with no evidence
                                // behind it; this is what is meant to replace the guess with a
                                // measurement, so it carries `requested` beside `retained` —
                                // the ratio, not just the survivor — which is the one figure
                                // the durable row does not.
                                //
                                // WARN rather than INFO: a degraded answer is a real reduction
                                // in the work product's quality, and an operator who never
                                // sees one cannot know it is happening. It is emitted once per
                                // budgeted NODE (this arm runs only on the writing drive), so
                                // it cannot become per-turn noise.
                                //
                                // In SP-DATA-5's clamp-warn style, and the fields are named to
                                // match: bare event, integers, the node as the correlation key
                                // — `RunPaused` carries no node, so a log line that omitted it
                                // could not be tied to anything in the journal.
                                // The MESSAGE is conditional because "reduced context" was a
                                // false report on the tool-only case: a turn whose context
                                // fitted whole and whose SCHEMAS were dropped reduced no
                                // context at all, and an operator reading the log — or an
                                // audit reading the row beside it — was told the wrong thing
                                // about which half was cut. Found by the whole-slice review.
                                // WHICH HALF was cut is a structured FIELD, not part of the
                                // message. The message stays static so it remains a stable
                                // filter (the capture helper and any log query match on it,
                                // and it must not collide with SP-DATA-5's clamp warn), while
                                // `cut` carries the discrimination. Interpolating the
                                // discrimination INTO the message was the first attempt and it
                                // silently broke the capture filter — a formatted message is
                                // not a stable key.
                                let cut = match (
                                    c.retained_bytes < c.requested_bytes,
                                    !plan.dropped_tools.is_empty(),
                                ) {
                                    (true, true) => "context+tools",
                                    (true, false) => "context",
                                    (false, true) => "tools",
                                    // Reachable: the budget bound the prompt without either
                                    // half losing bytes — the section fitted its share whole
                                    // and no schema was dropped.
                                    (false, false) => "neither",
                                };
                                tracing::warn!(
                                    node = %node_id.0,
                                    window = w,
                                    requested_bytes = c.requested_bytes,
                                    retained_bytes = c.retained_bytes,
                                    dropped_deps = c.deps_total - c.deps_shown,
                                    dropped_tools = plan.dropped_tools.len(),
                                    cut,
                                    "SP-7b: agent prompt context budgeted"
                                );
                                (s, t, Some(c))
                            }
                        }
                    }
                    // Fits, or an unknown chain: today's path exactly, through the SAME
                    // `PromptParts::join` that `assemble_prompt` calls — so an in-window
                    // prompt is byte-identical to the pre-SP-7b one AND provably so, since the
                    // drift guard
                    // `the_model_context_section_is_unbounded_and_joins_exactly_as_before`
                    // pins the code this line runs.
                    _ => {
                        let (s, t) = parts.join();
                        (s, t, None)
                    }
                }
            }
        };

        let ar = AgentRun {
            run,
            node_id,
            chain,
            system,
            tools,
            fold,
            agent_tools: agent.tools.clone(),
            agent_grants: agent.grants.clone(),
            confirm_tools: agent.confirm_tools.clone(),
            confirm_timeout: agent.confirm_timeout,
            tool_limits: agent.tool_limits.clone(),
            min_output_tokens: agent.min_output_tokens,
            context_cut,
        };

        let mut messages: Vec<Message> = vec![Message::text(MessageRole::User, query)];
        let mut node_started = fold.started.contains(node_id);

        // Best-effort hook (§15): fire `on_agent_started` once, gated on the same
        // `!node_started` condition that guards the `NodeStarted` append — so a
        // resume replay of an already-started agent node does not re-fire it.
        if !node_started && let Some(h) = &self.hooks {
            h.on_agent_started(run, node_id, &agent_ref.0, &ar.chain)
                .await;
        }

        // AG-15: how many times the model has asked for each tool so far in THIS invocation,
        // in transcript order. Rebuilt from zero on every drive and advanced over every turn
        // — the memoized ones the journal replays as well as live ones — so it is a function
        // of the journal alone, never of what this process happened to see. That is the
        // replay-safety the call ceiling rests on: a fresh worker resuming the run counts the
        // same calls. Pinned by `the_call_ceiling_survives_a_resume_on_a_fresh_executor`.
        let mut tool_calls_made: std::collections::HashMap<String, u32> =
            std::collections::HashMap::new();

        for turn in 0..self.max_steps {
            // Transcript compaction (gh#102): keep the transcript from busting
            // the window by dropping stale turns up front. Pure function of
            // the journal-derived list — same input, same output, every drive.
            if let Some((compacted, _)) = crate::agent::prompt::compact_transcript(&messages, 6) {
                messages = compacted;
            }
            // Produce this turn's model output — memoized replay or a live call.
            let turn_output = match self
                .agent_turn_output(&ar, turn, &messages, &mut node_started)
                .await?
            {
                ToolOutcome::Ok(output) => output,
                ToolOutcome::Failed(failure) => return Ok(AgentStep::Failed(failure)),
                ToolOutcome::Paused(reason) => return Ok(AgentStep::Paused(reason)),
            };

            let tool_calls: Vec<ToolCall> = serde_json::from_value(
                turn_output
                    .get("tool_calls")
                    .cloned()
                    .unwrap_or(serde_json::json!([])),
            )?;
            if tool_calls.is_empty() {
                // gh#202: a `length` turn is a token-cap truncation, not a
                // final answer — fail the node rather than completing with
                // the partial text. Reported through the turn output's
                // `finish_reason` key so a journaled replay decides the same.
                let truncated =
                    turn_output.get("finish_reason").and_then(|v| v.as_str()) == Some("length");
                if truncated {
                    let message = OrchestratorError::AgentTruncated {
                        node: node_id.clone(),
                    }
                    .to_string();
                    self.append(
                        run,
                        JournalEvent::NodeFailed {
                            node: node_id.clone(),
                            error: message.clone(),
                        },
                    )
                    .await?;
                    return Ok(AgentStep::Failed(message));
                }
                return self.finish_agent(&ar, &turn_output).await;
            }

            // Not a final answer → execute this turn's tool calls and extend the
            // transcript. A tool failure ends the node (already journaled).
            match self
                .run_agent_tools(&ar, turn, &turn_output, &mut tool_calls_made)
                .await?
            {
                ToolOutcome::Ok(turn_messages) => messages.extend(turn_messages),
                ToolOutcome::Failed(failure) => return Ok(AgentStep::Failed(failure)),
                ToolOutcome::Paused(reason) => return Ok(AgentStep::Paused(reason)),
            }
        }

        // Ran out of steps without a final answer.
        let message = OrchestratorError::AgentMaxStepsExceeded {
            node: node_id.clone(),
        }
        .to_string();
        self.append(
            run,
            JournalEvent::NodeFailed {
                node: node_id.clone(),
                error: message.clone(),
            },
        )
        .await?;
        Ok(AgentStep::Failed(message))
    }

    /// AG-8 #141 — a human-backed role that lists tools: a ReAct loop with a human turn.
    ///
    /// Each round is one `run_human_agent` at the round's own wait id (`{node}/{turn}`),
    /// so an `AgentAwaited`/`AgentAnswered` pair exists per round — with its own SLA
    /// deadline, redaction, pause and decided-hook bookkeeping — and the round's answer
    /// is read in the model contract: if it parses as a JSON object carrying a
    /// `tool_calls` array, the calls dispatch through [`run_agent_tools`] (ALL effect
    /// classes, the SP-4 authorization gate, confirm gates, idempotency keys — one code
    /// path, no special-casing) and their results join the question's context for the next
    /// round; the first round that produces no tool calls is the final answer, in today's
    /// `{text, actor}` shape. A round whose answer does not parse as such an object is
    /// likewise final, with the raw text as the output — a tool-less human notice never
    /// breaks because JSON parsing failed somewhere.
    ///
    /// Zero token spend is structural here too: no chain is resolved, no gateway is
    /// touched, and `ar.chain` is empty (dispatch reads no chain field — only the model
    /// turn's `agent_input_hash`/`agent_turn_output` do, and there is no model turn).
    /// The loop is bounded by `max_steps`, like the model loop's, so a human who never
    /// converges hits the same `AgentMaxStepsExceeded` node instead of asking forever.
    ///
    /// Arity is allowed like [`drive_agent`]'s: each parameter is a distinct
    /// invocation input passed positionally at one call site.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_human_agent_react(
        &self,
        run: RunId,
        node_id: &NodeId,
        agent_ref: &AgentRef,
        agent: &AgentDefinition,
        parts: &PromptParts,
        input: &serde_json::Value,
        context: &[(ContextKey, serde_json::Value)],
        fold: &Fold,
    ) -> Result<AgentStep, OrchestratorError> {
        let ar = AgentRun {
            run,
            node_id,
            chain: String::new(),
            system: parts.authored.clone(),
            tools: parts.tools.clone(),
            fold,
            agent_tools: agent.tools.clone(),
            agent_grants: agent.grants.clone(),
            confirm_tools: agent.confirm_tools.clone(),
            confirm_timeout: agent.confirm_timeout,
            tool_limits: agent.tool_limits.clone(),
            min_output_tokens: agent.min_output_tokens,
            context_cut: None,
        };
        // Context the NEXT round's question carries: the dependency context, the tool
        // schemas (so the human can name the right verb), then — as rounds accrue — each
        // tool result. Every entry is run data for the question's truncation rules.
        let mut round_context: Vec<(ContextKey, serde_json::Value)> = context.to_vec();
        round_context.push((
            ContextKey("tools".into()),
            serde_json::to_value(&parts.tools).unwrap_or(serde_json::json!([])),
        ));
        let mut calls_made: std::collections::HashMap<String, u32> =
            std::collections::HashMap::new();

        for turn in 0..self.max_steps {
            let round_id = NodeId(format!("{}/{}", node_id.0, turn));
            let (question, timeout) = self.human_question_for(agent_ref, input, &round_context)?;
            match self
                .run_human_agent(run, &round_id, agent_ref, &question, timeout, fold)
                .await?
            {
                super::NodeExec::Failed { message, .. } => {
                    return Ok(AgentStep::Failed(message));
                }
                super::NodeExec::Paused { reason } => {
                    return Ok(AgentStep::Paused(reason));
                }
                super::NodeExec::Completed(output) => {
                    let raw_text = output["text"].as_str().unwrap_or_default().to_string();
                    match human_tool_turn(&raw_text) {
                        None => return Ok(AgentStep::Completed(output)),
                        Some(parsed) => {
                            let calls: Vec<ToolCall> = serde_json::from_value(
                                parsed
                                    .get("tool_calls")
                                    .cloned()
                                    .unwrap_or(serde_json::json!([])),
                            )?;
                            if calls.is_empty() {
                                // JSON-shaped with no calls: a deliberate "done". The
                                // `text` key carries the final wording, like a model
                                // turn's text; without it the raw answer is the output.
                                let text = parsed
                                    .get("text")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or(raw_text.as_str())
                                    .to_string();
                                let actor =
                                    output["actor"].as_str().unwrap_or_default().to_string();
                                return Ok(AgentStep::Completed(self.redact(&serde_json::json!({
                                    "text": text,
                                    "actor": actor,
                                }))));
                            }
                            match self
                                .run_agent_tools(&ar, turn, &parsed, &mut calls_made)
                                .await?
                            {
                                ToolOutcome::Failed(failure) => {
                                    return Ok(AgentStep::Failed(failure));
                                }
                                ToolOutcome::Paused(reason) => {
                                    return Ok(AgentStep::Paused(reason));
                                }
                                ToolOutcome::Ok(messages) => {
                                    for message in messages {
                                        if let MessageContent::ToolResult {
                                            tool_call_id,
                                            content,
                                        } = message.content
                                        {
                                            round_context.push((
                                                ContextKey(format!("tool:{tool_call_id}")),
                                                serde_json::Value::String(content),
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Ran out of steps without a final answer — the same terminal the model loop
        // hits, journaled the same way.
        let message = OrchestratorError::AgentMaxStepsExceeded {
            node: node_id.clone(),
        }
        .to_string();
        self.append(
            run,
            JournalEvent::NodeFailed {
                node: node_id.clone(),
                error: message.clone(),
            },
        )
        .await?;
        Ok(AgentStep::Failed(message))
    }

    /// SP-7b's floor: refuse rather than answer from almost nothing.
    ///
    /// **Which refusal this is, since the run has two and both name the window.** This one
    /// fires only when a cut that FITS exists and no such cut retains enough of the dependency
    /// bodies (`BudgetRefusal::FloorUnreachable`, or the measured post-render check). When no
    /// cut can fit — the authored half alone overruns the budget, or the transcript plus the
    /// output reserve already fills the window — the un-cut prompt goes to selection and the
    /// per-candidate `ContextWindowGate` refuses it instead, which is strictly better
    /// information. The `context budget: ` prefix is how a reader (and a test) tells the two
    /// apart; `the_context_floor_pause_is_recoverable_and_spends_nothing` asserts this one's
    /// whole shape.
    ///
    /// `resume_after: None` is the HOTL pause class, and it is the SAME class the M1 reversal
    /// established for an over-window run — deliberately, because the alternative was just
    /// removed for being unrecoverable: `force_wake` matches only `status = 'paused'`,
    /// `torii run wake` reports "not queued", and `submit` refuses a used id, so a
    /// `NodeFailed` here would leave every completed node's memo and spend durable and
    /// unreachable. That property was shipped on prose until the test above existed: the only
    /// test that reached this function keyed on a window substring the GATE's message carries
    /// too, so flipping `resume_after` to `Some(t)` or adding a `NodeFailed` beside the pause
    /// left the whole suite green.
    ///
    /// The remedy this names is a config change, so no deadline is carried: nothing about
    /// waiting makes a model's window bigger, and a timed wake would return the run to the
    /// identical refusal forever.
    ///
    /// `pause_awaiting` (`signal.rs`) is the same six lines and could not be reused: it
    /// returns `NodeExec` and `drive_agent` returns `AgentStep`. The `NodeFailed`-free shape
    /// is the part worth watching when editing either.
    ///
    /// **`retained` is an `Option` because only ONE of the two callers measured anything.**
    /// The post-render check hands over a real `ContextCut::retained_bytes`; the planner's
    /// `FloorUnreachable` refuses before the section is rendered at all, and it used to pass
    /// the literal `0` — an operator-facing claim that nothing would survive, which on this
    /// slice's own fixture is wrong by most of the budget (the arm's own comment does the
    /// arithmetic). Whichever number this function is given, it must be one somebody
    /// measured, so the un-measured caller says so instead.
    async fn pause_context_floor(
        &self,
        run: RunId,
        node_id: &NodeId,
        window: u32,
        requested: usize,
        retained: Option<usize>,
    ) -> Result<AgentStep, OrchestratorError> {
        let pct = (orchestrator_core::CONTEXT_FLOOR_FRACTION * 100.0).round() as u32;
        // What survived, or — when nothing was rendered — what the planner DID establish: of
        // the cuts that fit this window, none clears the floor. Both verdicts name the same
        // window and the same floor and are followed by the same remedies, so the two
        // refusals stay ONE message with one shape rather than diverging into two — including
        // the `{window}-token context window` substring the guard tests key on.
        let verdict = match retained {
            Some(bytes) => format!(
                "only {bytes} of them survive a budget for the largest model in this chain \
                 ({window}-token context window) — under the {pct}% floor"
            ),
            None => format!(
                "there is no cut of it that fits a budget for the largest model in this \
                 chain ({window}-token context window) and still clears the {pct}% floor"
            ),
        };
        // The node is NAMED in the reason, which the plan's draft of this message did not do.
        // It is not decoration: `JournalEvent::RunPaused` carries only `{reason,
        // resume_after}` and no node, so the durable row an operator reads back — through
        // `torii run status` or `list_paused` — has nothing else to say WHICH node's context
        // busted. (`RunOutcome`'s `PauseInfo` does carry the node, but that is in-process and
        // gone by the time anyone runs a command.) The `context budget: ` prefix stays at the
        // front, since that is the wording the guard tests key on.
        let reason = format!(
            "context budget: node {node}'s dependency context is {requested} bytes and \
             {verdict}, so the reply would be built on almost nothing. Waiting does not move \
             this: shorten the upstream output, split the node, or put a model with a larger \
             window in this chain.",
            node = node_id.0
        );
        self.append(
            run,
            JournalEvent::RunPaused {
                reason: reason.clone(),
                resume_after: None,
            },
        )
        .await?;
        Ok(AgentStep::Paused(reason))
    }

    /// Produce one ReAct turn's model output: a memoized turn replays from the
    /// journal (no gateway call; a hash mismatch is a fatal `DeterminismViolation`);
    /// otherwise a live turn runs `NodeStarted` (once, tracked in `node_started`) →
    /// gateway → `EffectRecorded`. The inner `Result` is the turn's output value, or a
    /// node-level failure message (a gateway error, already journaled `NodeFailed`).
    ///
    /// There is no window pre-check here any more. It used to run first, testing this
    /// turn's prompt against `min_context_window(chain)` — the chain's SMALLEST window —
    /// and failing the node before dispatch. SP-7a moved that question to the gateway's
    /// `ContextWindowGate`, which asks it per CANDIDATE, so on an UNBUDGETED run a chain
    /// of `[128k, 8k]` now serves a 20k prompt the primary can hold instead of refusing
    /// it against the 8k entry. An over-EVERY-window prompt is still a terminal node
    /// failure, but it arrives as an `AllGated` naming each candidate's own window and
    /// the remedy, and selection still refuses it before any provider is called — so the
    /// "halts before spending" property the pre-check had is preserved rather than traded
    /// away.
    ///
    /// **A BUDGETED run gets the same benefit, and it did not at first.** SP-DATA-5's
    /// clamp — the sibling module `executor/dispatch.rs` — runs before `Gateway::execute`
    /// and bounds `max_tokens` by a window term, and for one day that term was
    /// `min_context_window(chain) − est`: the chain MINIMUM, the very figure SP-7a exists
    /// to stop trusting. On the `[128k, 8k]` example it saturated to 0, fell under
    /// `MIN_OUTPUT_TOKENS`, and refused inside the orchestrator before the gate ran at
    /// all. The SP-7a follow-on made the term
    /// `min_serving_context_window(chain, est) − est` — the smallest window that can
    /// actually HOLD the request, which is exactly the set the gate admits — so the clamp
    /// no longer pre-empts it. See
    /// `a_budgeted_run_serves_a_prompt_only_the_larger_model_can_hold`.
    ///
    /// The residual, which is smaller but real: the bound is still chain-wide rather than
    /// per-selected-candidate, so on a heterogeneous chain a budgeted reply is capped by
    /// the smallest SERVING window rather than the winner's. Bounding by the SELECTED
    /// candidate is the clamp spec's §8 item and needs the run's budget inside the
    /// gateway.
    async fn agent_turn_output(
        &self,
        ar: &AgentRun<'_>,
        turn: usize,
        messages: &[Message],
        node_started: &mut bool,
    ) -> Result<ToolOutcome<serde_json::Value>, OrchestratorError> {
        let eid = effect_id(&ar.node_id.0, turn as u64, 0);
        let ih = agent_input_hash(&ar.chain, &ar.system, messages, &ar.tools)?;

        if let Some((recorded_ih, output)) = ar.fold.memo.get(&eid) {
            if recorded_ih != &ih {
                return Err(OrchestratorError::DeterminismViolation {
                    node: ar.node_id.clone(),
                    effect_id: eid,
                });
            }
            return Ok(ToolOutcome::Ok(self.materialize(output).await?));
        }

        // Live turn.
        //
        // SP-7a's deletion moved TWO observable events past this line, not one. The halt
        // returned ABOVE this block, so an over-window agent node used to journal
        // `[RunStarted, NodeFailed]` with no `NodeStarted` between them and fire neither
        // `on_node_started` nor `on_agent_turn`. Now it journals
        // `[RunStarted, NodeStarted, NodeFailed]` and fires both. That is the intended
        // shape — a node that reaches dispatch IS started, and an attempted turn IS a
        // turn — but it is a real change for every observer: `fold.started`, `torii
        // status` / `list_paused`, and any hook that counts or bills turns. Pinned by
        // `an_over_window_agent_prompt_fails_the_node_with_the_gateways_diagnosis`, which
        // asserts the journal shape and the hook count so a re-introduced pre-dispatch
        // halt reddens on the property rather than only on message wording.
        if !*node_started {
            self.append(
                ar.run,
                JournalEvent::NodeStarted {
                    node: ar.node_id.clone(),
                },
            )
            .await?;
            *node_started = true;
        }
        // Best-effort hook (§15): a LIVE turn about to dispatch (a memoized replay
        // returned above) — so a resume never re-fires a replayed turn. It used to
        // say "and an over-budget turn already halted" too; SP-7a deleted that halt,
        // and an over-window turn now fires this hook and then fails at the gateway.
        if let Some(h) = &self.hooks {
            h.on_agent_turn(ar.run, ar.node_id, turn).await;
        }
        // Correlation id (gh#106): the turn's effect id links the gateway
        // trace back to this journaled effect.
        let mut request = build_chat_request_with_correlation(
            &ar.chain,
            &ar.system,
            messages.to_vec(),
            ar.tools.clone(),
            Some(eid.0.clone()),
        );
        // AG-8 #154: the agent's floor rides the turn request as its `max_tokens`
        // cap. The builder leaves it `None` (model default); only this producer
        // knows any floor exists. `max_tokens` is not part of the agent's
        // determinism key, so memo replay is unaffected by the floor.
        if let Some(floor) = ar.min_output_tokens
            && let Payload::Chat { max_tokens, .. } = &mut request.payload
        {
            *max_tokens = Some(floor);
        }
        // SP-DATA-5: the token ledger rides as the chokepoint's own `Meter` view rather
        // than the (private, `mod.rs`-owned) `Fold`, so `dispatch_model_turn` stays
        // independent of the fold's shape — and matches the chokepoint's own signature.
        // It must be the LIVE view and not a pair of scalars: a ReAct node dispatches
        // once PER TURN inside a single drive, so a frozen `spent` would let an agent
        // burn all `max_steps` turns against the ledger as it stood before turn 0.
        // SP-OPS-1.3: the retry bound rides as a SCALAR for the same reason the ledger
        // rides as a `Meter` — `dispatch_model_turn` stays independent of the fold's shape.
        self.dispatch_model_turn(
            ar.run,
            ar.node_id,
            turn,
            eid,
            ih,
            request,
            &ar.fold.meter(),
            ar.fold.attempts_for(ar.node_id),
        )
        .await
    }

    /// Finalize a completed agent node: journal `NodeCompleted` once (guarded on
    /// resume) and return the canonical `{model, text}` output — plus SP-7b's
    /// `context_budgeted: true` when this node's context was cut to fit the window.
    ///
    /// **The third key is ADDITIVE and that is load-bearing.** The output stays
    /// `{"model", "text"}` plus one key, so an unmodified `BranchCond::TextContains`
    /// consumes a degraded answer exactly as before — the same discipline SP-6 s3 used
    /// when it added `actor` to a human-backed agent's output. A consumer that wants to
    /// treat a degraded answer differently opts IN by reading the key; one that does not
    /// is not broken by its arrival.
    ///
    /// **Emitted only when the turn was degraded**, so an in-window turn's output is
    /// byte-identical to the pre-SP-7b one (AC11). Emitting `false` on every turn would be
    /// tidier to consume and would break that, and it would also make the key useless as a
    /// signal in a graph whose nodes predate the slice.
    async fn finish_agent(
        &self,
        ar: &AgentRun<'_>,
        turn_output: &serde_json::Value,
    ) -> Result<AgentStep, OrchestratorError> {
        if !ar.fold.completed.contains(ar.node_id) {
            self.append(
                ar.run,
                JournalEvent::NodeCompleted {
                    node: ar.node_id.clone(),
                },
            )
            .await?;
        }
        let text = turn_output.get("text").cloned().unwrap_or_default();
        let model = turn_output
            .get("model")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let mut out = serde_json::json!({ "model": model, "text": text });
        // SP-7b channel 3. `insert` on the object rather than a second `json!` literal, so the
        // budgeted and un-budgeted shapes here cannot drift apart: one literal, one optional
        // key added to it.
        //
        // That keeps THIS function's two shapes in step; it does NOT make this the only place
        // a completed Agent node's output is built. `project_agent_outputs`
        // (`executor/support.rs`) rebuilds it on the terminal-resume path, and review caught
        // the first cut of this slice shipping the key here and not there — so a completed
        // degraded node read back through `start()` reported as un-degraded. The two sites are
        // held in step by argument, not by construction, so a change to either belongs in both:
        // `a_completed_budgeted_run_discloses_the_same_way_when_it_is_read_back` is the guard.
        if ar.context_cut.is_some()
            && let Some(obj) = out.as_object_mut()
        {
            obj.insert(
                "context_budgeted".to_string(),
                serde_json::Value::Bool(true),
            );
        }
        Ok(AgentStep::Completed(out))
    }

    /// Execute (or replay) one ReAct turn's tool calls and return the transcript
    /// messages to append (the assistant turn + each tool result). Each Pure tool
    /// call is a Pure effect `effect_id(node_id, turn, k+1)`: a memo hit replays it
    /// (no re-execution), a hash mismatch is a `DeterminismViolation` (fatal outer
    /// `Err`). The inner `Result` is the turn's messages, or a tool's failure
    /// message (already journaled `NodeFailed`) — the same shape as a Map child.
    ///
    /// `calls_made` is the invocation's per-tool request count so far (AG-15); every call
    /// here advances it BEFORE it is executed or replayed, so the k-th request for a tool
    /// sees `k − 1` prior requests whichever path it takes.
    async fn run_agent_tools(
        &self,
        ar: &AgentRun<'_>,
        turn: usize,
        turn_output: &serde_json::Value,
        calls_made: &mut std::collections::HashMap<String, u32>,
    ) -> Result<ToolOutcome<Vec<Message>>, OrchestratorError> {
        let assistant_text = turn_output
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let tool_calls: Vec<ToolCall> = serde_json::from_value(
            turn_output
                .get("tool_calls")
                .cloned()
                .unwrap_or(serde_json::json!([])),
        )?;
        let mut out = vec![Message {
            role: MessageRole::Assistant,
            content: MessageContent::Text {
                text: assistant_text,
            },
            tool_calls: tool_calls.clone(),
            attachments: Vec::new(),
        }];
        for (k, call) in tool_calls.iter().enumerate() {
            let teid = effect_id(&ar.node_id.0, turn as u64, k + 1);
            let made = calls_made.entry(call.name.clone()).or_insert(0);
            let calls_before = *made;
            *made = made.saturating_add(1);
            let value = match self
                .execute_tool_effect(ar, &teid, call, calls_before)
                .await?
            {
                ToolOutcome::Ok(value) => value,
                ToolOutcome::Failed(failure) => return Ok(ToolOutcome::Failed(failure)),
                ToolOutcome::Paused(reason) => return Ok(ToolOutcome::Paused(reason)),
            };
            out.push(Message::tool_result(call.id.clone(), value.to_string()));
        }
        Ok(ToolOutcome::Ok(out))
    }

    /// Execute (or replay) ONE tool call as a durable effect, dispatched by its
    /// [`EffectClass`] (§7.1). The outer `Result` is a fatal journal/CAS/
    /// determinism error; the inner `Result` is the tool's output value, or its
    /// failure message (already journaled `NodeFailed`, same shape as a turn).
    ///
    /// - **Pure** — a memo hit replays (never re-executes); a miss executes and
    ///   records `observation: None`.
    /// - **Observation** — a memo hit replays only while FRESH (`fetched_at + ttl`
    ///   has not lapsed per the injected `Clock`); a stale hit (or a miss) re-reads
    ///   and appends a superseding record with fresh [`ObservationMeta`].
    /// - **Mutation** — a memo hit (Intent+Recorded) replays; a miss executes and
    ///   records `class: Mutation`. The two-phase Intent and in-doubt reconcile
    ///   land in slice-4 Tasks 8–9.
    ///
    /// `calls_before` is how many times this invocation's model asked for `call.name`
    /// before this call (AG-15's call ceiling — see `run_agent_tools`).
    async fn execute_tool_effect(
        &self,
        ar: &AgentRun<'_>,
        teid: &EffectId,
        call: &ToolCall,
        calls_before: u32,
    ) -> Result<ToolOutcome<serde_json::Value>, OrchestratorError> {
        // Unparseable `arguments` degrade to `Null` (a deliberate, currently-safe
        // posture): the gate then derives an EMPTY `need` (so it passes), but every
        // tool's `call` fail-closes on missing/invalid args and a non-overriding tool
        // falls back to its static surface — so no unauthorized side effect escapes. A
        // future strict mode could instead deny outright on unparseable args.
        let args: serde_json::Value =
            serde_json::from_str(&call.arguments).unwrap_or(serde_json::Value::Null);
        let tih = tool_input_hash(&call.name, &call.arguments);
        let spec = self.tools.spec_of(&call.name);
        let class = spec
            .as_ref()
            .map(|s| s.effect_class)
            .unwrap_or(EffectClass::Pure);

        // Memo hit: replay, unless it is a STALE Observation (fall through to a
        // live re-read). The determinism fence guards every replay.
        if let Some((recorded_ih, output)) = ar.fold.memo.get(teid) {
            if recorded_ih != &tih {
                return Err(OrchestratorError::DeterminismViolation {
                    node: ar.node_id.clone(),
                    effect_id: teid.clone(),
                });
            }
            let stale = class == EffectClass::Observation && !self.observation_fresh(ar, teid);
            if !stale {
                return Ok(ToolOutcome::Ok(self.materialize(output).await?));
            }
        }

        // SP-4 s1 authorization gate: the acting agent must LIST this tool AND hold a
        // grant covering the concrete permissions THIS call needs. Denials are fed
        // back to the agent (recorded as a Pure effect ⇒ replayed on resume). Runs on
        // the LIVE path only — a memo hit above already replayed a recorded allow/deny.
        //
        // Fail asymmetry: an *unauthorized* call is a SOFT, recoverable denial fed back
        // to the agent (policy violation — the agent can adapt), whereas an *unknown*
        // tool (listed+granted but absent from the ToolRegistry) HARD-fails the node via
        // `execute_ctx` → `UnknownTool` (a misconfiguration — loud, not recoverable).
        let need = self.tools.required_of(&call.name, &args);
        let no_grant = orchestrator_core::Permissions::default();
        let grant = ar.agent_grants.get(&call.name).unwrap_or(&no_grant);
        let listed = ar.agent_tools.iter().any(|t| t == &call.name);
        if !(listed && grant.covers(&need)) {
            // Model-facing reason stays TERSE: NEVER enumerate the grant (the
            // allowlist) into the transcript/journal — the denied party IS the model,
            // and handing it the full allowlist invites a redirect to another granted
            // resource (confused-deputy / injection surface). Operators get the full
            // need/grant via the debug log.
            let detail = if !listed {
                format!("tool '{}' is not available to this agent", call.name)
            } else {
                format!(
                    "the requested access for tool '{}' is not permitted by its grant",
                    call.name
                )
            };
            tracing::debug!(tool = %call.name, ?need, ?grant, listed, "tool permission denied");
            return self
                .record_denied_effect(ar, teid, call, &tih, "permission_denied", detail)
                .await;
        }

        // AG-15 call ceiling: once the model has asked for this tool `ceiling` times in this
        // invocation, every further call is refused — terse, Pure, memoized, exactly like
        // the s1 denial above (which it follows, so an unlisted tool is still reported as
        // unavailable rather than as rate-limited). It precedes confirm-before-run, so a
        // person is never asked to approve a call that would be refused anyway. The detail
        // names no number: the model needs to know to stop, not how the limit is set.
        if let Some(&ceiling) = ar.tool_limits.get(&call.name)
            && calls_before >= ceiling
        {
            let detail = format!(
                "tool '{}' has reached its call limit for this agent",
                call.name
            );
            return self
                .record_denied_effect(ar, teid, call, &tih, "call_limit_reached", detail)
                .await;
        }

        // SP-4 s3 workspace confinement: when a per-run jail is wired, every concrete path
        // THIS (s1-authorized) call declares must resolve WITHIN it. A declared escape is a
        // terse denial — recorded Pure (like the s1 denial), no side effect, replayed on
        // resume. The jail BINDS the abstract grant to a live per-run dir + canonicalizes
        // real paths (per-run isolation + symlink defense — what s1's lexical `covers`
        // cannot do). In-process ambient authority means this confines the DECLARED surface;
        // a tool bypassing the shared helper is the (deferred) subprocess sandbox's job.
        if !need.paths.is_empty()
            && let Some(root) = self.workspace_root_for(ar.run)?
        {
            for p in &need.paths {
                if crate::agent::workspace::confine(&root, p).is_err() {
                    tracing::debug!(tool = %call.name, path = %p, "workspace jail escape denied");
                    let detail = format!(
                        "the requested path for tool '{}' is outside its workspace",
                        call.name
                    );
                    return self
                        .record_denied_effect(ar, teid, call, &tih, "permission_denied", detail)
                        .await;
                }
            }
        }

        // AG-15 confirm-before-run: LAST of the gates, so a person is only ever asked about
        // a call the agent is permitted to make and that stays inside its workspace — and
        // BEFORE the live path below, so nothing (not even a Mutation's `EffectIntent`)
        // happens until a human has said yes. A rejection or expiry is recorded exactly like
        // a permission denial (a Pure effect, replayed on resume); a pending decision pauses
        // the run durably.
        //
        // A standing `EffectIntent` for this call settles the question: an intent is only
        // ever journaled AFTER an approval, so the side effect may already have happened.
        // That call is IN DOUBT and goes straight to `mutation_tool_effect`'s reconcile —
        // re-judging it here (a resume past the deadline, or a later corrective rejection)
        // would journal a `not_confirmed` refusal over a call that may have run.
        if ar.confirm_tools.iter().any(|t| t == &call.name) && !ar.fold.intents.contains_key(teid) {
            match self
                .confirm_tool_call(
                    ar.run,
                    ar.node_id,
                    ar.fold,
                    teid,
                    call,
                    &tih,
                    ar.confirm_timeout,
                )
                .await?
            {
                super::tool_policy::Confirmation::Approved => {}
                super::tool_policy::Confirmation::Refused(detail) => {
                    return self
                        .record_denied_effect(ar, teid, call, &tih, "not_confirmed", detail)
                        .await;
                }
                super::tool_policy::Confirmation::Paused(reason) => {
                    return Ok(ToolOutcome::Paused(reason));
                }
            }
        }

        // Live path. A Mutation is two-phase (Intent → side effect → Recorded,
        // §7.3); Pure/Observation record directly (Observations carry
        // freshness/provenance so a later resume can decide replay-vs-re-read).
        match class {
            EffectClass::Mutation => self.mutation_tool_effect(ar, teid, call, args, &tih).await,
            _ => {
                let observation = (class == EffectClass::Observation).then(|| ObservationMeta {
                    fetched_at: self.clock.now(),
                    ttl_secs: spec.as_ref().and_then(|s| s.ttl_secs).unwrap_or(0),
                    source: spec
                        .as_ref()
                        .and_then(|s| s.source.clone())
                        .unwrap_or_else(|| call.name.clone()),
                });
                self.record_tool_effect(
                    ar,
                    teid,
                    call,
                    args,
                    &tih,
                    &idempotency_key(teid, &tih),
                    (class, observation),
                )
                .await
            }
        }
    }

    /// The live path for a Mutation effect (§7.3). A resume that finds a standing
    /// `EffectIntent` with no `EffectRecorded` (`teid ∈ fold.intents`) is IN-DOUBT
    /// and reconciles — never blind re-runs. Otherwise (never ran) it is two-phase:
    /// journal an `EffectIntent` BEFORE the side effect, then execute and record.
    async fn mutation_tool_effect(
        &self,
        ar: &AgentRun<'_>,
        teid: &EffectId,
        call: &ToolCall,
        args: serde_json::Value,
        tih: &str,
    ) -> Result<ToolOutcome<serde_json::Value>, OrchestratorError> {
        if ar.fold.intents.contains_key(teid) {
            return self.reconcile_in_doubt(ar, teid, call, args, tih).await;
        }
        // The effective idempotency key: the tool's author key (a domain ref) if it
        // overrides `Tool::idempotency_key`, else the structural
        // `sha256(effect_id | args_hash)`. Journaled in the Intent AND threaded to the
        // tool via `call_ctx` (so the tool sends the SAME key to its external API); on
        // an in-doubt resume `reconcile_in_doubt` READS this journaled key back.
        let key = self
            .tools
            .idempotency_key_of(&call.name, &args)
            .unwrap_or_else(|| idempotency_key(teid, tih));
        self.append(
            ar.run,
            JournalEvent::EffectIntent {
                node: ar.node_id.clone(),
                effect_id: teid.clone(),
                idempotency_key: key.clone(),
                args_hash: tih.to_string(),
                seq: 0,
            },
        )
        .await?;
        self.record_tool_effect(
            ar,
            teid,
            call,
            args,
            tih,
            &key,
            (EffectClass::Mutation, None),
        )
        .await
    }

    /// Reconcile an in-doubt Mutation on resume (§7.3): ask the per-tool
    /// [`ReconcileProvider`] (absent ⇒ `Indeterminate`) whether the side effect
    /// already applied, and never guess.
    /// - `Confirmed(output)` → record it from the provider's output; do NOT re-run.
    /// - `NotApplied` → run the effect now (the standing Intent already covers it,
    ///   so no second Intent is journaled).
    /// - `Indeterminate` → journal `RunPaused` and pause loud.
    async fn reconcile_in_doubt(
        &self,
        ar: &AgentRun<'_>,
        teid: &EffectId,
        call: &ToolCall,
        args: serde_json::Value,
        tih: &str,
    ) -> Result<ToolOutcome<serde_json::Value>, OrchestratorError> {
        // SP-4 s5: READ the effective key the live run journaled in the Intent (an
        // author override or the structural key) rather than recompute it, so the
        // reconciler queries the provider under the SAME key the tool sent to its
        // external API. The fallback is unreachable in practice (this arm runs only
        // when `teid ∈ fold.intents`); it keeps the recompute as a defensive default.
        let key = ar
            .fold
            .intents
            .get(teid)
            .cloned()
            .unwrap_or_else(|| idempotency_key(teid, tih));
        let verdict = match self.reconcilers.get(&call.name) {
            Some(provider) => provider.reconcile(&key, &args).await?,
            None => ReconcileOutcome::Indeterminate,
        };
        match verdict {
            ReconcileOutcome::Confirmed(output) => {
                // SP-4 s2: scrub the reconciler's output BEFORE journal + return (mirrors
                // `record_tool_effect`). This is a recorded side-effect output — the same
                // secret-bearing class as a live tool result — and run 1 recorded no
                // `EffectRecorded` (in-doubt), so there is no memo to fence; redacting once
                // keeps the journaled `split_output` and the returned value identical.
                let output = self.redact(&output);
                let recorded = self.split_output(&output).await?;
                self.append(
                    ar.run,
                    JournalEvent::EffectRecorded {
                        node: ar.node_id.clone(),
                        effect_id: teid.clone(),
                        class: EffectClass::Mutation,
                        input_hash: tih.to_string(),
                        seq: 0,
                        output: recorded,
                        observation: None,
                        // SP-DATA-5: stays None — `output` comes from a reconciler
                        // querying the provider's SIDE (`ReconcileOutcome::Confirmed`),
                        // never from an `InferenceResponse`, so there is no usage to
                        // thread here.
                        usage: None,
                    },
                )
                .await?;
                Ok(ToolOutcome::Ok(output))
            }
            ReconcileOutcome::NotApplied => {
                self.record_tool_effect(
                    ar,
                    teid,
                    call,
                    args,
                    tih,
                    &key,
                    (EffectClass::Mutation, None),
                )
                .await
            }
            ReconcileOutcome::Indeterminate => {
                let reason = format!("mutation in-doubt: {key}");
                self.append(
                    ar.run,
                    JournalEvent::RunPaused {
                        reason: reason.clone(),
                        resume_after: None,
                    },
                )
                .await?;
                Ok(ToolOutcome::Paused(reason))
            }
        }
    }

    /// Whether a memoized `Observation` is still fresh: its recorded
    /// `fetched_at + ttl_secs` has not lapsed per the injected `Clock`. A missing
    /// provenance record or `ttl_secs == 0` (a `None` TTL) is never fresh — always
    /// re-read (§7.1).
    fn observation_fresh(&self, ar: &AgentRun<'_>, teid: &EffectId) -> bool {
        match ar.fold.observations.get(teid) {
            Some(meta) => {
                meta.ttl_secs > 0
                    && self.clock.now()
                        <= meta.fetched_at + chrono::Duration::seconds(meta.ttl_secs as i64)
            }
            None => false,
        }
    }

    /// Record a permission denial as the call's effect output — a Pure, memoize-
    /// forever `EffectRecorded` with NO tool execution (and, for a Mutation, NO
    /// `EffectIntent`) — and feed it back to the agent. The decision is a pure fn of
    /// (config grant, call args) ⇒ a resume replays it from the memo, tool never run.
    ///
    /// `error` is the refusal's kind: `permission_denied` (the s1 gate and the workspace
    /// jail), and since AG-15 `not_confirmed` (a confirm-before-run call rejected, expired
    /// or too large to show) and `call_limit_reached` (the per-tool ceiling). Every kind is
    /// the same terse, memoized shape, so the model handles all of them alike.
    async fn record_denied_effect(
        &self,
        ar: &AgentRun<'_>,
        teid: &EffectId,
        call: &ToolCall,
        tih: &str,
        error: &str,
        detail: String,
    ) -> Result<ToolOutcome<serde_json::Value>, OrchestratorError> {
        let denial = serde_json::json!({
            "error": error,
            "tool": call.name,
            "detail": detail,
        });
        let recorded = self.split_output(&denial).await?;
        self.append(
            ar.run,
            JournalEvent::EffectRecorded {
                node: ar.node_id.clone(),
                effect_id: teid.clone(),
                class: EffectClass::Pure,
                input_hash: tih.to_string(),
                seq: 0,
                output: recorded,
                observation: None,
                // SP-DATA-5: stays None — a denial never dispatches, so there is no
                // provider response to report usage from.
                usage: None,
            },
        )
        .await?;
        Ok(ToolOutcome::Ok(denial))
    }

    /// Resolve (and lazily create) the CANONICAL per-run workspace root, or `None` if no
    /// base is wired. `create_dir_all` is idempotent (safe on resume); `canonicalize`
    /// resolves symlinks in the base (e.g. macOS `/var`→`/private/var`) so the jail compares
    /// canonical-to-canonical. Called on the LIVE path only (a memo hit replays without it).
    pub(super) fn workspace_root_for(
        &self,
        run: RunId,
    ) -> Result<Option<std::sync::Arc<std::path::PathBuf>>, OrchestratorError> {
        let Some(base) = &self.workspace_root_base else {
            return Ok(None);
        };
        let dir = base.join(run.0.to_string());
        std::fs::create_dir_all(&dir).map_err(|e| OrchestratorError::Tool {
            tool: "workspace".into(),
            message: format!("create workspace {}: {e}", dir.display()),
        })?;
        let canon = dir.canonicalize().map_err(|e| OrchestratorError::Tool {
            tool: "workspace".into(),
            message: format!("canonicalize workspace {}: {e}", dir.display()),
        })?;
        Ok(Some(std::sync::Arc::new(canon)))
    }

    /// SP-4 s4: build a per-call `BoundSandbox` for `tool`, or `None` (⇒ the `shell` tool
    /// refuses loud). Requires ALL THREE: a wired `Sandbox`, a resolved per-run workspace, AND a
    /// grant for the tool — the grant's caps/network are the enforced policy (the tool supplies
    /// only argv, so it can NEVER widen them). Any one missing ⇒ `None` ⇒ fail-closed.
    fn bound_sandbox_for(
        &self,
        ar: &AgentRun<'_>,
        tool: &str,
        workspace: &Option<std::sync::Arc<std::path::PathBuf>>,
    ) -> Option<std::sync::Arc<crate::agent::sandbox::BoundSandbox>> {
        let inner = self.sandbox.clone()?;
        let ws = workspace.clone()?;
        let grant = ar.agent_grants.get(tool)?;
        Some(std::sync::Arc::new(
            crate::agent::sandbox::BoundSandbox::new(
                inner,
                ws,
                grant.caps.clone(),
                grant.network.clone(),
            ),
        ))
    }

    /// Execute a tool live and journal its `EffectRecorded` (shared by all effect
    /// classes). On a tool error, journal `NodeFailed` and return the failure
    /// message. `observation` is `Some` only for Observation effects.
    // The effect coordinates (id/call/args/hashes/key/class) are each distinct and
    // passed positionally by the three call sites; bundling them behind a struct would
    // only relocate the plumbing, so the arity is allowed here.
    #[allow(clippy::too_many_arguments)]
    async fn record_tool_effect(
        &self,
        ar: &AgentRun<'_>,
        teid: &EffectId,
        call: &ToolCall,
        args: serde_json::Value,
        tih: &str,
        idempotency_key: &str,
        record: (EffectClass, Option<ObservationMeta>),
    ) -> Result<ToolOutcome<serde_json::Value>, OrchestratorError> {
        let (class, observation) = record;
        // Best-effort hook (§15): a LIVE tool execution (a memoized tool replays via
        // `materialize` and never reaches here), so a resume never re-fires it.
        if let Some(h) = &self.hooks {
            h.on_agent_tool_call(ar.run, ar.node_id, &call.name).await;
        }
        // SP-4 broker: resolve the tool's DECLARED credential refs + inject into the ctx
        // (ephemeral — never journaled/hashed). A declared ref that cannot be resolved (no
        // broker, or the broker returns None) fails loud — never a silent missing credential.
        let mut resolved = std::collections::HashMap::new();
        if let Some(spec) = self.tools.spec_of(&call.name) {
            for cred_ref in &spec.credentials {
                let secret = match &self.credential_broker {
                    // A broker that ERRORS (an infra failure, not a miss) fails LOUD as a node
                    // failure — journal `NodeFailed` + return `Failed`, mirroring the `None`
                    // arm below (journal-everything parity; never a raw run-level `Err`).
                    Some(broker) => match broker.resolve(cred_ref).await {
                        Ok(s) => s,
                        Err(e) => {
                            let msg = format!(
                                "tool '{}' requires credential '{}' but the broker errored: {}",
                                call.name, cred_ref, e
                            );
                            self.append(
                                ar.run,
                                JournalEvent::NodeFailed {
                                    node: ar.node_id.clone(),
                                    error: msg.clone(),
                                },
                            )
                            .await?;
                            return Ok(ToolOutcome::Failed(msg));
                        }
                    },
                    None => None,
                };
                match secret {
                    Some(s) => {
                        resolved.insert(cred_ref.clone(), s);
                    }
                    None => {
                        let msg = format!(
                            "tool '{}' requires credential '{}' but no broker resolved it",
                            call.name, cred_ref
                        );
                        self.append(
                            ar.run,
                            JournalEvent::NodeFailed {
                                node: ar.node_id.clone(),
                                error: msg.clone(),
                            },
                        )
                        .await?;
                        return Ok(ToolOutcome::Failed(msg));
                    }
                }
            }
        }
        // AG-8 #161: reversible tokenization — the tool receives per-call opaque
        // tokens, never the secrets themselves; `backref` undoes them on the
        // tool's result (and feeds the real secrets to the scrub below). The
        // tokens live only in this call's frame: never journaled/hashed, and
        // useless after the call ends.
        let (tokenized, backref) = super::content::tokenize_secrets(&resolved);
        // SP-4 s5: thread the effective idempotency key into the tool via `call_ctx`
        // (journaled in the Intent for a Mutation; the structural key for Pure/
        // Observation, which ignore it) so a real tool can send the SAME key to its
        // external API for provider-side dedup. SP-4 broker: the resolved credentials
        // ride alongside (ephemeral — never journaled/hashed, zeroized on drop).
        // SP-4 s3: resolve the canonical per-run workspace root ONCE (a fs tool resolves its
        // target within it via `confine`; `None` when no jail is wired ⇒ byte-identical) and
        // reuse it below to also derive the s4 sandbox — avoiding a redundant resolve.
        let workspace_root = self.workspace_root_for(ar.run)?;
        // SP-4 s4: the per-call sandbox handle, policy-fixed by the executor from the grant's
        // caps/network + this per-run workspace. `None` unless a `Sandbox` is wired AND a
        // workspace is resolved AND the agent holds a grant for this tool ⇒ `shell` refuses loud.
        let sandbox = self.bound_sandbox_for(ar, &call.name, &workspace_root);
        let ctx = crate::agent::tools::ToolContext {
            idempotency_key: idempotency_key.to_string(),
            effect_id: teid.clone(),
            credentials: std::sync::Arc::new(tokenized),
            workspace_root,
            sandbox,
            timeout_secs: Some(60),
            cancel: None,
        };
        match self.tools.execute_ctx_async(&call.name, args, &ctx).await {
            Ok(result) => {
                // AG-8 #161: undo the tokenization — tokens the tool echoed back are
                // restored to the real secrets, so everything downstream (scrub,
                // pattern redactor, journal, prompt) behaves exactly like an
                // un-tokenized call.
                let restored = super::content::restore_tokens(&result, &backref);
                // SP-4 broker: scrub the EXACT injected credential VALUES first. A tool echoes
                // its own credential verbatim, so a whole-value match always succeeds here;
                // doing this BEFORE the s2 pattern redactor prevents a wrapped/composite secret
                // (whose high-entropy span the pattern would fragment) from partially surviving.
                // Per-call + pure ⇒ a tool holds only its own creds, so this stays
                // determinism-safe.
                let secret_values: Vec<&str> =
                    backref.iter().map(|(_, secret)| secret.as_str()).collect();
                let result = super::content::scrub_secret_values(&restored, &secret_values);
                // SP-4 s2: then pattern-redact the residual. Both passes are pure ⇒ the
                // journaled record and the value fed back to the agent are identical (live ==
                // journaled == replayed).
                let result = self.redact(&result);
                let recorded = self.split_output(&result).await?;
                self.append(
                    ar.run,
                    JournalEvent::EffectRecorded {
                        node: ar.node_id.clone(),
                        effect_id: teid.clone(),
                        class,
                        input_hash: tih.to_string(),
                        seq: 0,
                        output: recorded,
                        observation,
                        // SP-DATA-5: stays None — this records a TOOL execution
                        // (`self.tools.execute_ctx`), not a model call, so there is no
                        // `InferenceResponse` in scope to report usage from.
                        usage: None,
                    },
                )
                .await?;
                Ok(ToolOutcome::Ok(result))
            }
            Err(err) => {
                // `llm_retry_on_failure` (gh#100/#101): signal-side channels —
                // most failures end the node, but when the tool opts into
                // model retry, a VALIDATION failure is fed back as a tool
                // result so the model corrects itself next turn instead of
                // failing the run. Not journaled as NodeFailed (the model,
                // not the run, owns the retry). Tool-runtime failures still
                // fail loud even with the flag set.
                if matches!(err, OrchestratorError::ToolArgValidation { .. })
                    && self
                        .tools
                        .spec_of(&call.name)
                        .map(|s| s.llm_retry_on_failure)
                        .unwrap_or(false)
                {
                    return Ok(ToolOutcome::Ok(serde_json::json!({
                        "error": err.to_string(),
                        "retry": true
                    })));
                }
                let message = err.to_string();
                self.append(
                    ar.run,
                    JournalEvent::NodeFailed {
                        node: ar.node_id.clone(),
                        error: message.clone(),
                    },
                )
                .await?;
                Ok(ToolOutcome::Failed(message))
            }
        }
    }

    /// Dispatch one live model turn through the metered chokepoint and journal its
    /// result: on success, record the `{model, text, tool_calls}` output as a Pure
    /// effect (`eid`) and return it; on a refusal (SP-DATA-5 — an exhausted budget,
    /// or an unmetered call under a budget) return the journaled pause/failure; on a
    /// gateway error, journal `NodeFailed` and return the failure message. The outer
    /// `Err` is a fatal journal/CAS error.
    ///
    /// `meter` is the run's live token ledger, passed as the chokepoint's borrowed view
    /// so this helper does not depend on `Fold`'s shape.
    // Six positional inputs, each distinct and read straight through to either the
    // effect record or the chokepoint; bundling them would only relocate the plumbing.
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_model_turn(
        &self,
        run: RunId,
        node_id: &NodeId,
        turn: usize,
        eid: EffectId,
        ih: String,
        request: InferenceRequest,
        meter: &super::dispatch::Meter<'_>,
        attempts_so_far: u32,
    ) -> Result<ToolOutcome<serde_json::Value>, OrchestratorError> {
        // #205: streaming is opted in per executor (`with_agent_streaming`,
        // default off). The streamed turn assembles the SAME
        // `InferenceResponse` and journals the SAME `EffectRecorded` — only
        // HOW the content arrives differs, and the chunks/attempts fire their
        // hooks inside the streamed dispatch.
        let dispatched = if self.streaming {
            self.dispatch_metered_stream(run, node_id, turn, &request, meter)
                .await
        } else {
            self.dispatch_metered(&request, meter).await
        };
        match dispatched {
            Ok(Ok(response)) => {
                // #205: the unary fallover trail is already the response's own
                // `attempts` — bubble each step to `on_agent_model_attempt`
                // before journaling. (The streamed path fires the same hook
                // live per `ProviderSwitch`/`Done` inside its dispatch; a
                // streamed `Done` carries no `attempts` vec to read.) Changes
                // nothing journaled: hooks are observation only.
                if !self.streaming
                    && let Some(hooks) = &self.hooks
                {
                    for attempt in &response.attempts {
                        hooks
                            .on_agent_model_attempt(
                                run,
                                node_id,
                                turn,
                                &orchestrator_core::ModelAttempt {
                                    sequence: attempt.sequence,
                                    adapter: attempt.adapter.clone(),
                                    model: attempt.model.clone(),
                                    succeeded: matches!(
                                        attempt.status,
                                        kernel::types::trace::AttemptStatus::Success
                                    ),
                                    error: attempt.error.clone(),
                                    fallback_triggered: attempt.fallback_triggered,
                                },
                            )
                            .await;
                    }
                }
                // SP-4 s2: `model_output` builds `{model, text}` with `text` scrubbed
                // (the single redaction chokepoint) before journal + feed-back; the
                // ReAct path then appends `tool_calls` (the structured call args the
                // next turn dispatches on) UNREDACTED so a redacted turn still drives
                // its tools correctly. Same `{model, text, tool_calls}` shape as before.
                let mut output = self.model_output(&response);
                output["tool_calls"] = serde_json::json!(response.tool_calls);
                // gh#202: the turn's normalised finish reason, so the ReAct
                // loop can tell a `length` truncation from a final answer —
                // on both the live turn and a journaled replay alike.
                output["finish_reason"] =
                    serde_json::json!(response.finish_reason.map(|f| f.as_str()));
                // AG-3 × AG-12: a failure to journal this PAID turn is
                // `SpendUnrecorded`, never a retryable journal fault.
                self.record_paid_effect(run, node_id, &output, |recorded| {
                    JournalEvent::EffectRecorded {
                        node: node_id.clone(),
                        effect_id: eid,
                        class: EffectClass::Pure,
                        input_hash: ih,
                        seq: 0,
                        output: recorded,
                        observation: None,
                        // SP-DATA-5: the ReAct-turn producer — the real usage the
                        // provider reported on this turn, converted at the boundary.
                        usage: meter.recorded_usage(&response),
                    }
                })
                .await?;
                Ok(ToolOutcome::Ok(output))
            }
            // SP-DATA-5: the chokepoint refused before spending. `record_refusal`
            // journaled it (`RunPaused` for an exhausted budget — the HOTL class —
            // or `NodeFailed` for an unmetered call), so just carry it out.
            Ok(Err(refusal)) => match self.record_refusal(run, node_id, refusal).await? {
                super::dispatch::RefusalKind::Paused(reason) => Ok(ToolOutcome::Paused(reason)),
                super::dispatch::RefusalKind::Failed(message) => Ok(ToolOutcome::Failed(message)),
            },
            // A fully-gated chain is a durable pause (resumable) whenever something can
            // clear it — a deadline, or a human action the reason names — and on resume
            // the turn re-attempts (no `EffectRecorded` was journaled). `resume_after`
            // passes through unwrapped: `None` is the HOTL class, not a missing value.
            // Every other gateway error fails the node.
            Err(error) => match classify_gateway_error(
                &error,
                attempts_so_far,
                self.max_transient_attempts,
                self.clock.now(),
            ) {
                // SP-OPS-1.3: transient, with budget left. Appends BOTH the `NodeFailed`
                // (the attempt record the bound counts) and the `RunPaused` the scheduler
                // wakes on; a pause alone would never advance the count.
                GatewayDisposition::Retry {
                    resume_after,
                    reason,
                } => {
                    self.append(
                        run,
                        JournalEvent::NodeFailed {
                            node: node_id.clone(),
                            error: reason.clone(),
                        },
                    )
                    .await?;
                    self.append(
                        run,
                        JournalEvent::RunPaused {
                            reason: reason.clone(),
                            resume_after: Some(resume_after),
                        },
                    )
                    .await?;
                    Ok(ToolOutcome::Paused(reason))
                }
                GatewayDisposition::Pause {
                    resume_after,
                    reason,
                } => {
                    self.append(
                        run,
                        JournalEvent::RunPaused {
                            reason: reason.clone(),
                            resume_after,
                        },
                    )
                    .await?;
                    Ok(ToolOutcome::Paused(reason))
                }
                GatewayDisposition::Fail(message) => {
                    self.append(
                        run,
                        JournalEvent::NodeFailed {
                            node: node_id.clone(),
                            error: message.clone(),
                        },
                    )
                    .await?;
                    Ok(ToolOutcome::Failed(message))
                }
            },
        }
    }
}

/// AG-8 #141: read a human answer in the model contract. Returns the parsed object
/// when the answer is a JSON object carrying a `tool_calls` key — meaning the human
/// issued tool calls this round — and `None` for a plain-text final answer (the raw
/// text is the output, today's semantics). Malformed `tool_calls` inside such an
/// object is NOT swallowed here: it fails loudly downstream, exactly as a malformed
/// model output does, rather than being mistaken for prose.
fn human_tool_turn(text: &str) -> Option<serde_json::Value> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    v.as_object()?.contains_key("tool_calls").then_some(v)
}
