//! Durability hooks on the executor: round-boundary snapshots (`write_snapshot`,
//! §5.2), post-Consolidate compaction (`compact_map`, §5.3) and the
//! completed-agent compaction (`compact_agent`, AG-8 #149). Split out of
//! `super` for readability; all are `impl Executor` methods sharing its state.

use orchestrator_core::{
    ChildStatus, CompactChild, EffectOutput, JournalEvent, NodeId, OrchestratorError, RunId,
    Snapshot, effect_id,
};

use super::{Executor, RunOutcome};

impl Executor {
    /// Compact a completed `Map`'s per-child journal records (§5.3): collect its
    /// children's `EffectRecorded` (structural path `"{map}/{i}"`), ensure each
    /// output is addressable in the CAS (an inline one is `put` to obtain its
    /// digest; a ref already has one), then `compact` the journal — drop those
    /// child records and append a `MapCompacted` manifest of `{index, status,
    /// digest, input_hash}`. Failed children (which journaled no output) are
    /// recorded from the Map's result manifest as `Failed`. A no-CAS executor
    /// skips compaction (nowhere to keep the content addressable).
    pub(super) async fn compact_map(
        &self,
        run: RunId,
        map: &NodeId,
        outcome: &RunOutcome,
    ) -> Result<(), OrchestratorError> {
        let Some(content) = &self.content else {
            return Ok(());
        };
        let events = self
            .journal
            .load(run)
            .await
            .map_err(OrchestratorError::Journal)?;
        let prefix = format!("{}/", map.0);

        let mut remove_seqs = Vec::new();
        // Keyed by child index, not pushed, so a child with TWO `EffectRecorded`
        // events (the two-phase Mutation path's in-doubt `Confirmed` reconcile can
        // append a second one for the same effect id) collapses to ONE manifest
        // entry, last-wins — matching what `fold_journal`'s keyed `insert` would have
        // done with those records. Two entries for one index would have been harmless
        // for the memo but would DOUBLE-COUNT the child's tokens once the manifest
        // carries `usage`.
        let mut children: std::collections::BTreeMap<usize, CompactChild> =
            std::collections::BTreeMap::new();
        for (seq, event) in &events {
            let JournalEvent::EffectRecorded {
                node,
                input_hash,
                output,
                usage,
                ..
            } = event
            else {
                continue;
            };
            let Some(index) = node
                .0
                .strip_prefix(&prefix)
                .and_then(|i| i.parse::<usize>().ok())
            else {
                continue;
            };
            remove_seqs.push(*seq);
            // Materialize the child's content address: a ref already has one; an
            // inline value is put into the CAS (same bytes `split_output` would
            // have written, so the digest is stable).
            let digest = match output {
                EffectOutput::Ref(r) => r.digest.clone(),
                EffectOutput::Inline(value) => content.put(&serde_json::to_vec(value)?).await?,
            };
            children.insert(
                index,
                CompactChild {
                    index,
                    status: ChildStatus::Ok,
                    digest: Some(digest),
                    input_hash: Some(input_hash.clone()),
                    // SP-DATA-5: carry the child's spend onto the manifest — the
                    // record holding it is about to be deleted.
                    usage: *usage,
                },
            );
        }
        let mut children: Vec<CompactChild> = children.into_values().collect();

        if remove_seqs.is_empty() {
            return Ok(()); // already compacted, or a body kind with no child records
        }

        // Record the failed children (no journal record to drop) from the Map's
        // result manifest, so the compacted manifest describes the whole fan-out.
        if let Some(results) = outcome
            .outputs
            .get(map)
            .and_then(|o| o.get("results"))
            .and_then(|r| r.as_array())
        {
            for r in results {
                if r.get("error").is_some()
                    && let Some(index) = r.get("index").and_then(|i| i.as_u64())
                {
                    children.push(CompactChild {
                        index: index as usize,
                        status: ChildStatus::Failed,
                        digest: None,
                        input_hash: None,
                        // A failed child journaled no `EffectRecorded`, so it has no
                        // spend to preserve.
                        usage: None,
                    });
                }
            }
        }
        children.sort_by_key(|c| c.index);

        self.journal
            .compact(
                run,
                &remove_seqs,
                JournalEvent::MapCompacted {
                    node: map.clone(),
                    children,
                },
            )
            .await
            .map_err(OrchestratorError::Journal)
    }

    /// Compact a completed `Agent` node's Pure model-turn records into an
    /// [`JournalEvent::AgentCompacted`] manifest (AG-8 #149): the turn records
    /// at `effect_id(node, k, 0)` for `k < max_steps` are dropped, their
    /// content becomes addressable in the CAS, and the manifest keeps
    /// `{index, digest, input_hash, usage}` per turn so the fold rebuilds the
    /// memo and the spend survives. Tool effects (the `k+1` ids) and any
    /// other node kind stay verbatim: a tool's side effects must remain
    /// addressable for reconcile-on-resume.
    ///
    /// Without a content store this is a no-op (nowhere to keep the content
    /// addressable) — the same rule `compact_map` follows. A completed agent
    /// with no pure turns (a human-backed agent) compacts to nothing.
    pub(super) async fn compact_agent(
        &self,
        run: RunId,
        agent: &NodeId,
    ) -> Result<(), OrchestratorError> {
        let Some(content) = &self.content else {
            return Ok(());
        };
        // The exact effect ids of the node's model turns. Tool effects sit at
        // `effect_id(node, k, j+1)`, so the `j == 0` turn ids alone are what
        // compaction may remove — a tool's record can never be matched here.
        let turn_ids: std::collections::HashMap<orchestrator_core::EffectId, usize> = (0..self
            .max_steps)
            .map(|k| (effect_id(&agent.0, k as u64, 0), k))
            .collect();
        let events = self
            .journal
            .load(run)
            .await
            .map_err(OrchestratorError::Journal)?;

        let mut remove_seqs = Vec::new();
        // Keyed by turn index, last-wins like `compact_map`'s children (a
        // duplicated `Confirmed` reconcile collapses to one entry rather than
        // double-counting the turn's spend).
        let mut turns: std::collections::BTreeMap<usize, CompactChild> =
            std::collections::BTreeMap::new();
        for (seq, event) in &events {
            let JournalEvent::EffectRecorded {
                effect_id: eid,
                input_hash,
                output,
                usage,
                ..
            } = event
            else {
                continue;
            };
            let Some(&index) = turn_ids.get(eid) else {
                continue;
            };
            remove_seqs.push(*seq);
            let digest = match output {
                EffectOutput::Ref(r) => r.digest.clone(),
                EffectOutput::Inline(value) => content.put(&serde_json::to_vec(value)?).await?,
            };
            turns.insert(
                index,
                CompactChild {
                    index,
                    status: ChildStatus::Ok,
                    digest: Some(digest),
                    input_hash: Some(input_hash.clone()),
                    usage: *usage,
                },
            );
        }
        let turns: Vec<CompactChild> = turns.into_values().collect();
        if remove_seqs.is_empty() {
            return Ok(()); // nothing to collapse (e.g. a human-backed agent)
        }
        self.journal
            .compact(
                run,
                &remove_seqs,
                JournalEvent::AgentCompacted {
                    node: agent.clone(),
                    turns,
                },
            )
            .await
            .map_err(OrchestratorError::Journal)
    }

    /// Write a round-boundary [`Snapshot`] of the current outcome to the journal's
    /// snapshot store (§5.2). Its `seq` is the current max journal `Seq` — the
    /// boundary a resume folds past; each completed node's output is carried as a
    /// ref-or-inline [`EffectOutput`] (large ones split into the CAS, keeping the
    /// snapshot lean). A backend without snapshot support no-ops (trait default).
    ///
    /// `fold` supplies the SP-DATA-5 ledger scalars. They are not derivable from
    /// `outcome`, and a snapshot without them is only safe for as long as nothing
    /// folds tail-only — see [`Snapshot::spent`].
    pub(super) async fn write_snapshot(
        &self,
        run: RunId,
        outcome: &RunOutcome,
        fold: &super::Fold,
    ) -> Result<(), OrchestratorError> {
        let events = self
            .journal
            .load(run)
            .await
            .map_err(OrchestratorError::Journal)?;
        let seq = events.iter().map(|(seq, _)| *seq).max().unwrap_or(0);
        // AG-8 #148: reach the fold this snapshot must store. `fold` is the
        // DRIVE-START fold (shared immutably, never mutated by the drive), so
        // it covers only through `covered_seq` — fold this drive's own journaled
        // events past that point onto a clone. The delta is the drive's live
        // events, small by construction; the load itself is the pre-existing
        // one this function already paid for `seq`.
        let mut snapshot_fold = fold.clone();
        let covered = fold.covered_seq;
        let delta: Vec<_> = events
            .iter()
            .filter(|(s, _)| covered.is_none_or(|c| *s > c))
            .cloned()
            .collect();
        super::support::fold_into(&mut snapshot_fold, &delta);
        let state = serde_json::to_value(&snapshot_fold).map_err(|e| {
            OrchestratorError::Journal(orchestrator_core::JournalError::Backend(format!(
                "snapshot state for {run:?} does not serialize: {e}"
            )))
        })?;
        let mut outputs = Vec::with_capacity(outcome.outputs.len());
        for (node, value) in &outcome.outputs {
            outputs.push((node.clone(), self.split_output(value).await?));
        }
        let snap = Snapshot {
            seq,
            completed: outcome.completed.clone(),
            skipped: outcome.skipped.clone(),
            outputs,
            // Journaled + this drive's live tally: the same total the gate reads, so a
            // seeded resume starts from where the run actually is, not where its
            // journal prefix left off.
            spent: fold.spent(),
            budget: fold.budget(),
            // AG-12: the money half, same live-inclusive total the money gate reads.
            spent_micro_usd: fold.money_spent(),
            money_budget_micro_usd: fold.money_budget(),
            // The executor version fences a tail resume (AG-8 #148) — and a
            // same-binary writer always sets it, so an empty version means a
            // pre-#148 row and refuses (in `snapshot_tail_fold`) rather than
            // resuming across a seam.
            version: self.version.clone(),
            state: Some(state),
        };
        self.journal
            .snapshot(run, snap)
            .await
            .map_err(OrchestratorError::Journal)
    }
}
