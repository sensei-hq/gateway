//! Engine-owned human answers (#193, engine half of torii#47).
//!
//! Today every human answer arrives as a RAW journal append: torii (or any
//! holder of the journal) writes `GateDecided`/`SignalReceived`/etc. with
//! whatever `actor` string it chose, and the engine folds it — the `actor`
//! is attribution, not authentication. The APIs in this module are the
//! engine-owned alternative: each one authorizes the answerer BEFORE
//! appending anything, and records the authenticated principal's id as
//! `actor`.
//!
//! The check, in order:
//! 1. **Identity** (when wired): the executor's [`Authorizer`] validates the
//!    principal — `Err` (unknown or unvalidated identity) is a refusal.
//! 2. **Permission**: the principal must be on the node's approver list
//!    (exactly, on both id and role), or be the run's issuer (by id). An
//!    absent list is OPEN — any answer is accepted, today's behavior exactly.
//!    A `Some(vec![])` therefore admits ONLY the issuer.
//!
//! On refusal the API returns
//! [`OrchestratorError::NotAuthorized`](orchestrator_core::OrchestratorError::NotAuthorized)
//! and appends NOTHING — the journal length is unchanged, so the caller can
//! correct the principal or the list and answer again. On success it appends
//! the decision event and returns its `Seq`.
//!
//! A raw journal append remains free text: anyone who can reach the journal
//! can still write any `actor`. The authentication guarantee is scoped to
//! THESE APIs, not to the journal fields.
//!
//! The issuer is read from the journal's `RunStarted` (the executor's
//! [`with_issuer`](Executor::with_issuer) stamped it at submit), never from
//! the answering executor's own configuration — a different executor asking
//! on the run's behalf does not move the issuer. The approver list is read
//! from the graph the CALLER hands in, for the same reason every executor
//! reads the graph it is handed: the engine cannot see the scheduler's copy.

use orchestrator_core::{
    EffectId, GateSpec, Graph, JournalEvent, NodeId, NodeKind, OrchestratorError, Principal, RunId,
    Seq,
};

use super::Executor;

impl Executor {
    /// Answer a [`NodeKind::HumanGate`] by picking one of its menu options:
    /// journal a `GateDecided`, authorized (see the module doc).
    pub async fn answer_gate(
        &self,
        run: RunId,
        graph: &Graph,
        node: &NodeId,
        option: &str,
        note: Option<String>,
        by: Principal,
    ) -> Result<Seq, OrchestratorError> {
        self.checked_append(run, graph, node, node, &by, AnswerKind::Gate, |actor| {
            JournalEvent::GateDecided {
                node: node.clone(),
                option: option.to_string(),
                actor,
                note,
            }
        })
        .await
    }

    /// Answer an [`NodeKind::AwaitSignal`] node by node id: journal a
    /// `SignalReceived`, authorized. `actor` is the authenticated decider
    /// (`by.id`); machine signals journalled directly keep `None`.
    pub async fn answer_signal(
        &self,
        run: RunId,
        graph: &Graph,
        node: &NodeId,
        payload: serde_json::Value,
        by: Principal,
    ) -> Result<Seq, OrchestratorError> {
        self.checked_append(run, graph, node, node, &by, AnswerKind::Signal, |actor| {
            JournalEvent::SignalReceived {
                node: node.clone(),
                payload,
                actor: Some(actor),
            }
        })
        .await
    }

    /// Answer the [`NodeKind::AwaitSignal`] that declares `key` (AG-8 #136):
    /// journal a `SignalReceivedKey`, authorized against THAT node's approver
    /// list. Refuses with `InvalidGraph` when no node declares the key.
    pub async fn answer_signal_key(
        &self,
        run: RunId,
        graph: &Graph,
        key: &str,
        payload: serde_json::Value,
        by: Principal,
    ) -> Result<Seq, OrchestratorError> {
        let node = graph
            .nodes
            .iter()
            .find(|n| {
                matches!(
                    &n.kind,
                    NodeKind::AwaitSignal { key: Some(k), .. } if k == key
                )
            })
            .map(|n| n.id.clone())
            .ok_or_else(|| {
                OrchestratorError::InvalidGraph(format!("no AwaitSignal node declares key {key:?}"))
            })?;
        self.checked_append(
            run,
            graph,
            &node,
            &node,
            &by,
            AnswerKind::SignalKey,
            |actor| JournalEvent::SignalReceivedKey {
                key: key.to_string(),
                payload,
                actor: Some(actor),
            },
        )
        .await
    }

    /// Answer a human-backed [`NodeKind::Agent`] node with free text: journal
    /// an `AgentAnswered`, authorized. The text becomes the node's output;
    /// only `actor` is redacted (the writer obligation on the event).
    pub async fn answer_agent(
        &self,
        run: RunId,
        graph: &Graph,
        node: &NodeId,
        text: String,
        by: Principal,
    ) -> Result<Seq, OrchestratorError> {
        self.checked_append(run, graph, node, node, &by, AnswerKind::Agent, |actor| {
            JournalEvent::AgentAnswered {
                node: node.clone(),
                text,
                actor,
            }
        })
        .await
    }

    /// Answer a [`GateSpec::Human`] loop gate by picking one of its menu
    /// options: journal a `LoopGateDecided`, authorized against the LOOP
    /// node's approver list.
    ///
    /// Two ids, because the two facts live at different paths: `node` is the
    /// LOOP node (its `GateSpec::Human.approvers` is the list that is
    /// checked), while `gate` is the per-iteration decision path
    /// `"{loop}/{i}/__gate__"` the event is journaled at — the arm that
    /// reads the decision back keys on THAT path, so a decision journaled at
    /// the loop id would be dead. `torii run gate decide --node` already
    /// takes the gate path for a loop gate; this API just makes the pair
    /// explicit. The `NotAuthorized` refusal names `gate`, the path the
    /// decision would have carried.
    pub async fn answer_loop_gate(
        &self,
        run: RunId,
        graph: &Graph,
        node: &NodeId,
        gate: &NodeId,
        option: &str,
        by: Principal,
    ) -> Result<Seq, OrchestratorError> {
        self.checked_append(run, graph, node, gate, &by, AnswerKind::LoopGate, |actor| {
            JournalEvent::LoopGateDecided {
                node: gate.clone(),
                option: option.to_string(),
                actor,
            }
        })
        .await
    }

    /// Answer a [`GateSpec::HumanOnce`] loop gate with the free-text stop
    /// condition: journal a `LoopGateDecided` whose `option` is the condition
    /// (the once gate journals an empty menu; its answer IS the condition),
    /// authorized against the LOOP node's approver list.
    pub async fn answer_loop_once(
        &self,
        run: RunId,
        graph: &Graph,
        node: &NodeId,
        condition: &str,
        by: Principal,
    ) -> Result<Seq, OrchestratorError> {
        self.checked_append(run, graph, node, node, &by, AnswerKind::LoopOnce, |actor| {
            JournalEvent::LoopGateDecided {
                node: node.clone(),
                option: condition.to_string(),
                actor,
            }
        })
        .await
    }

    /// Answer a confirm-before-run tool call (AG-15): journal a
    /// `ToolConfirmDecided`, authorized against the AGENT node's approver
    /// list — the call's node is the agent whose turn asked.
    #[allow(clippy::too_many_arguments)]
    pub async fn answer_tool_confirm(
        &self,
        run: RunId,
        graph: &Graph,
        node: &NodeId,
        call: &EffectId,
        approved: bool,
        note: Option<String>,
        by: Principal,
    ) -> Result<Seq, OrchestratorError> {
        self.checked_append(
            run,
            graph,
            node,
            node,
            &by,
            AnswerKind::ToolConfirm,
            |actor| JournalEvent::ToolConfirmDecided {
                node: node.clone(),
                effect_id: call.clone(),
                approved,
                actor,
                note,
            },
        )
        .await
    }

    /// The shared spine: resolve the node's approver list from the handed
    /// graph (for the kind this API answers), authorize `by` against the
    /// list and the journaled issuer, and only then append. `make` receives
    /// the REDACTED actor string.
    ///
    /// `node` is the GRAPH node the approver list is read from; `event_node`
    /// is where the decision would have been journaled, and is what a refusal
    /// names. The two differ only for a `GateSpec::Human` loop gate, whose
    /// list lives on the `Loop` node but whose decision lives at the
    /// per-iteration gate path.
    #[allow(clippy::too_many_arguments)]
    async fn checked_append(
        &self,
        run: RunId,
        graph: &Graph,
        node: &NodeId,
        event_node: &NodeId,
        by: &Principal,
        want: AnswerKind,
        make: impl FnOnce(String) -> JournalEvent,
    ) -> Result<Seq, OrchestratorError> {
        let approvers = approvers_for(graph, node, want)?;
        let issuer = self.run_issuer(run).await?;
        self.authorize_answer(by, approvers, issuer.as_ref(), event_node)
            .await?;
        let actor = self.redact_text(by.id.clone());
        self.append(run, make(actor)).await
    }

    /// Fold the journal for its ONE run-level fact these APIs need: the
    /// issuer `RunStarted` recorded at submit. Only `RunStarted` carries an
    /// issuer and it is appended once, so the first one wins; everything else
    /// in the journal is irrelevant here and is not folded.
    async fn run_issuer(&self, run: RunId) -> Result<Option<Principal>, OrchestratorError> {
        let events = self
            .journal
            .load(run)
            .await
            .map_err(OrchestratorError::Journal)?;
        for (_, event) in &events {
            if let JournalEvent::RunStarted { issuer, .. } = event {
                return Ok(issuer.clone());
            }
        }
        Ok(None)
    }

    /// The two-part check, in the order the module documents: identity first
    /// (when an authorizer is wired), then permission. Either refusal is
    /// `NotAuthorized` — and, since this runs BEFORE any append, a refusal
    /// journals nothing.
    async fn authorize_answer(
        &self,
        by: &Principal,
        approvers: &Option<Vec<Principal>>,
        issuer: Option<&Principal>,
        node: &NodeId,
    ) -> Result<(), OrchestratorError> {
        let refused = |by: &Principal| OrchestratorError::NotAuthorized {
            principal: by.clone(),
            node: node.clone(),
        };
        if let Some(authorizer) = &self.authorizer
            && authorizer.authorize(by).await.is_err()
        {
            return Err(refused(by));
        }
        let admitted = match approvers {
            None => true,
            Some(list) => list.contains(by) || issuer.is_some_and(|issuer| issuer.id == by.id),
        };
        if admitted { Ok(()) } else { Err(refused(by)) }
    }
}

/// Which human-decision KIND one of the answer APIs answers. A node of any
/// OTHER kind is `InvalidGraph` — journaling a `GateDecided` at a signal node
/// would fold into the wrong side-map, so the cross-kind refusal is enforced
/// here rather than trusted to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnswerKind {
    Gate,
    Signal,
    SignalKey,
    Agent,
    LoopGate,
    LoopOnce,
    ToolConfirm,
}

impl AnswerKind {
    /// The kind's name, for the `InvalidGraph` refusal.
    fn label(self) -> &'static str {
        match self {
            AnswerKind::Gate => "HumanGate",
            AnswerKind::Signal | AnswerKind::SignalKey => "AwaitSignal",
            AnswerKind::Agent | AnswerKind::ToolConfirm => "Agent",
            AnswerKind::LoopGate => "Human loop gate",
            AnswerKind::LoopOnce => "HumanOnce loop gate",
        }
    }

    /// Whether `kind` is the node kind this API answers. The loop gates add a
    /// second hop: both live on a `Loop` node, distinguished by `GateSpec`.
    fn accepts(self, kind: &NodeKind) -> Option<&Option<Vec<Principal>>> {
        match (self, kind) {
            (AnswerKind::Gate, NodeKind::HumanGate { approvers, .. }) => Some(approvers),
            (
                AnswerKind::Signal | AnswerKind::SignalKey,
                NodeKind::AwaitSignal { approvers, .. },
            ) => Some(approvers),
            (AnswerKind::Agent | AnswerKind::ToolConfirm, NodeKind::Agent { approvers, .. }) => {
                Some(approvers)
            }
            (
                AnswerKind::LoopGate,
                NodeKind::Loop {
                    gate: GateSpec::Human { approvers, .. },
                    ..
                },
            ) => Some(approvers),
            (
                AnswerKind::LoopOnce,
                NodeKind::Loop {
                    gate: GateSpec::HumanOnce { approvers, .. },
                    ..
                },
            ) => Some(approvers),
            _ => None,
        }
    }
}

/// The approver list that answers over `node`, read from the handed graph —
/// for the kind the calling API answers, and ONLY that kind. An absent list
/// is OPEN (`None`); a present list is checked exactly (id AND role), and the
/// issuer rides along by id (see [`Executor::authorize_answer`]). A node of
/// any other kind (or no such node) is `InvalidGraph` — answering the wrong
/// kind is a caller bug, not an authorization refusal.
fn approvers_for<'a>(
    graph: &'a Graph,
    node: &NodeId,
    want: AnswerKind,
) -> Result<&'a Option<Vec<Principal>>, OrchestratorError> {
    let found = graph.nodes.iter().find(|n| &n.id == node);
    let Some(n) = found else {
        return Err(OrchestratorError::InvalidGraph(format!(
            "node {node:?} is not in the graph"
        )));
    };
    want.accepts(&n.kind).ok_or_else(|| {
        OrchestratorError::InvalidGraph(format!("node {node:?} is not a {}", want.label()))
    })
}
