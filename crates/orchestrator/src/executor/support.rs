//! Pure, state-free helpers shared by the executor's orchestration modules
//! (`super`/`agent`/`fanout`): journal folding, round scheduling, request
//! compilation, and determinism hashing. Kept off `Executor` so all three
//! modules reuse them without duplication.

use std::collections::{HashMap, HashSet};

use kernel::types::capability::Capability;
use kernel::types::error::GatewayError;
use kernel::types::request::{InferenceRequest, Message, MessageRole, Payload, ToolDefinition};
use orchestrator_core::{
    ChildStatus, ContentRef, ContextRef, EdgeKind, EffectId, EffectOutput, Graph, JournalEvent,
    MapBody, Node, NodeId, NodeKind, OrchestratorError, Seq, effect_id,
};
use sha2::{Digest, Sha256};

use super::{
    AgentAnswer, ContextBudget, DecisionContent, Fold, GateDecision, LoopGateAsk, LoopGateDecision,
    ToolConfirmDecision,
};

/// One scheduling round's **ready set** (§3.2): the not-yet-terminal nodes whose
/// `Hard` deps have all completed and `Soft` deps are all terminal, in graph
/// declaration order (deterministic). A linear graph yields exactly one.
pub(crate) fn ready_nodes<'g>(
    graph: &'g Graph,
    completed: &HashSet<NodeId>,
    terminal: &HashSet<NodeId>,
) -> Vec<&'g Node> {
    graph
        .nodes
        .iter()
        .filter(|node| !terminal.contains(&node.id))
        .filter(|node| {
            node.deps.iter().all(|dep| match dep.kind {
                EdgeKind::Hard => completed.contains(&dep.on),
                EdgeKind::Soft => terminal.contains(&dep.on),
            })
        })
        .collect()
}

/// If `node` is a `Consolidate` over a `ModelCall`-body `Map`, return that Map's
/// id — the Map whose per-child records become compactable once the Consolidate
/// completes (§5.3). `Agent`-body Maps are multi-effect and are not compacted.
pub(crate) fn consolidate_compaction_target<'g>(
    graph: &'g Graph,
    node: &'g Node,
) -> Option<&'g NodeId> {
    let NodeKind::Consolidate { over, .. } = &node.kind else {
        return None;
    };
    let over_is_modelcall_map = graph.nodes.iter().any(|n| {
        &n.id == over
            && matches!(
                &n.kind,
                NodeKind::Map {
                    body: MapBody::ModelCall { .. },
                    ..
                }
            )
    });
    over_is_modelcall_map.then_some(over)
}

/// Fold a run's journal into resume state: the effect memo, the started/
/// completed sets, each node's **last output as a ref** (no blob loaded — §7.4),
/// and the completed-node order (used only to reconstruct a terminal outcome). A
/// `MapCompacted` manifest rebuilds its children's memo entries as content refs
/// (§5.3), so a compacted Map replays without re-spending.
pub(crate) fn fold_journal(events: &[(Seq, JournalEvent)]) -> Fold {
    let mut fold = Fold::default();
    fold_into(&mut fold, events);
    fold
}

/// Fold `events` onto an existing [`Fold`] — the incremental kernel under
/// [`fold_journal`] (AG-8 #148). A tail-only resume parses a snapshot's stored
/// fold and folds the tail onto it; idempotency is per-arm (keyed inserts,
/// first-wins stores), so folding the same events twice changes nothing.
pub(crate) fn fold_into(fold: &mut Fold, events: &[(Seq, JournalEvent)]) {
    for (seq, event) in events {
        fold.covered_seq = Some(fold.covered_seq.map_or(*seq, |c| c.max(*seq)));
        fold_one(fold, *seq, event);
    }
}

fn fold_one(fold: &mut Fold, seq: Seq, event: &JournalEvent) {
    let node_last_output = &mut fold.node_last_output;
    let completed = &mut fold.completed_order;
    match event {
        JournalEvent::EffectRecorded {
            node,
            effect_id,
            input_hash,
            output,
            observation,
            usage,
            ..
        } => {
            fold.memo
                .insert(effect_id.clone(), (input_hash.clone(), output.clone()));
            node_last_output.insert(node.clone(), output.clone());
            // §7.1: an Observation's latest record wins its freshness slot, so
            // a stale re-read (which appends a fresh record) supersedes.
            if let Some(meta) = observation {
                fold.observations.insert(effect_id.clone(), meta.clone());
            }
            // SP-DATA-5: keyed by effect id, NOT summed over events — the
            // two-phase Mutation path can append a second `EffectRecorded` for
            // one effect_id (an in-doubt `Confirmed` reconcile); an `insert`
            // here overwrites that duplicate rather than double-counting it, so
            // folding stays idempotent across any number of resumes.
            if let Some(u) = usage {
                fold.usage.insert(effect_id.clone(), *u);
            }
        }
        JournalEvent::NodeStarted { node } => {
            fold.started.insert(node.clone());
        }
        JournalEvent::NodeCompleted { node } => {
            fold.completed.insert(node.clone());
            completed.push(node.clone());
        }
        // SP-6 s1 (whole-slice review): the recorded failure of a node, folded so a
        // node kind that is TERMINAL on failure can read its own verdict back instead
        // of re-deriving it. Nothing else consults `fold.failed`, and that is the
        // point: a `NodeFailed` does NOT make a node terminal in general — a
        // `ModelCall`/`Agent` whose provider died re-attempts on resume, and there are
        // tests that require exactly that. FIRST wins, so the verdict a resume reads is
        // the one the run actually stopped on.
        JournalEvent::NodeFailed { node, error } => {
            fold.failed.entry(node.clone()).or_insert(error.clone());
            // SP-6 s4 review: the SET beside the first-wins verdict. `failed` answers
            // "what did this run stop on"; this answers "is this exact row already
            // written", which is the only question an idempotent append may ask. See
            // `Fold::failure_messages`.
            fold.failure_messages
                .entry(node.clone())
                .or_default()
                .insert(error.clone());
            // SP-OPS-1.3: count ROWS, not distinct messages. The bound on the
            // transient-retry loop is read from here precisely because the two maps
            // above both collapse a provider that fails identically every time.
            *fold.attempts.entry(node.clone()).or_insert(0) += 1;
        }
        // The cascade-skip record, folded so `cascade_skip_from` appends each node's
        // `NodeSkipped` at most once ACROSS drives. It was a `_` catch-all until the
        // SP-6 s4 review measured a terminally-failed-but-still-resumable run growing
        // by one row per hard dependent per wake — the same bounded-growth class as
        // the `NodeFailed` arm above, one edge further out. Read only by that guard;
        // it does not make a node terminal (`ready_nodes` works off the per-drive
        // `DriveState`, which is rebuilt from the graph every time).
        JournalEvent::NodeSkipped { node } => {
            fold.skipped.insert(node.clone());
        }
        // The intent phase of a two-phase Mutation (§7.3). An effect id in
        // `intents` with no matching `EffectRecorded` is in-doubt on resume.
        JournalEvent::EffectIntent {
            effect_id,
            idempotency_key,
            ..
        } => {
            fold.intents
                .insert(effect_id.clone(), idempotency_key.clone());
        }
        // A blackboard publish (§8): fold it so a resume rehydrates the store
        // (as refs, no blob load) and the publish-guard skips re-publishing.
        JournalEvent::ContextWrite {
            scope,
            key,
            content,
            summary,
            ..
        } => {
            fold.context.insert(
                (scope.clone(), key.clone()),
                ContextRef {
                    key: key.clone(),
                    scope: scope.clone(),
                    content: content.clone(),
                    summary: summary.clone(),
                },
            );
        }
        JournalEvent::MapCompacted { node, children } => {
            for c in children {
                let child = NodeId(format!("{}/{}", node.0, c.index));
                // SP-DATA-5: the compacted child's spend re-enters the ledger
                // under the SAME key its deleted `EffectRecorded` used —
                // `effect_id(child, 0, 0)`, exactly the id the memo below
                // reconstructs. Keying (rather than accumulating) is what keeps
                // folding idempotent: fold the same `MapCompacted` twice and the
                // second `insert` overwrites the first, so it counts ONCE; and if
                // a child's own record somehow survived alongside the manifest,
                // the identical key still counts it once rather than twice. This
                // is the same argument that makes `EffectRecorded`'s own
                // `usage.insert` safe against a duplicate `Confirmed` reconcile.
                if let Some(u) = c.usage {
                    fold.usage.insert(effect_id(&child.0, 0, 0), u);
                }
                if c.status == ChildStatus::Ok
                    && let (Some(digest), Some(input_hash)) = (&c.digest, &c.input_hash)
                {
                    let output = EffectOutput::Ref(ContentRef {
                        digest: digest.clone(),
                        size: 0,
                        summary: None,
                    });
                    fold.memo.insert(
                        effect_id(&child.0, 0, 0),
                        (input_hash.clone(), output.clone()),
                    );
                    node_last_output.insert(child, output);
                }
            }
        }
        // AG-8 #149: the turn twin of `MapCompacted`. Each turn's memo entry
        // is rebuilt at `effect_id(node, k, 0)` — the exact id the removed
        // record carried — so a compacted agent replays its turns with no
        // dispatch; the spend re-enters the ledger under the same keys. The
        // LAST turn's output is the node's `node_last_output` (the same
        // last-wins the deleted rows provided), and tool effects (the `k+1`
        // ids) were never removed, so their rows still fold normally.
        JournalEvent::AgentCompacted { node, turns } => {
            for t in turns {
                let eid = effect_id(&node.0, t.index as u64, 0);
                if let Some(u) = t.usage {
                    fold.usage.insert(eid.clone(), u);
                }
                if t.status == ChildStatus::Ok
                    && let (Some(digest), Some(input_hash)) = (&t.digest, &t.input_hash)
                {
                    let output = EffectOutput::Ref(ContentRef {
                        digest: digest.clone(),
                        size: 0,
                        summary: None,
                    });
                    fold.memo.insert(eid, (input_hash.clone(), output.clone()));
                    node_last_output.insert(node.clone(), output);
                }
            }
        }
        JournalEvent::PlanExpanded { node, subgraph, .. } => {
            fold.expansions.insert(node.clone(), subgraph.clone());
        }
        JournalEvent::PlannerSelected { node, agent } => {
            fold.selections.insert(node.clone(), agent.clone());
        }
        // SP-6 s1: an EXPLICIT arm, never the `_` catch-all below — a
        // silently-swallowed `SignalReceived` would mean a node that can never be
        // signalled, and it would compile perfectly. LAST wins: `insert` overwrites,
        // so an operator can correct a mistaken decision before the run resumes.
        JournalEvent::SignalReceived { node, payload, .. } => {
            fold.signals.insert(node.clone(), payload.clone());
            fold.decision_seqs.insert(node.clone(), seq);
            fold.decision_rows
                .insert(seq, DecisionContent::Signal(payload.clone()));
        }
        // AG-8 #136: the keyed counterpart — EXPLICIT for the same reason as
        // above (a silently-swallowed keyed signal would mean a node that can
        // never be answered by its business key). LAST wins per key.
        JournalEvent::SignalReceivedKey { key, payload, .. } => {
            fold.keyed_signals.insert(key.clone(), payload.clone());
            fold.keyed_decision_seqs.insert(key.clone(), seq);
            fold.decision_rows
                .insert(seq, DecisionContent::Signal(payload.clone()));
        }
        // SP-6 s1: also EXPLICIT, for the same reason. FIRST wins —
        // `entry().or_insert()`, NOT `insert` — the opposite asymmetry from
        // `SignalReceived` above and deliberately so: overwriting here would let a
        // later `SignalAwaited` push the deadline forward on every resume, so a run
        // force-woken every ten minutes with a one-hour timeout would NEVER expire.
        JournalEvent::SignalAwaited {
            node,
            deadline: Some(d),
        } => {
            fold.deadlines.entry(node.clone()).or_insert(Some(*d));
            fold.signal_asks.insert(node.clone());
        }
        // The deadline-LESS gate. `None` is folded as a REAL value, not dropped: the
        // map's key answers "has this node begun waiting?", which is a different
        // question from "by when?". Whole-slice review I1 — the arm used to be an
        // empty `{}`, which made the node's first-execution branch fire on EVERY
        // drive and re-journal `SignalAwaited` each time. First-wins is unchanged;
        // only what is remembered got wider.
        JournalEvent::SignalAwaited {
            node,
            deadline: None,
        } => {
            fold.deadlines.entry(node.clone()).or_insert(None);
            fold.signal_asks.insert(node.clone());
        }
        // Both `SignalAwaited` arms above also record this node in `signal_asks`, the
        // per-kind counterpart of `menus`/`agent_prompts`. It is a SET rather than an
        // `or_insert` of a value because this event carries nothing beyond the deadline
        // (which belongs in the shared map), and set membership is idempotent, so
        // first-wins and last-wins coincide.
        // SP-6 s2: the ask. Deliberately EXPLICIT rather than folded with
        // `SignalAwaited` by a catch-all — the menu has no analogue there, and a
        // catch-all would silently absorb a future variant.
        //
        // FIRST wins for BOTH the deadline and the menu (`entry().or_insert`, never
        // `insert`). For the deadline that is s1's never-expires fix. For the menu it
        // is the §4 rule: a human was shown a menu, and a later ask must not change
        // what their answer meant.
        JournalEvent::GateAwaited {
            node,
            deadline,
            options,
        } => {
            fold.deadlines.entry(node.clone()).or_insert(*deadline);
            fold.menus.entry(node.clone()).or_insert(options.clone());
        }
        // SP-6 s2: the answer. LAST wins (`insert` overwrites) — an operator can
        // correct a mistaken decision while the run is still paused.
        JournalEvent::GateDecided {
            node,
            option,
            actor,
            note,
        } => {
            let decision = GateDecision {
                option: option.clone(),
                actor: actor.clone(),
                note: note.clone(),
            };
            fold.decision_rows
                .insert(seq, DecisionContent::Gate(decision.clone()));
            fold.gate_decisions.insert(node.clone(), decision);
            fold.decision_seqs.insert(node.clone(), seq);
        }
        // SP-6 s3: the ask. EXPLICIT, never folded by a catch-all — a catch-all
        // silently absorbing a new variant is how this codebase has shipped fold bugs.
        //
        // FIRST wins for BOTH the deadline and the prompt (`entry().or_insert`).
        // The deadline goes into the SHARED map because `wait_or_expire` reads
        // `deadline_for` and knows nothing about which kind recorded it. That makes
        // this the THIRD writer of `Fold::deadlines` (after `SignalAwaited` and
        // `GateAwaited`; SP-6 s4's `LoopGateAwaited`, two arms below, is the FOURTH).
        // When a FIFTH is added, update the writer lists on `Fold::deadlines` and
        // `Fold::deadline_for`, and give it a kind-specific record of its own plus
        // the missing-ask arm that reads it — every reader of this map reasons from
        // an explicit enumeration of these writers: `run_await_signal`,
        // `run_human_gate`, `run_human_agent`, and s4's `run_human_loop_gate`.
        //
        // And the enumeration is restated OUTSIDE those arms, not only in them: FOUR
        // `..._fails_loudly` kind-swap tests in `tests.rs`, one per kind, spell out the
        // writer list in their rustdoc to explain why their arm is reachable at all;
        // `human.rs`'s module header counts the kinds; and `durable-journal.md` states
        // it for the feature docs. (There were only three of those tests until the s4
        // review added `a_loop_gate_that_recorded_a_wait_without_a_menu_fails_loudly` —
        // s3 shipped ITS copy missing and review found it, then s4 shipped the same
        // way, so this sentence overstated what the suite held for two slices running.)
        //
        // s4's Task 4 updated the three arms and left every one of those sites saying
        // THREE; its whole-slice review caught that, and the Tasks 6+7 review then
        // found four more that had only become stale once the fourth EXECUTING kind
        // landed. So the instruction is
        // `rg -in 'all (THREE|FOUR|FIVE)|(three|four|five) waiting kinds' crates docs`
        // and fix the WHOLE set — updating only the arms is how this went stale.
        //
        // `deadline` is folded THROUGH, `None` included — never `if
        // deadline.is_some()`. The key alone answers "has this node begun asking?",
        // and `AgentBacking::Human { timeout: None }` is a real configuration, so
        // dropping the `None` would make an indefinite human agent re-ask on every
        // drive (s1 shipped exactly that bug on the `SignalAwaited` arm above).
        JournalEvent::AgentAwaited {
            node,
            deadline,
            prompt,
        } => {
            fold.deadlines.entry(node.clone()).or_insert(*deadline);
            fold.agent_prompts
                .entry(node.clone())
                .or_insert(prompt.clone());
        }
        // SP-6 s3: the answer. LAST wins (`insert` overwrites).
        JournalEvent::AgentAnswered { node, text, actor } => {
            let answer = AgentAnswer {
                text: text.clone(),
                actor: actor.clone(),
            };
            fold.decision_rows
                .insert(seq, DecisionContent::Agent(answer.clone()));
            fold.agent_answers.insert(node.clone(), answer);
            fold.decision_seqs.insert(node.clone(), seq);
        }
        // SP-6 s4: the ask. EXPLICIT, never folded by a catch-all.
        //
        // FIRST wins for the deadline, the prompt AND the menu (`entry().or_insert`).
        // This is the FOURTH writer of the SHARED `Fold::deadlines` map, after
        // `SignalAwaited`, `GateAwaited` and `AgentAwaited` — the writer lists on
        // `Fold::deadlines` and `Fold::deadline_for` name it, and the arm that reads
        // its kind-specific record is `run_human_loop_gate`'s missing-MENU arm (this
        // kind's version of the missing-ask guard: it reads `Fold::loop_gate_menu_for`,
        // which answers "did the LOOP GATE kind begin here?" and hands back the menu
        // the decision must be validated against in the same call).
        //
        // `deadline` is folded THROUGH, `None` included. A role with
        // `backed_by: human { timeout: None }` gating a loop is a real configuration,
        // and dropping the `None` would make it re-journal `LoopGateAwaited` on every
        // drive — the bug s1 shipped on the `SignalAwaited` arm.
        JournalEvent::LoopGateAwaited {
            node,
            deadline,
            prompt,
            menu,
        } => {
            fold.deadlines.entry(node.clone()).or_insert(*deadline);
            fold.loop_gate_asks
                .entry(node.clone())
                .or_insert(LoopGateAsk {
                    prompt: prompt.clone(),
                    menu: menu.clone(),
                });
        }
        // SP-6 s4: the decision. LAST wins (`insert` overwrites).
        JournalEvent::LoopGateDecided {
            node,
            option,
            actor,
        } => {
            fold.loop_gate_decisions.insert(
                node.clone(),
                LoopGateDecision {
                    option: option.clone(),
                    actor: actor.clone(),
                },
            );
        }
        // SP-6 s4: the drive that HONOURED a decision, recorded so no later drive
        // re-derives that gate against a clock which has since passed its deadline.
        // FIRST wins — the executor writes at most one, so a second can only come from
        // a journal it did not write, and the first is the one that happened.
        //
        // This is the arm that makes `LoopGateDecided`'s LAST-wins rule bounded rather
        // than unbounded: a correction wins right up to the drive that acts on the
        // answer, and not after it.
        JournalEvent::LoopGateSettled { node, option } => {
            fold.loop_gate_settlements
                .entry(node.clone())
                .or_insert_with(|| option.clone());
        }
        // AG-2: hooks bookkeeping — the node whose "decided" hook already fired, and
        // for WHICH decision row. An EXPLICIT arm, never the `_` catch-all: absorbed
        // silently, every later drive of a still-live run would re-report a decision
        // it is merely replaying, and it would compile perfectly. LAST wins, so the
        // marker tracks the most recent decision reported; a duplicate changes nothing.
        // The decision arms above record each row's content in `decision_rows`, which
        // is what lets an identical redelivery count as the decision already reported.
        //
        // AG-2 × AG-15: a marker carrying an `effect_id` is a confirm-before-run CALL's,
        // keyed by that call — never the node's, or it would cover whatever the node's
        // own decided hook reports.
        JournalEvent::DecisionHookFired {
            node,
            decision,
            effect_id,
        } => match effect_id {
            Some(eid) => {
                fold.tool_confirm_hooks_fired.insert(eid.clone(), *decision);
            }
            None => {
                fold.decided_hooks_fired.insert(node.clone(), *decision);
            }
        },
        // SP-DATA-5: the run's original cap, set once at submit. An EXPLICIT
        // arm — not the `_` catch-all below — because a budget that silently
        // never folds is a bug the compiler cannot catch for us (`budget` stays
        // `Option`-shaped either way), so this must be deliberate, not implicit.
        JournalEvent::RunStarted {
            budget,
            money_budget,
            ..
        } => {
            fold.budget = budget.map(|b| b.total_tokens);
            // AG-12: the money cap, independently of the token cap.
            fold.money_budget = money_budget.map(|m| m.total_micro_usd);
        }
        // SP-DATA-5: an operator-issued raise (or lower). Latest value wins, so
        // this OVERWRITES rather than accumulates — also an EXPLICIT arm for the
        // same reason as `RunStarted` above: falling through to `_ => {}` would
        // compile cleanly and silently make the budget un-raisable.
        JournalEvent::BudgetRaised { new_total_tokens } => {
            fold.budget = Some(*new_total_tokens);
        }
        // AG-12: the money twin — latest wins, EXPLICIT arm for the same reason.
        //
        // But it only MOVES a money cap; it never introduces one. A run that started
        // without a money cap ledgers no cost, and a drive in flight when the raise is
        // appended (cross-process, by torii or an operator) folded "no cap" at its
        // start and keeps journaling `cost_micro_usd: None` for every call it makes —
        // uncountable by any later fold. Honouring the raise would report a cap over
        // spend the ledger never counted (AG-12 review, HIGH). `RunStarted` precedes
        // every raise, so `is_some()` here is exactly "the run started with a cap".
        JournalEvent::MoneyBudgetRaised {
            new_total_micro_usd,
        } => {
            if fold.money_budget.is_some() {
                fold.money_budget = Some(*new_total_micro_usd);
            }
        }
        // SP-7b: the `## Context` byte budget a turn was cut to. FIRST wins —
        // `entry().or_insert()`, NOT `insert`. A budget a later record could move is not
        // a fence: the determinism argument is that drive 2 reproduces drive 1's cut, and
        // LAST-wins would let a second record shift a cut a completed turn was already
        // hashed against. The two nearest templates in this same function — `expansions`
        // (`PlanExpanded`) and `selections` (`PlannerSelected`) — are both LAST-wins, so
        // this one token is the whole difference from the code most likely to be copied
        // here, and both spellings compile.
        //
        // Also an EXPLICIT arm rather than the `_` catch-all below, for the same reason as
        // the two SP-DATA-5 arms above: an unfolded budget compiles, runs, and silently
        // makes every resume recompute the cut from a live window.
        JournalEvent::ContextBudgeted {
            effect_id,
            budget_bytes,
            dropped_tools,
            ..
        } => {
            fold.context_budgets
                .entry(effect_id.clone())
                .or_insert_with(|| ContextBudget {
                    budget_bytes: *budget_bytes,
                    dropped_tools: dropped_tools.clone(),
                });
        }
        // AG-15: the ask FIRST-wins (its deadline must never move), the decision
        // LAST-wins (an operator may correct it before the run resumes).
        JournalEvent::ToolConfirmAwaited {
            effect_id,
            deadline,
            ..
        } => {
            fold.tool_confirm_asks
                .entry(effect_id.clone())
                .or_insert(*deadline);
        }
        //
        // AG-2 × AG-15: the row's `Seq` and content too, so the hook dispatch can tell a
        // redelivery of the decision it reported from a correction.
        JournalEvent::ToolConfirmDecided {
            effect_id,
            approved,
            actor,
            note,
            ..
        } => {
            fold.tool_confirm_decisions
                .insert(effect_id.clone(), *approved);
            fold.tool_confirm_decision_seqs
                .insert(effect_id.clone(), seq);
            fold.decision_rows.insert(
                seq,
                DecisionContent::ToolConfirm(ToolConfirmDecision {
                    approved: *approved,
                    actor: actor.clone(),
                    note: note.clone(),
                }),
            );
        }
        // AG-15: FIRST row per target wins, so a duplicated hop can neither move the
        // chain's current deadline nor lengthen the chain.
        JournalEvent::AgentEscalated {
            node, to, deadline, ..
        } => {
            let chain = fold.agent_escalations.entry(node.clone()).or_default();
            if !chain.iter().any(|hop| &hop.to == to) {
                chain.push(super::AgentEscalation {
                    to: to.clone(),
                    deadline: *deadline,
                });
            }
        }
        _ => {}
    }
}

/// Project each Agent node's raw final model-turn output (`{model, text,
/// tool_calls}`) down to the canonical `{model, text}` a fresh `run` returns from
/// `AgentStep::Completed` (design §4) — plus SP-7b's `context_budgeted: true` for a node
/// this run cut the context of — so a completed Agent node yields an identical shape on
/// every completion path. Pure over already-materialized outputs and the folded budgets;
/// `ModelCall` nodes already store the canonical shape and are untouched.
///
/// **SP-7b's key is re-attached from `context_budgets`, not carried through the rebuild**,
/// because it is not IN the value being rebuilt and never was: `finish_agent` synthesizes it
/// from `AgentRun::context_cut` and journals nothing, while `node_last_output` is populated
/// only from `EffectRecorded` — the raw `{model, text, tool_calls}` turn. So "preserve the
/// extra key when present" would compile, read as a fix, and change nothing. The durable
/// `ContextBudgeted` row is the only carrier, and its key `effect_id(node, 0, 0)` is exactly
/// what `context_cut.is_some()` tracks on the writing drive: the one arm that appends a row
/// is the one arm that sets `Some`, and the replay arm re-sets `Some` off that same row
/// (`agent.rs`). Review found this silently reporting a degraded node as un-degraded on every
/// read-back — the same flattening the `actor` exemption below exists for, on the channel
/// whose entire purpose is that a degraded answer is distinguishable from a full one. Pinned
/// by `a_completed_budgeted_run_discloses_the_same_way_when_it_is_read_back`.
///
/// **A HUMAN-answered node (SP-6 s3) is passed through unchanged**, because its
/// canonical shape is a different one: `{text, actor}` (design §4 / AC2), and forcing
/// it through the model projection would drop the `actor` and invent `model: null`
/// for a node no model ever touched.
///
/// The discriminator is the presence of an `"actor"` key, and that is sound because
/// this function's inputs are never author- or model-supplied: EVERY Agent-node output
/// is built by the executor itself. The model path builds exactly `{model, text}`
/// (`finish_agent`) or `{model, text, tool_calls}` (`dispatch_model_turn`) — no
/// `actor`, ever — and `actor` reaches an output only by being folded from
/// `JournalEvent::AgentAnswered`. So `actor` present ⟺ a human answered.
///
/// Deciding this HERE rather than in the human drive path is deliberate: this function
/// runs on exactly ONE path (the `terminal` branch of `start_inner`), so getting it
/// wrong is invisible on the drive that completes a node and shows up only when the
/// finished run is read back — the same run reporting two different outputs depending
/// on when it is read. Review caught that as a forward-looking finding against the
/// event before the drive path existed; see
/// `the_projection_preserves_a_human_answer_and_leaves_model_outputs_canonical`.
///
/// **The `actor` exemption is still forward-looking as of SP-6 s3 Task 4, and nothing in
/// the shipped human path reaches it.** The terminal branch builds `outputs` from
/// [`fold_journal`]'s `node_last_output`, which is populated ONLY from `EffectRecorded`
/// and `MapCompacted`; `run_human_agent` journals neither, so a human-answered node is
/// absent from a terminal re-read altogether rather than present-and-mis-projected
/// (`a_finished_human_backed_run_reports_no_output_when_read_back`). The exemption is
/// kept, and its unit test with it, because the projection is the wrong place to
/// discover that: the first change that gives a waiting node kind a durable per-node
/// output would otherwise silently rewrite `{text, actor}` into `{model: null, text}`.
/// This note exists because the sibling comment in `human.rs` previously described that
/// mis-projection as something that happens TODAY, which it does not.
///
/// The alternative — resolving each node's `AgentRef` against the `Registry` to ask
/// whether its backing is `Human` — was rejected: it makes a pure, total projection
/// depend on registry resolution that can fail, to recover a fact the output already
/// carries.
pub(crate) fn project_agent_outputs(
    graph: &Graph,
    context_budgets: &HashMap<EffectId, ContextBudget>,
    outputs: &mut HashMap<NodeId, serde_json::Value>,
) {
    for node in &graph.nodes {
        if let NodeKind::Agent { .. } = &node.kind
            && let Some(output) = outputs.get(&node.id).cloned()
        {
            if output.get("actor").is_some() {
                continue;
            }
            let model = output
                .get("model")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let text = output.get("text").cloned().unwrap_or_default();
            let mut projected = serde_json::json!({ "model": model, "text": text });
            // Mirrors `finish_agent`'s own `insert`-on-the-object, deliberately: the key is
            // ADDITIVE there and must be additive here, or the two shapes disagree in the
            // opposite direction from the one review caught.
            if context_budgets.contains_key(&effect_id(&node.id.0, 0, 0))
                && let Some(obj) = projected.as_object_mut()
            {
                obj.insert(
                    "context_budgeted".to_string(),
                    serde_json::Value::Bool(true),
                );
            }
            outputs.insert(node.id.clone(), projected);
        }
    }
}

/// Structural content hash of a node's `(chain, payload)` — the determinism key
/// checked against the memo on resume: `sha256_hex("{chain}|{json(payload)}")`.
pub(crate) fn input_hash(
    chain: &str,
    payload: &serde_json::Value,
) -> Result<String, OrchestratorError> {
    let serialized = serde_json::to_string(payload)?;
    let mut hasher = Sha256::new();
    hasher.update(format!("{chain}|{serialized}").as_bytes());
    Ok(format!("{:x}", hasher.finalize()))
}

/// Compile a `ModelCall`'s `(chain, payload)` into a plain single-turn chat
/// [`InferenceRequest`]: `TextChat` over the named chain, fallback enabled, all
/// other addressing/identity fields defaulted. The payload's `"prompt"` string
/// (if present) becomes the sole user message.
pub(crate) fn build_request(chain: &str, payload: &serde_json::Value) -> InferenceRequest {
    let prompt = payload
        .get("prompt")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    InferenceRequest {
        capability: Capability::TextChat,
        model: None,
        router: None,
        chain: Some(chain.to_string()),
        payload: Payload::Chat {
            messages: vec![Message::text(MessageRole::User, prompt)],
            system: None,
            max_tokens: None,
            temperature: None,
            tools: Vec::new(),
            response_format: None,
            tool_choice: None,
            top_p: None,
            stop: Vec::new(),
            seed: None,
            cacheable: false,
            thinking: None,
        },
        budget: None,
        auth: None,
        panel: None,
        consensus: None,
        allow_fallback: true,
        credentials: Default::default(),
        credential_policy: Default::default(),
        routing: None,
        correlation_id: None,
        timeout_ms: None,
        session_id: None,
        project_id: None,
    }
}

/// Render an agent node's JSON `input` into user-message text: a JSON string
/// passes through; any other value is serialized (deterministic — feeds the hash).
pub(crate) fn render_input(input: &serde_json::Value) -> String {
    match input {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Compile one ReAct turn into a chat `InferenceRequest` (system + transcript +
/// tools) over the agent's chain. `budget: None` — cost budgeting is the gateway's
/// dormant axis in slice 2 (see the design); this request carries only window-fit.
pub(crate) fn build_chat_request(
    chain: &str,
    system: &str,
    messages: Vec<Message>,
    tools: Vec<ToolDefinition>,
) -> InferenceRequest {
    build_chat_request_with_correlation(chain, system, messages, tools, None)
}

/// Same as [`build_chat_request`] with a caller correlation id (gh#106):
/// the orchestrator passes its effect id, so the gateway trace links back
/// to the exact journaled effect.
pub(crate) fn build_chat_request_with_correlation(
    chain: &str,
    system: &str,
    messages: Vec<Message>,
    tools: Vec<ToolDefinition>,
    correlation_id: Option<String>,
) -> InferenceRequest {
    InferenceRequest {
        capability: Capability::TextChat,
        model: None,
        router: None,
        chain: Some(chain.to_string()),
        payload: Payload::Chat {
            messages,
            system: Some(system.to_string()),
            max_tokens: None,
            temperature: None,
            tools,
            response_format: None,
            tool_choice: None,
            top_p: None,
            stop: Vec::new(),
            seed: None,
            cacheable: false,
            thinking: None,
        },
        budget: None,
        auth: None,
        panel: None,
        consensus: None,
        allow_fallback: true,
        credentials: Default::default(),
        credential_policy: Default::default(),
        routing: None,
        correlation_id,
        timeout_ms: None,
        session_id: None,
        project_id: None,
    }
}

/// Refuse a request carrying an output contract (gh#239 S11): the
/// orchestrator's meter is `journaled + live`, so a charge recorded
/// only on an `Err` reply would be lost on resume — until Err-charging
/// exists, the orchestrator must not buy a reply it cannot account
/// for. A structured rejection is exactly that shape (billed, replied,
/// refused), so dispatch refuses before any gateway call. No builder
/// in this crate sets a response format; this guards future ones.
pub(crate) fn refuse_output_contract(request: &InferenceRequest) -> Result<(), GatewayError> {
    if let Payload::Chat {
        response_format, ..
    } = &request.payload
        && response_format.is_some()
    {
        return Err(GatewayError::InvalidRequest {
            message: "response_format requests are refused by the orchestrator:                       a billed rejection cannot be journaled or charged on resume"
                .to_string(),
        });
    }
    Ok(())
}

/// The selector's one-shot request (gh#239 S11 extraction): system +
/// single user turn over `chain`, fallback enabled, addressing and
/// identity defaulted exactly as the inline literal in
/// `SelectorDispatch::complete` built it. Extracted so all three
/// request builders are callable from one test
/// (`orchestrator_request_builders_send_no_response_format`).
pub(crate) fn build_selector_request(chain: &str, system: &str, user: &str) -> InferenceRequest {
    InferenceRequest {
        capability: Capability::TextChat,
        model: None,
        router: None,
        chain: Some(chain.to_string()),
        payload: Payload::Chat {
            messages: vec![Message::text(MessageRole::User, user)],
            system: Some(system.to_string()),
            max_tokens: None,
            temperature: None,
            tools: Vec::new(),
            response_format: None,
            tool_choice: None,
            top_p: None,
            stop: Vec::new(),
            seed: None,
            cacheable: false,
            thinking: None,
        },
        budget: None,
        auth: None,
        panel: None,
        consensus: None,
        allow_fallback: true,
        credentials: Default::default(),
        credential_policy: Default::default(),
        routing: None,
        correlation_id: None,
        timeout_ms: None,
        session_id: None,
        project_id: None,
    }
}

/// Determinism key for a ReAct turn: `sha256_hex(chain | system | messages | tools)`.
pub(crate) fn agent_input_hash(
    chain: &str,
    system: &str,
    messages: &[Message],
    tools: &[ToolDefinition],
) -> Result<String, OrchestratorError> {
    let messages = serde_json::to_string(messages)?;
    let tools = serde_json::to_string(tools)?;
    let mut hasher = Sha256::new();
    hasher.update(format!("{chain}|{system}|{messages}|{tools}").as_bytes());
    Ok(format!("{:x}", hasher.finalize()))
}

/// Determinism key for a Pure tool call: `sha256_hex(name | arguments)`.
pub(crate) fn tool_input_hash(name: &str, arguments: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("{name}|{arguments}").as_bytes());
    format!("{:x}", hasher.finalize())
}

/// How the executor should treat a gateway error (§11.2): a fully-gated chain is a
/// durable pause when *something* can clear it — a deadline, or a named human action;
/// everything else fails.
///
/// `Pause.resume_after` is an `Option` because the two pause classes differ in exactly
/// that field, and the difference is the whole point. `Some(t)` is the scheduler's timed
/// wake (SP-DATA-3): the run comes back by itself at `t`. `None` is the HOTL class: a
/// NULL `next_wake`, never auto-woken, cleared by an operator running `force_wake` after
/// acting on the remedy the reason names.
#[derive(Debug)]
pub(crate) enum GatewayDisposition {
    Pause {
        resume_after: Option<chrono::DateTime<chrono::Utc>>,
        reason: String,
    },
    /// SP-OPS-1.3: a transient fault with retry budget left. Distinct from `Pause`
    /// because the caller must ALSO append a `NodeFailed` — that row is the attempt
    /// record the bound is counted from, and a `Pause` appends none, so folding the two
    /// together would make the retry loop unbounded. A separate variant rather than a
    /// flag so a call site cannot forget by defaulting.
    Retry {
        resume_after: chrono::DateTime<chrono::Utc>,
        reason: String,
    },
    Fail(String),
}

/// Classify a gateway error. `AllGated` pauses when it carries something that can clear
/// it: `resume_after: Some(t)` (a timed re-eligibility) pauses until `t`, and a
/// `human_action` with no deadline pauses INDEFINITELY as the HOTL class. Every other
/// error fails, and so does an `AllGated` carrying neither — a pause nobody and nothing
/// can clear is strictly worse than a failure.
///
/// # The human-action arm REVERSES risk M1, on a decision recorded 2026-09-04
///
/// M1 in `docs/design/selection-policy-pipeline.md` resolved terminal-only exhaustion as
/// "fail-fast human-action, never pause", and this function implemented it: only a timed
/// gate paused. Review of the serving-window slice showed what that costs once the
/// orchestrator's own pre-dispatch window halt is gone. A budgeted over-every-window run
/// reaches `AllGated { resume_after: None, human_action: Some(UseLargerContextWindow) }`,
/// which failed the node and made the run terminal — and no supported command revives a
/// terminal run. `SchedulerStore::force_wake` is `… where run_id = $1 and status =
/// 'paused'`; `torii run wake` reports "not queued"; `run submit` refuses a used id.
/// Recovery required hand-written SQL, while every completed node's memo, journaled
/// mutation and spent token stayed durable and unreachable.
///
/// The argument that overturned M1: `human_action: Some(_)` IS the statement that a
/// person rather than a deadline is the remedy, which is the definition of the HOTL pause
/// class. A terminal state that names a human remedy no command can act on is incoherent
/// — and incoherent for every gate that produces one (auth lockout, capability, budget),
/// not just the window. M1's fail-fast instinct is honoured by the `human_action: None`
/// arm, which still fails.
///
/// What this does NOT do is make waiting the remedy. The pause carries no deadline
/// precisely so nothing wakes it on a timer into the identical refusal forever.
///
/// # Bounded transient retry (SP-OPS-1.3)
///
/// A transient provider fault used to fall through to `Fail`, and `Scheduler::record`
/// files a failed run terminal while `claim_due` never re-selects it — so a single 5xx
/// killed a run permanently, even though the executor documents re-attempt-on-resume for
/// exactly this case. A retryable error now pauses on a backoff deadline instead, which
/// reuses the wake machinery rather than inventing a retry path.
///
/// `attempts_so_far` is the node's prior `NodeFailed` row count and BOUNDS the loop:
/// unbounded retry is the poison-run shape, and `RunPaused` has no fold guard, so every
/// wake grows the journal. The caller must append a `NodeFailed` on this path too — a
/// `Pause` alone appends none, the count would never advance, and the bound would never
/// be reached.
pub(crate) fn classify_gateway_error(
    err: &kernel::types::error::GatewayError,
    attempts_so_far: u32,
    max_attempts: u32,
    now: chrono::DateTime<chrono::Utc>,
) -> GatewayDisposition {
    match err {
        kernel::types::error::GatewayError::AllGated {
            resume_after: Some(t),
            ..
        } => GatewayDisposition::Pause {
            resume_after: Some(*t),
            // `err.to_string()`, exactly as the `Fail` arm below does, and NOT a
            // hand-built sentence naming only the deadline. `AllGated`'s `Display`
            // renders the per-candidate skips and the remedy, and this string is what
            // gets journaled into `RunPaused` and read back by `torii status` — so a
            // string that names only `t` told the operator strictly LESS about a
            // recoverable pause than about a terminal failure. It matters more since
            // SP-7a: `all_gated_error` now keeps a `human_action` beside a `resume_after`
            // (a chain with one breaker-open candidate and one whose window is too small
            // yields both), and the whole point of keeping it is that waiting will not
            // fix the second half. Dropping it here would have made that change invisible
            // on the one path it was made for.
            reason: err.to_string(),
        },
        // No deadline, but a named human action: the HOTL class. `resume_after: None`
        // is load-bearing rather than incidental — the scheduler stores a NULL
        // `next_wake` for it, so `tick()` never claims the run and only `force_wake`
        // moves it. `err.to_string()` for the same reason as the arm above: this string
        // is what `list_paused` renders and what the operator reads to learn WHICH
        // remedy, and `AllGated`'s `Display` carries every candidate's own diagnosis
        // beside the action.
        kernel::types::error::GatewayError::AllGated {
            resume_after: None,
            human_action: Some(_),
            ..
        } => GatewayDisposition::Pause {
            resume_after: None,
            reason: err.to_string(),
        },
        // A fault that may clear on its own, and budget left to wait for it. Keyed on
        // the gateway's own typed verdict (`is_retryable`, fed by the contributions it
        // classified) rather than on message text, so a provider rewording an error
        // cannot turn a permanent failure into an infinite retry.
        other if other.is_retryable() && attempts_so_far + 1 < max_attempts => {
            GatewayDisposition::Retry {
                resume_after: now + retry_backoff(attempts_so_far),
                reason: format!(
                    "transient failure, retrying (attempt {} of {max_attempts}): {other}",
                    attempts_so_far + 1
                ),
            }
        }
        other => GatewayDisposition::Fail(other.to_string()),
    }
}

/// Exponential backoff for retry `n` (0-based): 2s, 4s, 8s … capped at 60s.
///
/// Deterministic on purpose — no jitter. The deadline is journaled into `RunPaused` and
/// read back by the scheduler, so it is computed once and never recomputed; jitter would
/// buy thundering-herd protection the `claim_due` batch already bounds, at the cost of a
/// value a reader cannot reproduce from the journal.
pub(crate) fn retry_backoff(attempts_so_far: u32) -> chrono::Duration {
    let secs = 2i64.saturating_pow(attempts_so_far.min(16) + 1);
    chrono::Duration::seconds(secs.min(60))
}

// `est_prompt_tokens` lived here: it computed the `est` figure the deleted
// `OrchestratorError::PromptOverBudget` reported. SP-7a moved window fit to the
// gateway's `ContextWindowGate`, which computes its own (pessimistic, tool-schema
// counting) estimate and reports it in the skip, so this one had no remaining caller and
// `clippy -D warnings` named it. Deleted rather than kept behind an `#[allow]` — a
// diagnostic helper for a diagnostic that no longer exists is dead weight, and the
// gateway's `engine::util::estimate_input_tokens_pessimistic` is the estimate that
// matters now.

#[cfg(test)]
mod tests {
    use super::*;

    /// SP-7b AC6 — `ContextBudgeted` folds FIRST-wins.
    ///
    /// A budget a later event can rewrite is not a fence. The whole determinism argument is
    /// that drive 2 reproduces drive 1's cut, and LAST-wins would let a second record move a
    /// cut a completed turn was already hashed against — which surfaces as a
    /// `DeterminismViolation` on a resume, not as a wrong answer here.
    ///
    /// The hazard this guard exists for is that the two nearest templates in `fold_journal`
    /// itself — `fold.expansions` (`PlanExpanded`) and `fold.selections` (`PlannerSelected`)
    /// — are both LAST-wins `insert`, so the correct discipline is ONE TOKEN away from the
    /// code most likely to be copied, and both spellings compile. Mutation-verified: with
    /// `.entry(..).or_insert_with(..)` replaced by `.insert(..)` this fails, reporting the
    /// second record's `9999`/`["b"]`.
    ///
    /// The latch covers the WHOLE record, not only the integer. `dropped_tools` is a replay
    /// input too (see [`super::ContextBudget`]), so a second record moving the dropped set
    /// while the budget held would change `system` and `tools` just as surely — and an
    /// `or_insert` that folded only the budget would leave that half LAST-wins in a way the
    /// integer assertion could not see.
    #[test]
    fn the_first_context_budget_wins() {
        use orchestrator_core::{EffectId, JournalEvent, NodeId};
        let eid = EffectId("eid-1".into());
        let ev = |budget_bytes: u64, dropped: &str| JournalEvent::ContextBudgeted {
            node: NodeId("n1".into()),
            effect_id: eid.clone(),
            budget_bytes,
            source_window: 4096,
            retained_bytes: 0,
            dropped_deps: 0,
            dropped_tools: vec![dropped.to_string()],
        };
        let fold = fold_journal(&[(0, ev(1000, "a")), (1, ev(9999, "b"))]);
        assert_eq!(
            fold.context_budgets.get(&eid),
            Some(&ContextBudget {
                budget_bytes: 1000,
                dropped_tools: vec!["a".to_string()],
            }),
            "the FIRST record wins WHOLE — a later one must not move a cut already hashed \
             against, in either of the two fields a replay reproduces it from"
        );
    }

    /// SP-7b AC6, the other half — FIRST-wins is PER EFFECT ID, not per run.
    ///
    /// `the_first_context_budget_wins` above feeds ONE effect id twice, so every record it
    /// folds is a duplicate. That leaves "FIRST record wins" readable as a run-global latch,
    /// which is a misreading the phrase invites and which compiles. The map is keyed by
    /// `EffectId`, so the latch is PER KEY.
    ///
    /// **The key the production emitter uses is `effect_id(node, 0, 0)` — ONE budget per agent
    /// NODE, not one per turn** (`drive_agent`, `agent.rs`). The `system` half is assembled
    /// once, above the ReAct turn loop, and is turn-INVARIANT by construction; only `messages`
    /// grows across turns, and the transcript is explicitly out of this slice's scope (spec §2).
    /// So re-budgeting per turn would make `system` a function of the transcript and couple the
    /// two halves the design deliberately separates. The `0` in the key is that decision, not a
    /// placeholder.
    ///
    /// This test's own two keys are therefore SIBLING NODES rather than two turns of one node —
    /// what the per-key latch keeps apart in production is distinct nodes, a `Map`'s children
    /// and a `Loop`'s iterations. It was named `each_turn_of_one_node_…` before the emitter
    /// existed, which asserted the design was the opposite of what shipped; renamed rather than
    /// annotated, since a test name is read far more often than its doc.
    ///
    /// Mutation-verified, and the two guards are complementary rather than nested:
    /// - `if fold.context_budgets.is_empty() { insert(..) }` — a run-global latch — leaves
    ///   `the_first_context_budget_wins` GREEN and fails this test's second assertion with
    ///   `left: None, right: Some(9999)`.
    /// - `.insert(..)` for `.entry(..).or_insert(..)` — LAST-wins — fails that test with
    ///   `Some(9999)` and leaves THIS one green, because its two events carry different keys.
    ///
    /// Keying by `node` instead of `effect_id` — `.entry(EffectId(node.0.clone()))`, the
    /// mutation `Fold::context_budgets`' doc warns about — is caught by BOTH tests rather
    /// than by either alone, because each looks up by the effect id it wrote and so gets
    /// `None`. Neither is uniquely the guard for it.
    #[test]
    fn each_effect_id_keeps_its_own_context_budget() {
        use orchestrator_core::{EffectId, JournalEvent, NodeId};
        let row = |node: &str, effect_id: &str, budget_bytes: u64| JournalEvent::ContextBudgeted {
            node: NodeId(node.into()),
            effect_id: EffectId(effect_id.into()),
            budget_bytes,
            source_window: 4096,
            retained_bytes: 0,
            dropped_deps: 0,
            dropped_tools: vec![],
        };
        let fold = fold_journal(&[
            (0, row("n1", "eid-node-1", 1000)),
            (1, row("n2", "eid-node-2", 9999)),
        ]);
        assert_eq!(
            fold.context_budgets
                .get(&EffectId("eid-node-1".into()))
                .map(|b| b.budget_bytes),
            Some(1000),
            "the first node's budget, keyed by ITS effect id"
        );
        assert_eq!(
            fold.context_budgets
                .get(&EffectId("eid-node-2".into()))
                .map(|b| b.budget_bytes),
            Some(9999),
            "the second is a different effect id, so FIRST-wins must not hand it the first's \
             budget"
        );
    }

    #[test]
    fn fold_journal_captures_plan_expansions() {
        use orchestrator_core::{Graph, JournalEvent, Node, NodeId, NodeKind};
        let subgraph = Graph {
            nodes: vec![Node {
                id: NodeId("n1".into()),
                kind: NodeKind::ModelCall {
                    chain: "c".into(),
                    payload: serde_json::json!(0),
                },
                deps: vec![],
            }],
        };
        let events = vec![(
            0u64,
            JournalEvent::PlanExpanded {
                node: NodeId("e".into()),
                subgraph: subgraph.clone(),
                node_plans: std::collections::HashMap::new(),
            },
        )];
        let fold = fold_journal(&events);
        assert_eq!(
            fold.expansions
                .get(&NodeId("e".into()))
                .map(|g| g.nodes.len()),
            Some(1),
            "PlanExpanded folds into fold.expansions"
        );
    }

    #[test]
    fn fold_captures_the_intent_idempotency_key() {
        use orchestrator_core::{JournalEvent, NodeId};
        let eid = effect_id("n1", 0, 1);
        let events = vec![(
            0u64,
            JournalEvent::EffectIntent {
                node: NodeId("n1".into()),
                effect_id: eid.clone(),
                idempotency_key: "the-key".into(),
                args_hash: "h".into(),
                seq: 0,
            },
        )];
        let fold = fold_journal(&events);
        assert_eq!(fold.intents.get(&eid), Some(&"the-key".to_string()));
    }

    /// THE guard. Two `EffectRecorded` events for the SAME effect_id — reachable via
    /// the two-phase Mutation path's in-doubt `Confirmed` reconcile — must count ONCE.
    /// Summing the event stream instead of keying by effect id double-counts here, and
    /// the overcount compounds on every resume.
    #[test]
    fn duplicate_effect_records_count_their_usage_only_once() {
        use orchestrator_core::{EffectClass, EffectId, JournalEvent, NodeId, TokenUsage};
        let usage = TokenUsage {
            input_tokens: 100,
            output_tokens: 50,
            total_tokens: 150,
            cost_micro_usd: None,
        };
        let ev = |seq: Seq| {
            (
                seq,
                JournalEvent::EffectRecorded {
                    node: NodeId("n1".into()),
                    effect_id: EffectId("same-id".into()),
                    class: EffectClass::Mutation,
                    input_hash: "h".into(),
                    seq,
                    output: EffectOutput::Inline(serde_json::Value::Null),
                    observation: None,
                    usage: Some(usage),
                },
            )
        };
        let fold = fold_journal(&[ev(0), ev(1)]);
        assert_eq!(
            fold.spent(),
            150,
            "one effect id must contribute its usage once, not once per event"
        );
    }

    #[test]
    fn distinct_effects_sum_their_usage() {
        use orchestrator_core::{EffectClass, EffectId, JournalEvent, NodeId, TokenUsage};
        let mk = |id: &str, total: u32, seq: Seq| {
            (
                seq,
                JournalEvent::EffectRecorded {
                    node: NodeId("n1".into()),
                    effect_id: EffectId(id.into()),
                    class: EffectClass::Pure,
                    input_hash: "h".into(),
                    seq,
                    output: EffectOutput::Inline(serde_json::Value::Null),
                    observation: None,
                    usage: Some(TokenUsage {
                        input_tokens: 0,
                        output_tokens: 0,
                        total_tokens: total,
                        cost_micro_usd: None,
                    }),
                },
            )
        };
        let fold = fold_journal(&[mk("a", 100, 0), mk("b", 250, 1)]);
        assert_eq!(fold.spent(), 350);
    }

    /// The compacted-spend analogue of `duplicate_effect_records_count_their_usage_only_once`.
    /// A `MapCompacted` folded TWICE (or folded alongside a surviving child record)
    /// must count each child once: the manifest re-enters the ledger under the child's
    /// ORIGINAL effect id, so the `HashMap` key does the deduping — not a running sum.
    #[test]
    fn a_map_compacted_manifest_counts_its_children_once_however_often_it_is_folded() {
        use orchestrator_core::{
            ChildStatus, CompactChild, Digest, EffectClass, JournalEvent, NodeId, TokenUsage,
        };
        let child = |index: usize, total: u32| CompactChild {
            index,
            status: ChildStatus::Ok,
            digest: Some(Digest("d".into())),
            input_hash: Some("h".into()),
            usage: Some(TokenUsage {
                input_tokens: 0,
                output_tokens: total,
                total_tokens: total,
                cost_micro_usd: None,
            }),
        };
        let manifest = || JournalEvent::MapCompacted {
            node: NodeId("m".into()),
            children: vec![child(0, 100), child(1, 200)],
        };
        // A child record that outlived compaction: same effect id as the manifest's
        // entry for index 0, so it must not be counted a second time.
        let survivor = JournalEvent::EffectRecorded {
            node: NodeId("m/0".into()),
            effect_id: effect_id("m/0", 0, 0),
            class: EffectClass::Pure,
            input_hash: "h".into(),
            seq: 0,
            output: EffectOutput::Inline(serde_json::Value::Null),
            observation: None,
            usage: Some(TokenUsage {
                input_tokens: 0,
                output_tokens: 100,
                total_tokens: 100,
                cost_micro_usd: None,
            }),
        };
        let fold = fold_journal(&[(0, manifest())]);
        assert_eq!(fold.spent(), 300, "each compacted child counts once");
        let twice = fold_journal(&[(0, manifest()), (1, manifest())]);
        assert_eq!(
            twice.spent(),
            300,
            "folding the manifest twice is idempotent"
        );
        let mixed = fold_journal(&[(0, survivor), (1, manifest())]);
        assert_eq!(
            mixed.spent(),
            300,
            "a surviving child record and its manifest entry share one effect id"
        );
    }

    /// Additivity for the new `CompactChild.usage` field: a `MapCompacted` serialized
    /// BEFORE it existed still deserializes and folds exactly as it always did —
    /// memo rebuilt, spend zero (those children's tokens are already gone; the fix
    /// cannot invent them, and pretending otherwise would be worse than reporting a
    /// short ledger for a pre-fix run).
    #[test]
    fn a_pre_fix_map_compacted_without_usage_still_deserializes_and_folds() {
        use orchestrator_core::JournalEvent;
        let json = r#"{"MapCompacted":{"node":"m","children":[
            {"index":0,"status":"Ok","digest":"abc","input_hash":"h"}]}}"#;
        let event: JournalEvent = serde_json::from_str(json).expect("old manifest deserializes");
        let fold = fold_journal(&[(0, event)]);
        assert_eq!(fold.spent(), 0, "no usage recorded ⇒ no usage folded");
        assert!(
            fold.memo.contains_key(&effect_id("m/0", 0, 0))
                && fold.node_last_output.contains_key(&NodeId("m/0".into())),
            "the memo rebuild is untouched by the added field"
        );
    }

    #[test]
    fn a_budget_is_folded_from_run_started_and_the_latest_raise_wins() {
        use orchestrator_core::{JournalEvent, TokenBudget};
        let evs = vec![
            (
                0,
                JournalEvent::RunStarted {
                    version: "v1".into(),
                    budget: Some(TokenBudget {
                        total_tokens: 1_000,
                    }),
                    money_budget: None,
                    issuer: None,
                },
            ),
            (
                1,
                JournalEvent::BudgetRaised {
                    new_total_tokens: 5_000,
                },
            ),
            (
                2,
                JournalEvent::BudgetRaised {
                    new_total_tokens: 2_000,
                },
            ),
        ];
        let fold = fold_journal(&evs);
        assert_eq!(
            fold.budget(),
            Some(2_000),
            "latest wins — lowering is a legitimate way to halt a run"
        );
    }

    /// AG-12: an `EffectRecorded` charging `micro` micro-dollars under effect id `id`.
    fn priced_effect(id: &str, micro: u64, seq: Seq) -> (Seq, orchestrator_core::JournalEvent) {
        use orchestrator_core::{EffectClass, EffectId, JournalEvent, NodeId, TokenUsage};
        (
            seq,
            JournalEvent::EffectRecorded {
                node: NodeId("n1".into()),
                effect_id: EffectId(id.into()),
                class: EffectClass::Pure,
                input_hash: "h".into(),
                seq,
                output: EffectOutput::Inline(serde_json::Value::Null),
                observation: None,
                usage: Some(TokenUsage {
                    input_tokens: 10,
                    output_tokens: 10,
                    total_tokens: 20,
                    cost_micro_usd: Some(micro),
                }),
            },
        )
    }

    /// AG-12: the money cap folds from `RunStarted.money_budget` and the latest
    /// `MoneyBudgetRaised`, and the two caps never move each other.
    #[test]
    fn a_money_budget_is_folded_and_the_latest_money_raise_wins() {
        use orchestrator_core::{JournalEvent, MoneyBudget, TokenBudget};
        let evs = vec![
            (
                0,
                JournalEvent::RunStarted {
                    version: "v1".into(),
                    budget: Some(TokenBudget { total_tokens: 900 }),
                    money_budget: Some(MoneyBudget {
                        total_micro_usd: 1_000,
                    }),
                    issuer: None,
                },
            ),
            (
                1,
                JournalEvent::MoneyBudgetRaised {
                    new_total_micro_usd: 5_000,
                },
            ),
            (
                2,
                JournalEvent::BudgetRaised {
                    new_total_tokens: 7_000,
                },
            ),
            (
                3,
                JournalEvent::MoneyBudgetRaised {
                    new_total_micro_usd: 3_000,
                },
            ),
        ];
        let fold = fold_journal(&evs);
        assert_eq!(fold.money_budget(), Some(3_000), "latest money raise wins");
        assert_eq!(
            fold.budget(),
            Some(7_000),
            "a money raise never moves the token cap"
        );
        assert_eq!(crate::executor::money_spend_of(&evs), (0, Some(3_000)));

        let money_only = fold_journal(&[(
            0,
            JournalEvent::RunStarted {
                version: "v1".into(),
                budget: None,
                money_budget: Some(MoneyBudget {
                    total_micro_usd: 42,
                }),
                issuer: None,
            },
        )]);
        assert_eq!(
            (money_only.budget(), money_only.money_budget()),
            (None, Some(42))
        );
    }

    /// AG-12 review (HIGH): a money cap exists only if the run STARTED with one. A
    /// `MoneyBudgetRaised` on a run whose `RunStarted.money_budget` is `None` moves
    /// nothing — it can race a drive that folded "no cap" and so journals every call
    /// uncosted, and a cap reported over spend it never counted is worse than no cap.
    #[test]
    fn a_money_raise_on_a_run_that_started_without_a_money_cap_introduces_none() {
        use orchestrator_core::{JournalEvent, TokenBudget};
        let evs = vec![
            (
                0,
                JournalEvent::RunStarted {
                    version: "v1".into(),
                    budget: Some(TokenBudget { total_tokens: 900 }),
                    money_budget: None,
                    issuer: None,
                },
            ),
            (
                1,
                JournalEvent::MoneyBudgetRaised {
                    new_total_micro_usd: 5_000,
                },
            ),
        ];
        let fold = fold_journal(&evs);
        assert_eq!(fold.money_budget(), None);
        assert_eq!(crate::executor::money_spend_of(&evs), (0, None));
    }

    /// AG-12: money spend is keyed by effect id exactly like tokens — a duplicate record
    /// (the two-phase `Confirmed` reconcile) counts ONCE, distinct effects sum, and a
    /// compacted Map child's cost re-enters under its original id.
    #[test]
    fn money_spend_is_keyed_by_effect_id_and_survives_compaction() {
        use orchestrator_core::{ChildStatus, CompactChild, JournalEvent, NodeId, TokenUsage};
        let fold = fold_journal(&[
            priced_effect("a", 300, 0),
            priced_effect("a", 300, 1),
            priced_effect("b", 50, 2),
        ]);
        assert_eq!(
            fold.money_spent(),
            350,
            "dup counted once, distinct effects sum"
        );

        let manifest = (
            3,
            JournalEvent::MapCompacted {
                node: NodeId("m".into()),
                children: vec![CompactChild {
                    index: 0,
                    status: ChildStatus::Ok,
                    digest: None,
                    input_hash: None,
                    usage: Some(TokenUsage {
                        input_tokens: 1,
                        output_tokens: 1,
                        total_tokens: 2,
                        cost_micro_usd: Some(1_000),
                    }),
                }],
            },
        );
        let fold = fold_journal(&[manifest.clone(), manifest]);
        assert_eq!(
            fold.money_spent(),
            1_000,
            "a compacted child's cost counts once"
        );
        assert_eq!(
            crate::executor::money_spend_of(&[priced_effect("x", 7, 0)]),
            (7, None)
        );
    }

    #[test]
    fn an_unbudgeted_run_folds_no_budget_and_no_spend() {
        use orchestrator_core::JournalEvent;
        let evs = vec![(
            0,
            JournalEvent::RunStarted {
                version: "v1".into(),
                budget: None,
                money_budget: None,
                issuer: None,
            },
        )];
        let fold = fold_journal(&evs);
        assert_eq!(fold.budget(), None);
        assert_eq!(fold.spent(), 0);
    }

    #[test]
    fn a_received_signal_is_folded_by_node_id() {
        let evs = vec![(
            0,
            JournalEvent::SignalReceived {
                node: NodeId("gate".into()),
                payload: serde_json::json!({"decision": "approved"}),
                actor: None,
            },
        )];
        let fold = fold_journal(&evs);
        assert_eq!(
            fold.signal_for(&NodeId("gate".into())).unwrap()["decision"],
            "approved"
        );
    }

    /// Last delivery wins while the node is still paused — an operator must be able to
    /// correct a mistaken decision before the run resumes.
    #[test]
    fn a_later_signal_overwrites_an_earlier_one_for_the_same_node() {
        let sig = |seq: Seq, d: &str| {
            (
                seq,
                JournalEvent::SignalReceived {
                    node: NodeId("gate".into()),
                    payload: serde_json::json!({ "decision": d }),
                    actor: None,
                },
            )
        };
        let fold = fold_journal(&[sig(0, "rejected"), sig(1, "approved")]);
        assert_eq!(
            fold.signal_for(&NodeId("gate".into())).unwrap()["decision"],
            "approved"
        );
    }

    /// THE guard for this slice's trap. The deadline is recorded ONCE and folded
    /// thereafter; a second `SignalAwaited` must not move it. Recomputing `now + timeout`
    /// on each execution is the bug this pins.
    #[test]
    fn the_first_recorded_deadline_wins_and_is_never_moved() {
        let t0 = chrono::DateTime::<chrono::Utc>::from_timestamp(1_000_000, 0).unwrap();
        let t1 = chrono::DateTime::<chrono::Utc>::from_timestamp(9_000_000, 0).unwrap();
        let ev = |seq: Seq, d| {
            (
                seq,
                JournalEvent::SignalAwaited {
                    node: NodeId("gate".into()),
                    deadline: Some(d),
                },
            )
        };
        let fold = fold_journal(&[ev(0, t0), ev(1, t1)]);
        assert_eq!(
            fold.deadline_for(&NodeId("gate".into())),
            Some(Some(t0)),
            "the ORIGINAL deadline must survive; a later record must not extend it"
        );
    }

    /// Whole-slice review I1 — a deadline-LESS `SignalAwaited` folds as a real value, so
    /// the node reads back as "already waiting" and its first-execution branch (which
    /// journals the event) fires exactly once. Dropping the `None` here is what let the
    /// node re-record itself on every drive.
    #[test]
    fn a_deadline_less_await_still_records_that_the_node_is_waiting() {
        let ev = |seq: Seq| {
            (
                seq,
                JournalEvent::SignalAwaited {
                    node: NodeId("gate".into()),
                    deadline: None,
                },
            )
        };
        let fold = fold_journal(&[ev(0)]);
        assert_eq!(
            fold.deadline_for(&NodeId("gate".into())),
            Some(None),
            "`Some(None)` = began waiting, with no deadline — NOT `None` = never waited"
        );

        // And first-wins still holds across the two shapes: a later `Some` must not
        // retro-fit a deadline onto a gate that began waiting without one.
        let later = (
            1,
            JournalEvent::SignalAwaited {
                node: NodeId("gate".into()),
                deadline: Some(
                    chrono::DateTime::<chrono::Utc>::from_timestamp(9_000_000, 0).unwrap(),
                ),
            },
        );
        let fold = fold_journal(&[ev(0), later]);
        assert_eq!(fold.deadline_for(&NodeId("gate".into())), Some(None));
    }

    #[test]
    fn a_node_with_no_signal_and_no_deadline_folds_to_none() {
        let fold = fold_journal(&[]);
        assert_eq!(fold.signal_for(&NodeId("gate".into())), None);
        assert_eq!(fold.deadline_for(&NodeId("gate".into())), None);
        assert_eq!(fold.failure_for(&NodeId("gate".into())), None);
    }

    /// **Whole-slice review, Important.** A `NodeFailed` folds, keyed by node, FIRST wins —
    /// the verdict a resume reads must be the one the run actually stopped on, not a later
    /// re-derivation of it. Without this arm an expired `AwaitSignal` gate re-ran on every
    /// drive: it re-appended its own `NodeFailed`, and a late `SignalReceived` completed it
    /// as *approved*.
    ///
    /// The fold is deliberately inert for every other node kind — see `Fold::failed`.
    #[test]
    fn a_node_failure_is_folded_by_node_id_and_the_first_verdict_wins() {
        let fail = |seq: Seq, error: &str| {
            (
                seq,
                JournalEvent::NodeFailed {
                    node: NodeId("gate".into()),
                    error: error.into(),
                },
            )
        };
        let fold = fold_journal(&[fail(0, "deadline passed"), fail(1, "something else")]);
        assert_eq!(
            fold.failure_for(&NodeId("gate".into())),
            Some("deadline passed"),
            "the ORIGINAL verdict survives a later one"
        );
        assert_eq!(fold.failure_for(&NodeId("other".into())), None);

        // SP-OPS-1.3: the same rows also yield an ATTEMPT COUNT, which is what bounds
        // the transient-retry loop. Distinct from both siblings: `failed` is first-wins
        // (one verdict) and `failure_messages` is a SET of distinct messages, so a
        // provider returning the identical 500 forever collapses to 1 there and would
        // never reach the bound. This counts ROWS.
        assert_eq!(fold.attempts_for(&NodeId("gate".into())), 2);
        assert_eq!(fold.attempts_for(&NodeId("other".into())), 0);
    }

    /// **SP-OPS-1.3 — the counter must count repeats of the SAME message.** The bound
    /// exists for exactly the case a provider fails identically every time; counting
    /// distinct messages (as `failure_messages` does, correctly, for its own question)
    /// would leave that case unbounded.
    #[test]
    fn the_attempt_counter_counts_identical_failures() {
        let fail = |seq: Seq| {
            (
                seq,
                JournalEvent::NodeFailed {
                    node: NodeId("n1".into()),
                    error: "provider error (status 500)".into(),
                },
            )
        };
        let fold = fold_journal(&[fail(0), fail(1), fail(2)]);
        assert_eq!(
            fold.attempts_for(&NodeId("n1".into())),
            3,
            "three identical failures are three attempts, not one"
        );
    }

    fn at(unix_secs: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::<chrono::Utc>::from_timestamp(unix_secs, 0).expect("valid timestamp")
    }

    fn gopt(name: &str, outcome: orchestrator_core::GateOutcome) -> orchestrator_core::GateOption {
        orchestrator_core::GateOption {
            name: name.to_string(),
            outcome,
        }
    }

    /// The two fold asymmetries are OPPOSITE and both load-bearing, exactly as s1's are.
    #[test]
    fn gate_decisions_are_last_wins_and_the_menu_is_first_wins() {
        use orchestrator_core::GateOutcome;
        let events = vec![
            (
                1,
                JournalEvent::GateAwaited {
                    node: NodeId("release".into()),
                    deadline: Some(at(1_000)),
                    options: vec![
                        gopt("ship", GateOutcome::Complete),
                        gopt("hold", GateOutcome::Fail),
                    ],
                },
            ),
            (
                2,
                JournalEvent::GateDecided {
                    node: NodeId("release".into()),
                    option: "hold".into(),
                    actor: "alice".into(),
                    note: None,
                },
            ),
            // An operator corrects themselves before the run resumes: LAST wins.
            (
                3,
                JournalEvent::GateDecided {
                    node: NodeId("release".into()),
                    option: "ship".into(),
                    actor: "alice".into(),
                    note: Some("legal cleared it".into()),
                },
            ),
            // A second ask must NOT move the deadline or the menu: FIRST wins.
            // Overwriting the deadline IS the never-expires bug.
            (
                4,
                JournalEvent::GateAwaited {
                    node: NodeId("release".into()),
                    deadline: Some(at(9_999)),
                    options: vec![gopt("escalate", GateOutcome::Complete)],
                },
            ),
        ];
        let fold = fold_journal(&events);

        let d = fold
            .gate_decision_for(&NodeId("release".into()))
            .expect("decided");
        assert_eq!(d.option, "ship", "LAST decision wins");
        assert_eq!(d.actor, "alice");
        assert_eq!(d.note.as_deref(), Some("legal cleared it"));

        assert_eq!(
            fold.deadline_for(&NodeId("release".into())),
            Some(Some(at(1_000))),
            "FIRST ask wins — a later one must not push the deadline forward"
        );
        assert_eq!(
            fold.menu_for(&NodeId("release".into())).map(|m| m.len()),
            Some(2),
            "FIRST menu wins — the human was shown THIS menu, not the later one-option ask"
        );
        assert_eq!(
            fold.menu_for(&NodeId("release".into())).unwrap()[0].name,
            "ship"
        );
        // The OUTCOME survives the fold too, not just the name — §5 calls it "as much a
        // part of the offer as the name", because a menu whose options all read as
        // `Complete` would make every rejected gate resume as an approval.
        assert_eq!(
            fold.menu_for(&NodeId("release".into())).unwrap()[1].outcome,
            GateOutcome::Fail
        );
    }

    /// The indefinite gate: `None` is folded as a REAL value, so the node's "have I begun
    /// asking?" question is answered by the KEY, not by the value. Without this the node
    /// re-journals `GateAwaited` on every drive.
    #[test]
    fn a_deadline_less_gate_records_that_it_began_asking() {
        use orchestrator_core::GateOutcome;
        let events = vec![(
            1,
            JournalEvent::GateAwaited {
                node: NodeId("release".into()),
                deadline: None,
                options: vec![gopt("approve", GateOutcome::Complete)],
            },
        )];
        let fold = fold_journal(&events);
        assert_eq!(fold.deadline_for(&NodeId("release".into())), Some(None));
        assert!(fold.menu_for(&NodeId("release".into())).is_some());
    }

    /// The two asymmetries are OPPOSITE and both load-bearing, exactly as s1's and s2's
    /// are: the ANSWER is last-wins (an operator corrects themselves before the run
    /// resumes) and the QUESTION is first-wins (the human was asked THIS question).
    #[test]
    fn agent_answers_are_last_wins_and_the_prompt_is_first_wins() {
        let events = vec![
            (
                1,
                JournalEvent::AgentAwaited {
                    node: NodeId("review".into()),
                    deadline: Some(at(1_000)),
                    prompt: "Original question?".into(),
                },
            ),
            (
                2,
                JournalEvent::AgentAnswered {
                    node: NodeId("review".into()),
                    text: "first answer".into(),
                    actor: "alice".into(),
                },
            ),
            (
                3,
                JournalEvent::AgentAnswered {
                    node: NodeId("review".into()),
                    text: "corrected answer".into(),
                    actor: "alice".into(),
                },
            ),
            (
                4,
                JournalEvent::AgentAwaited {
                    node: NodeId("review".into()),
                    deadline: Some(at(9_999)),
                    prompt: "Rewritten question?".into(),
                },
            ),
        ];
        let fold = fold_journal(&events);

        let a = fold
            .agent_answer_for(&NodeId("review".into()))
            .expect("answered");
        assert_eq!(a.text, "corrected answer", "LAST answer wins");
        assert_eq!(a.actor, "alice");

        assert_eq!(
            fold.prompt_for(&NodeId("review".into())),
            Some("Original question?"),
            "FIRST question wins — the human was asked THIS one"
        );
        assert_eq!(
            fold.deadline_for(&NodeId("review".into())),
            Some(Some(at(1_000))),
            "AgentAwaited folds into the SHARED deadlines map, first-wins"
        );
    }

    /// The INDEFINITE human agent — `AgentBacking::Human { timeout: None }`, which is a
    /// real configuration and not a hypothetical (see `AgentBacking` in
    /// `orchestrator-core::registry`, whose `timeout` is an `Option`). Its `AgentAwaited`
    /// carries `deadline: None`, and that `None` must be folded as a REAL value: the
    /// map's KEY answers "has this node begun asking?", which is a different question
    /// from "by when?".
    ///
    /// Guarding the exact bug s1's whole-slice review already found once on the
    /// `SignalAwaited` arm (I1: the deadline-less arm was an empty `{}`, so the value was
    /// dropped and the key never appeared). `wait_or_expire` keys `NotYetAsking` off the
    /// OUTER `Option` of `deadline_for`, so dropping it would make a deadline-less human
    /// agent look like it had never asked on EVERY drive: it would re-journal
    /// `AgentAwaited` each time, and a re-ask is not human-bounded. s2 shipped the same
    /// guard for `GateAwaited` (`a_deadline_less_gate_records_that_it_began_asking`); this
    /// is its s3 twin, and it reddens under `if deadline.is_some() { … }` on the
    /// `AgentAwaited` fold arm — a mutation the rest of the workspace does not detect.
    #[test]
    fn a_deadline_less_human_agent_records_that_it_began_asking() {
        let events = vec![(
            1,
            JournalEvent::AgentAwaited {
                node: NodeId("review".into()),
                deadline: None,
                prompt: "Ship it?".into(),
            },
        )];
        let fold = fold_journal(&events);

        assert_eq!(
            fold.deadline_for(&NodeId("review".into())),
            Some(None),
            "key PRESENT with value None — began asking, with no deadline"
        );
        assert_eq!(
            fold.prompt_for(&NodeId("review".into())),
            Some("Ship it?"),
            "the question is durable even when the SLA is not"
        );
    }

    fn lopt(name: &str, stops: bool) -> orchestrator_core::LoopGateOption {
        orchestrator_core::LoopGateOption {
            name: name.to_string(),
            stops,
        }
    }

    /// The DEADLINE, the prompt and the menu are FIRST-wins: a second ask must not
    /// retroactively change what a human's answer meant, nor when it is due. The decision
    /// is LAST-wins: an operator may correct it before resume.
    ///
    /// The s4 twin of `gate_decisions_are_last_wins_and_the_menu_is_first_wins` (s2) and
    /// `agent_answers_are_last_wins_and_the_prompt_is_first_wins` (s3), and it asserts the
    /// same three things they do for the same reasons — including the deadline, which the
    /// first version of this test dropped. `Fold::deadlines` is SHARED, `wait_or_expire`
    /// reads it without knowing which kind wrote it, and a LAST-wins deadline is the
    /// never-expires bug: a run force-woken every ten minutes under a one-hour SLA
    /// re-arms its deadline on every drive and never fires it.
    #[test]
    fn the_loop_gate_fold_is_first_wins_for_the_menu_and_last_wins_for_the_decision() {
        let node = NodeId("lp/0/__gate__".into());
        let events = vec![
            (
                1,
                JournalEvent::LoopGateAwaited {
                    node: node.clone(),
                    deadline: Some(at(1_000)),
                    prompt: "first question".into(),
                    menu: vec![lopt("done", true), lopt("again", false)],
                },
            ),
            (
                2,
                JournalEvent::LoopGateAwaited {
                    node: node.clone(),
                    deadline: Some(at(9_999)),
                    prompt: "second question".into(),
                    menu: vec![lopt("done", false)],
                },
            ),
            (
                3,
                JournalEvent::LoopGateDecided {
                    node: node.clone(),
                    option: "again".into(),
                    actor: "a".into(),
                },
            ),
            (
                4,
                JournalEvent::LoopGateDecided {
                    node: node.clone(),
                    option: "done".into(),
                    actor: "b".into(),
                },
            ),
        ];
        let fold = fold_journal(&events);

        assert_eq!(
            fold.deadline_for(&node),
            Some(Some(at(1_000))),
            "FIRST ask wins — a later one must not push the deadline forward; \
             overwriting it IS the never-expires bug"
        );

        let menu = fold.loop_gate_menu_for(&node).expect("menu folded");
        assert_eq!(
            menu.len(),
            2,
            "FIRST menu wins — the human was shown THIS menu, not the later one-option ask"
        );
        assert_eq!(
            menu[0].name, "done",
            "the option NAME survives the fold, in order: it is the side of the match \
             Task 6 checks a decision against"
        );
        assert!(
            menu[0].stops,
            "FIRST menu wins: the second ask must not flip `stops`"
        );
        assert_eq!(
            menu[1].name, "again",
            "the whole menu is folded, not just its head"
        );
        // `stops` is as much a part of the offer as the name — s2's twin makes the same
        // point about `GateOutcome`. A menu whose options all read the same way would make
        // every "keep going" answer converge the loop, or every "we're done" answer spin it.
        assert!(!menu[1].stops, "per-option `stops`, not a single flag");

        assert_eq!(
            fold.loop_gate_prompt_for(&node).expect("prompt folded"),
            "first question",
            "FIRST prompt wins"
        );
        let decision = fold.loop_gate_decision_for(&node).expect("decision folded");
        assert_eq!(decision.actor, "b", "LAST decision wins");
        // The OPTION as well as the actor: it is what Task 6 matches against the journaled
        // menu, so a decision that folds without its name is a decision no arm can honour.
        // The two decisions name DIFFERENT options on purpose — with one option this
        // assertion would hold even if the fold dropped the name and kept the first.
        assert_eq!(
            decision.option, "done",
            "LAST decision's option, not the first"
        );
    }

    /// The fold copies `actor` VERBATIM and never launders a degenerate one.
    ///
    /// This replaces a test that pinned the `Option`-shaped distinction between "nobody
    /// said who" (`None`) and "somebody claimed to be the empty string" (`Some("")`).
    /// That premise is gone: `LoopGateDecided.actor` is now a required `String`, because
    /// a loop-gate decision is an approval — answering `continue` authorizes another
    /// iteration of spend — and an approval always records who claimed to give it. There
    /// is no unattributed state left to distinguish.
    ///
    /// What survives is worth keeping, because the narrowing did not make it automatic.
    /// `""` is still expressible, and a plausible-looking "helpful" fold — `if
    /// actor.is_empty() { "unknown".into() }` — would mirror what torii's
    /// `cmd::gate::actor_or` legitimately does at the WRITE side. Doing it HERE instead
    /// is a laundering bug: it makes a journal row that literally reads `""` display as
    /// `unknown`, which is precisely what a row written THROUGH `actor_or` (an operator
    /// whose `$USER` was unresolvable) also displays as. Two different failures — the CLI
    /// was bypassed, versus the CLI could not name the operator — would become one
    /// indistinguishable audit line, and the fold is where a run's history stops being
    /// re-derivable from the journal.
    #[test]
    fn a_loop_gate_decisions_actor_folds_verbatim_including_an_empty_one() {
        let claimed_empty = NodeId("lp/0/__gate__".into());
        let named = NodeId("lp/1/__gate__".into());
        let fold = fold_journal(&[
            (
                1,
                JournalEvent::LoopGateDecided {
                    node: claimed_empty.clone(),
                    option: "done".into(),
                    actor: String::new(),
                },
            ),
            (
                2,
                JournalEvent::LoopGateDecided {
                    node: named.clone(),
                    option: "done".into(),
                    actor: "unknown".into(),
                },
            ),
        ]);

        assert_eq!(
            fold.loop_gate_decision_for(&claimed_empty)
                .expect("decided")
                .actor,
            "",
            "an empty actor folds as the empty string — never re-labelled `unknown`, \
             which is what a WRITER that routed through `actor_or` would have stored"
        );
        // The sibling catches a DIFFERENT mutation, NOT the laundering one: the assertion
        // above already catches that unaided — `if actor.is_empty() { "unknown".into() }`
        // in the fold arm reddens it on ITS line, mutation-proven, and execution never
        // reaches this assertion at all.
        //
        // What the assertion above cannot see is a fold that BLANKS the actor regardless
        // of what was appended, because its expected value IS `""`, so such a fold agrees
        // with it; only a node whose actor is non-empty notices. Mutation: `actor:
        // String::new()` in the fold arm reddens HERE and leaves the one above green.
        //
        // The non-empty value is `"unknown"` rather than an arbitrary name because it is
        // also the exact string the laundering bug would invent, so the pair doubles as
        // the audit distinction — bypassed CLI versus unnameable operator — held apart.
        assert_eq!(
            fold.loop_gate_decision_for(&named).expect("decided").actor,
            "unknown",
            "…and a genuinely-`unknown` actor is still stored as written, so the two \
             stay distinguishable from each other"
        );
    }

    /// `LoopGateAwaited` is the FOURTH writer of the SHARED `deadlines` map, so
    /// "has this node begun asking?" still has one answer for every waiting kind. The
    /// `None` is folded THROUGH — dropping it is the re-ask-every-drive bug s1 shipped.
    ///
    /// It also writes ONLY its own kind-specific record. That is the other half of the
    /// four-writer bookkeeping and it is load-bearing in both directions: the shared map
    /// must see this ask, and no other kind's per-kind record may. If a loop gate leaked
    /// into `agent_prompts`, `run_human_agent`'s missing-question arm — which exists
    /// precisely to fail loud when a node bears ANOTHER kind's awaited record — would
    /// instead resume a human-backed `Agent` with a loop gate's question and let
    /// `AgentAnswered` complete it.
    #[test]
    fn a_deadline_less_loop_gate_records_that_it_began_asking() {
        let node = NodeId("lp/0/__gate__".into());
        let fold = fold_journal(&[(
            1,
            JournalEvent::LoopGateAwaited {
                node: node.clone(),
                deadline: None,
                prompt: "q".into(),
                menu: vec![lopt("done", true)],
            },
        )]);
        assert_eq!(
            fold.deadline_for(&node),
            Some(None),
            "the key must be PRESENT with a None value: present = began asking, \
             None = no deadline"
        );
        assert_eq!(
            fold.loop_gate_prompt_for(&node),
            Some("q"),
            "the question is durable even when the SLA is not"
        );
        assert!(
            fold.loop_gate_menu_for(&node).is_some(),
            "and so is the menu it was asked with"
        );

        // The SHARED map, and nothing else. One negative assertion per sibling kind.
        assert!(
            fold.prompt_for(&node).is_none(),
            "a loop gate is not answerable by `AgentAnswered`, so its prompt must not \
             land in `agent_prompts`"
        );
        assert!(
            fold.menu_for(&node).is_none(),
            "nor its menu in the `HumanGate` menu map — the two vocabularies differ \
             (`stops` vs `GateOutcome`)"
        );
        assert!(
            !fold.has_signal_ask(&node),
            "nor may it claim to be an `AwaitSignal` ask"
        );
    }

    /// The classifier's whole rule, one case per arm: a deadline pauses to it, a named
    /// human action pauses INDEFINITELY, and neither fails.
    ///
    /// Renamed from `classify_gateway_error_pauses_only_on_timed_allgated`, whose name
    /// asserted the pre-M1-reversal rule — "only" became false the moment the
    /// human-action arm existed, and a test name that states the old rule is worse than
    /// no name at all for the next reader.
    #[test]
    fn classify_gateway_error_pauses_on_a_deadline_or_a_human_action_and_fails_on_neither() {
        use kernel::types::error::{GatewayError, HumanAction};
        let t = chrono::DateTime::from_timestamp(1_000_000_000, 0).unwrap();
        // Timed AllGated → Pause (reason names the instant).
        match classify_gateway_error(
            &GatewayError::AllGated {
                attempts_detail: Vec::new(),
                attribution: None,
                resume_after: Some(t),
                skipped: vec![],
                human_action: None,
            },
            0,
            1,
            chrono::Utc::now(),
        ) {
            GatewayDisposition::Pause {
                resume_after,
                reason,
            } => {
                assert_eq!(resume_after, Some(t));
                assert!(reason.contains(&t.to_string()), "reason names t: {reason}");
            }
            d => panic!("expected Pause, got {d:?}"),
        }
        // No deadline but a HUMAN action → the HOTL pause: `resume_after: None`, so the
        // scheduler stores a NULL `next_wake` and only `force_wake` moves it. This arm
        // is the M1 reversal (see the function's doc): it used to fail, and a failed run
        // is unreachable by every supported command — `force_wake` matches only
        // `status = 'paused'`.
        match classify_gateway_error(
            &GatewayError::AllGated {
                attempts_detail: Vec::new(),
                attribution: None,
                resume_after: None,
                skipped: vec![
                    "r:m — estimated 20000 input tokens exceeds the model's 8192-token \
                 context window"
                        .to_string(),
                ],
                human_action: Some(HumanAction::UseLargerContextWindow),
            },
            0,
            1,
            chrono::Utc::now(),
        ) {
            GatewayDisposition::Pause {
                resume_after,
                reason,
            } => {
                assert!(
                    resume_after.is_none(),
                    "a human action is not a deadline: waking this on a timer returns it \
                     to the identical refusal forever, so the pause must carry no instant"
                );
                assert!(
                    reason.contains("8192-token context window")
                        && reason.contains("larger context window"),
                    "and the durable reason carries the candidate's diagnosis AND the \
                     remedy — it is the only thing telling the operator what to change \
                     before they `force_wake`: {reason}"
                );
            }
            d => panic!("expected the HOTL Pause, got {d:?}"),
        }
        // Neither a deadline nor an action → still a FAIL, which is M1's fail-fast
        // instinct kept rather than discarded: a pause no one and nothing can clear is
        // strictly worse than a failure, because it stalls silently instead of reporting.
        let blind = GatewayError::AllGated {
            attempts_detail: Vec::new(),
            attribution: None,
            resume_after: None,
            skipped: vec!["r:m — gated".to_string()],
            human_action: None,
        };
        let blind_msg = blind.to_string();
        assert!(
            matches!(classify_gateway_error(&blind, 0, 1, chrono::Utc::now()), GatewayDisposition::Fail(m) if m == blind_msg),
            "an AllGated naming no remedy at all must fail"
        );
        // A PAUSE carries the per-candidate diagnostics and the remedy too, and this is
        // what makes SP-7a's `all_gated_error` change reach anybody. That function now
        // keeps `human_action` beside a `resume_after` — a chain with one breaker-open
        // candidate and one whose window is too small yields both — but this reason is
        // what gets journaled into `RunPaused` and read back by `torii status`, so a
        // hand-built string that names only the instant discards the whole diagnosis at
        // the last step. The FAIL arm below has always used `err.to_string()`; the pause
        // arm did not, which meant the recoverable case told the operator strictly less
        // than the terminal one.
        match classify_gateway_error(
            &GatewayError::AllGated {
                attempts_detail: Vec::new(),
                attribution: None,
                resume_after: Some(t),
                skipped: vec![
                    "noop:small — circuit breaker open".to_string(),
                    "noop:big — estimated 200000 input tokens exceeds the model's \
                 128000-token context window"
                        .to_string(),
                ],
                human_action: Some(HumanAction::UseLargerContextWindow),
            },
            0,
            1,
            chrono::Utc::now(),
        ) {
            GatewayDisposition::Pause { reason, .. } => {
                assert!(
                    reason.contains("128000-token context window"),
                    "the paused run's durable reason must carry each candidate's own \
                     diagnosis: {reason}"
                );
                assert!(
                    reason.contains("larger context window"),
                    "and the remedy, which no amount of waiting supplies: {reason}"
                );
            }
            d => panic!("expected Pause, got {d:?}"),
        }
        // The reversal is NOT window-specific, and this case is why the narrow fix was
        // rejected: `TopUpCredits` is a credit/auth remedy, and a run gated on it was
        // just as terminal and just as unrecoverable. Any named human action pauses.
        let credits = GatewayError::AllGated {
            attempts_detail: Vec::new(),
            attribution: None,
            resume_after: None,
            skipped: vec!["r:m — model locked out (Auth)".to_string()],
            human_action: Some(HumanAction::TopUpCredits),
        };
        let credits_msg = credits.to_string();
        match classify_gateway_error(&credits, 0, 1, chrono::Utc::now()) {
            GatewayDisposition::Pause {
                resume_after,
                reason,
            } => {
                assert!(resume_after.is_none(), "the HOTL class, here too");
                assert_eq!(
                    reason, credits_msg,
                    "and the reason is the error's own `Display`, not a paraphrase"
                );
            }
            d => panic!("expected the HOTL Pause for a credits remedy, got {d:?}"),
        }
        // Other errors → Fail.
        let budget = GatewayError::BudgetExceeded {
            estimated: 1.0,
            remaining: 0.0,
        };
        assert!(matches!(
            classify_gateway_error(&budget, 0, 1, chrono::Utc::now()),
            GatewayDisposition::Fail(_)
        ));
    }

    /// SP-DEC-3 D5 / AC8, end to end: an exhaustion made only of input rejections is
    /// `retryable: false`, so even with transient-retry budget left (`max_attempts = 3`)
    /// the run FAILS rather than re-sending an input no candidate can serve. The engine's
    /// `an_exhaustion_of_input_rejections_is_not_retryable_and_not_all_gated` is what
    /// proves the gateway produces `retryable: false`; this pins what the executor does
    /// with it. The other half: a rejection beside a gated candidate is `AllGated` on
    /// that gate (`an_input_rejection_beside_a_breaker_open_candidate_pauses_on_that_gate`),
    /// which must PAUSE — the gate clears and the walk then passes the rejection.
    #[test]
    fn an_input_rejected_exhaustion_fails_instead_of_retrying() {
        use kernel::types::error::GatewayError;
        let t = chrono::Utc::now() + chrono::Duration::minutes(5);
        let gated = GatewayError::AllGated {
            attempts_detail: Vec::new(),
            attribution: None,
            resume_after: Some(t),
            skipped: vec!["hosted:big — circuit breaker open".into()],
            human_action: None,
        };
        assert!(matches!(
            classify_gateway_error(&gated, 0, 3, chrono::Utc::now()),
            GatewayDisposition::Pause { resume_after: Some(r), .. } if r == t
        ));
        let exhausted = GatewayError::AllAttemptsFailed {
            attribution: None,
            attempts: 1,
            errors: "[laya:english] adapter 'laya' cannot serve this input: image".into(),
            attempts_detail: vec![],
            retryable: false,
        };
        assert!(matches!(
            classify_gateway_error(&exhausted, 0, 3, chrono::Utc::now()),
            GatewayDisposition::Fail(_)
        ));
        let bare = GatewayError::InputRejected {
            usage: None,
            adapter: "laya".into(),
            message: "image input".into(),
        };
        assert!(matches!(
            classify_gateway_error(&bare, 0, 3, chrono::Utc::now()),
            GatewayDisposition::Fail(_)
        ));
    }
}
