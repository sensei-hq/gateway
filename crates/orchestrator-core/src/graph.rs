use serde::{Deserialize, Serialize};

use crate::error::OrchestratorError;
use crate::ids::NodeId;
use crate::principal::Principal;

/// The kind of work a node performs. Two variants: a raw `ModelCall` that
/// compiles directly into an `InferenceRequest` (slice 1), and an `Agent` node
/// that runs a durable ReAct loop over a named agent (slice 2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NodeKind {
    ModelCall {
        chain: String,
        payload: serde_json::Value,
    },
    Agent {
        agent: crate::registry::AgentRef,
        input: serde_json::Value,
        /// Optional phase selecting a per-phase chain (`AgentDefinition::chains`);
        /// `None` resolves via the agent's explicit `chain` or its `(area,kind)`
        /// binding. A node attribute, fixed for the run — not a mid-loop transition.
        phase: Option<String>,
        /// Who may answer a human-backed agent node's question (`#193`): `None`
        /// (and any pre-#193 graph) is OPEN — any answer is accepted, today's
        /// behavior exactly. `Some(list)` admits only principals exactly matching
        /// an entry on both id and role, plus the run's issuer (by id); a
        /// `Some(vec![])` therefore admits ONLY the issuer. Read by the
        /// executor's `answer_agent`/`answer_tool_confirm`; a model-backed
        /// agent has no human answer, so the field is inert there.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approvers: Option<Vec<Principal>>,
    },
    /// A single DAG node that fans out INTERNALLY over `over`, running `body`
    /// once per item concurrently (bounded by `concurrency`), then folding the
    /// children into one result under `aggregation` (§3.4). Graph-splicing the
    /// children as first-class nodes is deferred.
    Map {
        body: MapBody,
        over: Vec<serde_json::Value>,
        concurrency: usize,
        aggregation: Aggregation,
    },
    /// Aggregate the survivors of a `Map` (§3.5). Soft-depends on `over` (so it
    /// runs even when the Map ended `Failed`), reads the Map's **successful**
    /// results, and runs `body` once over them. If fewer than `min_viable`
    /// survived, it halts loudly (`ConsolidateStarved`) rather than synthesizing
    /// over an empty/degenerate set.
    Consolidate {
        over: NodeId,
        min_viable: usize,
        body: MapBody,
    },
    /// Iterate `body` at path `"{loop}/{i}"`, feeding each iteration's output into
    /// the next as input (refine), until `gate` says Stop or `max_iters` is
    /// reached. Cap-without-Stop completes best-effort (`converged: false`), never
    /// a bare fail (§10.3); a body failure fails the Loop. Output:
    /// `{ iterations, converged, output }`. The body drives a leaf effect
    /// (`ModelCall`/`Agent`) or a whole graph (`Subgraph`/`Expand`, SP-3 s5) per
    /// iteration; the gate is a pure predicate, a journaled gate-agent, or — since
    /// SP-6 s4 — a PERSON picking from an enumerated menu ([`GateSpec`]).
    ///
    /// AG-8 #143: an OPTIONAL money budget backstop on the coordinator
    /// (`Loop` + `Expand`): once the run's money spend crosses
    /// `budget_micro_usd - synthesis_reserve_micro_usd`, iteration stops
    /// best-effort (`converged: false`) and exactly one finalize turn runs at
    /// `"{loop}/finalize"` from the accumulated output — the reserve is what
    /// guarantees that turn has calls left. Both fields are `#[serde(default)]`:
    /// unbudgeted loops behave exactly as before.
    Loop {
        body: LoopBody,
        input: serde_json::Value,
        gate: GateSpec,
        max_iters: usize,
        #[serde(default)]
        budget_micro_usd: Option<u64>,
        #[serde(default)]
        synthesis_reserve_micro_usd: Option<u64>,
    },
    /// A node whose work is a whole nested DAG, driven under this node's path in
    /// the SAME run (SP-3). `Box` breaks the recursive type (NodeKind → Graph →
    /// Node → NodeKind). Static this slice; slice 3 produces subgraphs at runtime.
    Subgraph { graph: Box<Graph> },
    /// A deterministic conditional (SP-3): test predecessor `on`'s output, run the
    /// first arm whose `BranchCond` matches (else `default`) as a nested graph under
    /// `"{branch}/{label}/…"`. Pure over `on`'s memoized output ⇒ resume recomputes
    /// the same arm, no branch journaling. Static this slice.
    Branch {
        on: NodeId,
        arms: Vec<(BranchCond, Graph)>,
        default: Graph,
    },
    /// A node that produces a nested subgraph AT RUNTIME (impure), drives it under
    /// `"{expand}/…"`, and folds its sink map as output (SP-3 slice 3). Unlike
    /// `Subgraph` (static) and `Branch` (pure decision), the produced graph comes
    /// from an injected `Planner`, so it is journaled as `PlanExpanded` and
    /// reconstructed from the journal on resume — never re-planned. `input` is a
    /// static `Value` this slice (author-provided); slice 4/5 threads it from a
    /// predecessor's output. No sibling-id references, so `namespace_graph`'s
    /// `other => other.clone()` arm and `validate_dag` need no `Expand` case.
    Expand {
        input: serde_json::Value,
        /// REQUIRED (SP-OPS-1.2, analysis §2.4). Deliberately NOT `#[serde(default)]`:
        /// the `Default` is [`PlannerRef::Injected`], which is the *test* variant, and
        /// `with_planner` has no production caller — so a defaulted `planner` parsed
        /// cleanly and then failed mid-run with "no planner wired", after the run had
        /// begun. `Select` is no better a default (no planning-area registry content
        /// ships). An author must choose, and the failure belongs at parse time.
        planner: PlannerRef,
    },
    /// SP-6 s1: pause until an external signal arrives for this node (HITL).
    ///
    /// `timeout` is a DURATION; the executor converts it to an absolute deadline ONCE,
    /// at first execution, and journals it (`SignalAwaited`). On the deadline with no
    /// signal the node FAILS — never a silent self-approval, which is why there is no
    /// default-payload option (spec §4).
    ///
    /// `key` (AG-8 #136) is an OPTIONAL business-level address: when set, a
    /// `SignalReceivedKey` naming this key answers the node the same way a
    /// `SignalReceived` naming the node id does — the producer targets a business
    /// entity (an order, a case) instead of a node id. `None` = node-addressed, the
    /// pre-key behavior. At most ONE `AwaitSignal` may declare a given key
    /// (single subscriber; `validate_dag` rejects a shared key at load), and a node-
    /// addressed signal still wins over a keyed one when both are folded.
    AwaitSignal {
        timeout: Option<chrono::Duration>,
        #[serde(default)]
        key: Option<String>,
        /// Who may answer this node (`#193`): `None` (and any pre-#193 graph)
        /// is OPEN — any answer is accepted, today's behavior exactly.
        /// `Some(list)` admits only principals exactly matching an entry on
        /// both id and role, plus the run's issuer (by id); a `Some(vec![])`
        /// therefore admits ONLY the issuer. Read by the executor's
        /// `answer_signal`/`answer_signal_key`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approvers: Option<Vec<Principal>>,
    },
    /// SP-6 s2: ask a human to pick one of an enumerated `options` menu — the TYPED
    /// layer over `AwaitSignal`, the way `Branch` layers a decision over an arbitrary
    /// predecessor output.
    ///
    /// Picking a [`GateOutcome::Complete`] option makes the decision this node's
    /// output — `{"decision", "actor", "note"}` — which `BranchCond::FieldEquals`
    /// matches directly, so a `HumanGate` composes with `Branch` unchanged. Picking a
    /// [`GateOutcome::Fail`] option journals `NodeFailed` and cascade-skips hard-edge
    /// dependents, exactly like any other node failure — there is no separate
    /// "rejected" status (see [`GateOutcome`]'s doc for the accepted cost of that).
    /// `timeout` has the SAME semantics as `AwaitSignal.timeout`: a DURATION the
    /// executor converts to an absolute deadline ONCE, at first execution, and on
    /// that deadline with no decision the node FAILS — never a silent default choice,
    /// for the same reason `AwaitSignal` has no default payload (spec §4). Answerable
    /// ONLY by a `GateDecided` naming one of `options`; an ordinary `SignalReceived` —
    /// the `AwaitSignal` answer — does NOT complete a gate, because it carries no menu
    /// choice to resolve against `Complete`/`Fail`.
    ///
    /// **`actor` is the authenticated decider when the answer came through
    /// `Executor::answer_gate`** (`#193`): the engine checks the principal
    /// against this node's approver list (and the run's issuer) BEFORE
    /// journaling, and records the principal's id as `actor`. A raw journal
    /// append is still free text — anyone who can reach the journal can write
    /// any `actor` — so the guarantee is scoped to the answer APIs, not to
    /// the field. It must NOT be branched on as an access control by
    /// downstream readers either way: nothing stops
    /// `BranchCond::FieldEquals("actor", "alice")`, and the `2b-quater`
    /// exhaustiveness check filters arms on `field == "decision"` only, so an
    /// actor-keyed arm validates silently. Only `decision` is a decision.
    ///
    /// `approvers` (`#193`): `None` (and any pre-#193 graph) is OPEN — any
    /// answer is accepted, today's behavior exactly. `Some(list)` admits only
    /// principals exactly matching an entry on both id and role, plus the
    /// run's issuer (by id); a `Some(vec![])` therefore admits ONLY the
    /// issuer. An empty menu's hygiene is separate — see
    /// [`Graph::validate_dag`].
    HumanGate {
        options: Vec<GateOption>,
        timeout: Option<chrono::Duration>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approvers: Option<Vec<Principal>>,
    },
}

/// The largest timeout [`Graph::validate_dag`] accepts for [`NodeKind::AwaitSignal`] OR
/// [`NodeKind::HumanGate`] (SP-6 s2 gave the bound its second consumer — both compute
/// `now + timeout` through the same shared wait path): 100 Julian years.
///
/// It exists to bound `now + timeout`, which the executor computes on the node's first
/// execution. `chrono::Duration` spans ~±292 million years, but `DateTime<Utc>` ends at
/// +262143-12-31, so a sufficiently large duration makes that addition overflow — a
/// panic, and a durable one (see the `2b-bis` block in `validate_dag`).
///
/// Why a century, specifically:
///
/// * **It cannot overflow.** A machine's wall clock reads ~2026; even a clock skewed by
///   millennia leaves ~260,000 years of headroom above `now + 100y`. The check has to be
///   pure over the graph (there is no `now` at validation time), so a fixed bound with
///   six orders of magnitude of slack is the honest form of "addable to any plausible
///   `now`", and it is stable regardless of when the graph is validated versus run.
/// * **It costs nobody a real deadline.** The longest deadline this codebase accepts in
///   anger is `i32::MAX` seconds (~68 years) — already far past any human gate, and still
///   under this bound. "Wait longer than a century" is not a deadline; it is `None`, which
///   is the never-auto-woken class and the accurate way to say "no deadline".
pub const MAX_AWAIT_SIGNAL_TIMEOUT: chrono::Duration = chrono::Duration::days(36_525);

/// One choice a [`NodeKind::HumanGate`] offers, and what picking it does to the run.
///
/// Not to be confused with [`LoopGateOption`] (SP-6 s4) — both now put a NAMED MENU in
/// front of a human, so the two are easy to reach for interchangeably, but they answer
/// to different node kinds: this one belongs to the `HumanGate` node and its
/// [`GateOutcome`] decides that NODE's outcome (and a `Fail` option fails the run);
/// `LoopGateOption` belongs to a `Loop`'s `GateSpec::Human` and its `stops` decides
/// whether the LOOP keeps iterating — asked once per iteration, not once per run.
/// The tell is which field is on the option — `outcome` here, `stops` there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GateOption {
    /// What the operator types: `torii run gate decide … --option <name>`.
    pub name: String,
    pub outcome: GateOutcome,
}

/// What choosing a [`GateOption`] does to the run.
///
/// Per-option rather than a fixed approve/reject pair, so a three-way gate
/// (`ship | hold | escalate`) needs no special case — and deliberately reusing the
/// EXISTING terminal machinery, so this slice needs no new `RunStatus`, no
/// `SchedulerStore` change and no dbd migration.
///
/// **Accepted cost:** a `Fail` option and a dead provider both surface as the SAME
/// `RunStatus::Failed` — indistinguishable BY STATUS, distinguishable only by the reason
/// text `torii run status` renders. Neither one ever appears in `torii run list-paused`
/// (both are terminal, and that command filters on `status == Paused`); the cost falls
/// on anything else that filters on status alone — a script, or the terminal allowlist
/// `count_terminal_before`/`prune_terminal` use to decide what a retention sweep may
/// delete. A distinct `Rejected` status would be more truthful but reaches both store
/// impls, the dbd CHECK constraint and torii's rendering — deferred, not overlooked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GateOutcome {
    /// The decision becomes this node's output; dependents run.
    Complete,
    /// `NodeFailed`; hard-edge dependents cascade-skip.
    Fail,
}

/// How an `Expand` node's plan is produced (SP-3 slice 4A). `Injected` = the
/// slice-3 `Planner` trait (deterministic/test); `Agent` = a journaled ReAct
/// planner agent (this slice). Slice 4B adds `Select` (goal-based selection).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub enum PlannerRef {
    Agent(crate::registry::AgentRef),
    #[default]
    Injected,
    /// Registry-driven: the executor's configured `PlannerSelector` picks a planner
    /// agent (from `area == PLANNER_AREA` candidates) for the goal (slice 4B).
    Select,
}

/// What a `Map`/`Consolidate` runs per item. A `ModelCall` child is one Pure
/// effect; an `Agent` child is a per-item ReAct sub-run (its effects nest under
/// the child path `"{node}/{i}"`), which is how the fan-out e2e drives real
/// agents through a reference chain.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MapBody {
    ModelCall { chain: String },
    Agent(crate::registry::AgentRef),
}

/// What a `Loop` runs per iteration (SP-3 s5). Leaf variants mirror `MapBody`; the
/// two graph variants drive a nested graph per iteration — `Subgraph` a static
/// author-provided graph (fresh re-run each iteration), `Expand` a planned graph
/// (plan+execute, the coordinator core).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LoopBody {
    ModelCall { chain: String },
    Agent(crate::registry::AgentRef),
    Subgraph(Box<Graph>),
    Expand { planner: PlannerRef },
}

/// A `Loop`'s stop decision (SP-3 s5, extended SP-6 s4). `Pure` = the SP-1 pure predicate
/// (no journaling); `Agent` = a gate-agent over the iteration output, then a pure
/// `stop_when` over the agent's answer (the agent turn is journaled ⇒ resume replays it);
/// `Human` = a PERSON picks from an enumerated menu, once per iteration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum GateSpec {
    Pure(LoopGate),
    Agent {
        agent: crate::registry::AgentRef,
        stop_when: LoopGate,
    },
    /// AG-8 #139: free-text reasoning gate. The gate agent drives over the iteration
    /// output exactly like [`GateSpec::Agent`], but instead of a pure `stop_when`
    /// predicate the stop verdict is a `stop_marker` substring of the agent's
    /// reasoning text: the agent writes its working (the auditable artifact,
    /// memoized under the `__gate__` path) and the loop stops iff the marker
    /// appears. Purely additive — `GateSpec::Agent` and its JSON are untouched.
    AgentReasoning {
        agent: crate::registry::AgentRef,
        stop_marker: String,
    },
    /// AG-8 #140: ask-once-per-loop. A person is asked ONCE for the whole loop (at the
    /// Loop node's own id, not a per-iteration `__gate__` path), and the free text
    /// they answer with is the stop condition the loop re-evaluates against every
    /// iteration's output — a substring read, like [`LoopGate::TextContains`], but
    /// over the current iteration's output rather than a fixed answer.
    HumanOnce {
        agent: crate::registry::AgentRef,
        /// Who may name the stop condition (`#193`): `None` (and any
        /// pre-#193 graph) is OPEN — any answer is accepted, today's behavior
        /// exactly. `Some(list)` admits only principals exactly matching an
        /// entry on both id and role, plus the run's issuer (by id); a
        /// `Some(vec![])` therefore admits ONLY the issuer. Read by the
        /// executor's `answer_loop_once`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approvers: Option<Vec<Principal>>,
    },
    /// SP-6 s4. The `AgentRef` supplies the QUESTION (its `system_prompt` and activated
    /// skills) and the SLA (its `backed_by: human { timeout }`); the `menu` supplies the
    /// DECISION and lives on the graph, not the registry, so `validate_dag` can reject a
    /// menu that cannot converge. See the `GateSpec::Human` block in
    /// [`Graph::validate_dag`].
    ///
    /// There is deliberately no `stop_when` here. Under a human backing a pure predicate
    /// would be either inert or applied to a magic option-name vocabulary, where
    /// `TextContains("halt")` against a menu emitting `"stop"` silently yields a loop that
    /// runs to `max_iters`. `LoopGateOption::stops` says the thing directly.
    Human {
        agent: crate::registry::AgentRef,
        menu: Vec<LoopGateOption>,
        /// Who may pick from this menu (`#193`): `None` (and any pre-#193
        /// graph) is OPEN — any answer is accepted, today's behavior
        /// exactly. `Some(list)` admits only principals exactly matching an
        /// entry on both id and role, plus the run's issuer (by id); a
        /// `Some(vec![])` therefore admits ONLY the issuer. Read by the
        /// executor's `answer_loop_gate`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approvers: Option<Vec<Principal>>,
    },
}

/// One choice a [`GateSpec::Human`] offers, and what picking it does to the LOOP.
///
/// Deliberately NOT [`GateOption`]/[`GateOutcome`], whose `{Complete, Fail}` cannot
/// express "continue" — the one decision this variant exists for. Reinterpreting
/// `Complete` as "stop the loop" would put two meanings in a two-variant enum depending
/// on which node read it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoopGateOption {
    /// What the operator types: `torii run gate decide … --option <name>`.
    pub name: String,
    /// `true` converges the loop; `false` runs another iteration (subject to `max_iters`).
    pub stops: bool,
}

/// A deterministic Stop condition for a [`NodeKind::Loop`], evaluated as a pure
/// function of one iteration's body output — so a resume recomputes the identical
/// decision from the memoized output, with no gate journaling (§10.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LoopGate {
    /// Stop when `output["text"]` contains this marker substring.
    TextContains(String),
    /// Stop when `output[field] == true` (strict JSON `true`).
    FieldTrue(String),
}

impl LoopGate {
    /// Whether this iteration's `output` satisfies the Stop condition.
    pub fn should_stop(&self, output: &serde_json::Value) -> bool {
        match self {
            LoopGate::TextContains(marker) => output
                .get("text")
                .and_then(|v| v.as_str())
                .is_some_and(|t| t.contains(marker.as_str())),
            LoopGate::FieldTrue(field) => output.get(field) == Some(&serde_json::Value::Bool(true)),
        }
    }
}

/// A pure predicate over a predecessor node's output, selecting a `Branch` arm
/// (mirrors `LoopGate`). Evaluated in arm order; first match wins.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum BranchCond {
    /// `output[field] == value` (strict JSON equality) — switch on a discriminant.
    FieldEquals(String, serde_json::Value),
    /// `output[field] == true` (strict JSON `true`).
    FieldTrue(String),
    /// `output["text"]` contains this substring.
    TextContains(String),
}

impl BranchCond {
    /// Whether `output` satisfies this condition.
    pub fn matches(&self, output: &serde_json::Value) -> bool {
        match self {
            BranchCond::FieldEquals(f, v) => output.get(f) == Some(v),
            BranchCond::FieldTrue(f) => output.get(f) == Some(&serde_json::Value::Bool(true)),
            BranchCond::TextContains(s) => output
                .get("text")
                .and_then(|v| v.as_str())
                .is_some_and(|t| t.contains(s.as_str())),
        }
    }
}

/// How a `Map` folds its children's success/failure into the node's own status
/// (§3.4). The per-child manifest is always produced; `aggregation` only decides
/// whether the Map node itself is `Completed` or `Failed`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Aggregation {
    /// The first child failure fails the Map (all children still recorded).
    FailFast,
    /// The Map always completes; failures live in the manifest.
    BestEffort,
    /// The Map completes iff the successful children clear the given
    /// threshold(s) — both must hold when both are set — else it fails (loud,
    /// manifest attached).
    Quorum {
        min_count: Option<usize>,
        min_fraction: Option<f64>,
    },
}

/// The strength of a dependency edge. A `Hard` edge means the dependent needs
/// its upstream to have *succeeded* (a failed/skipped upstream cascade-skips the
/// dependent); a `Soft` edge only needs the upstream to be *terminal* (completed
/// **or** failed/skipped), so a dependent still runs over whatever survived.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum EdgeKind {
    Hard,
    Soft,
}

/// A typed dependency edge: the upstream node this one depends on, and how
/// strongly (see [`EdgeKind`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Dep {
    pub on: NodeId,
    pub kind: EdgeKind,
}

impl Dep {
    /// A hard dependency on `on` — cascade-skips this node if `on` fails/skips.
    pub fn hard(on: impl Into<NodeId>) -> Self {
        Self {
            on: on.into(),
            kind: EdgeKind::Hard,
        }
    }

    /// A soft dependency on `on` — this node still runs when `on` is terminal,
    /// whatever its outcome.
    pub fn soft(on: impl Into<NodeId>) -> Self {
        Self {
            on: on.into(),
            kind: EdgeKind::Soft,
        }
    }
}

/// A single node in the execution graph, with its explicit typed dependencies.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    pub id: NodeId,
    pub kind: NodeKind,
    pub deps: Vec<Dep>,
}

/// An execution graph. Slice 1 validates that graphs are strictly linear.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Graph {
    pub nodes: Vec<Node>,
}

/// The hygiene rules EVERY enumerated human menu obeys, whatever offers it: the menu is
/// non-empty, no option name is empty, and no name repeats. `owner` names the kind of
/// thing that owns the menu (`"human_gate node"`, `"the human gate on loop node"`) and is
/// interpolated with `node` to open each message.
///
/// Shared, not copied, and that is the point. When SP-6 s4 added a second menu
/// ([`GateSpec::Human`]'s) beside s2's [`NodeKind::HumanGate`], the second block was a
/// verbatim copy of the first with the nouns changed — 45 lines whose only real difference
/// is the at-least-one predicate. This slice's own s2 review recorded the rule for exactly
/// that shape: *"s1's node was SPLIT, not copied … a second copy is a second place for
/// [defects] to come back."* Option names are author- and planner-supplied free text, so
/// any future guard on them (a length cap, whitespace-only, a leading `-` that would be
/// eaten by a CLI parser) has to reach both menus; with one copy it does so by
/// construction.
///
/// **The at-least-one rule stays with the caller**, because it is the one rule that is
/// genuinely per-kind: a `HumanGate` needs an option whose `outcome` is `Complete` (a way
/// FORWARD), a human loop gate needs one whose `stops` is true (a way to CONVERGE), and
/// the two messages explain different failures. Folding them together behind a predicate
/// argument would buy nothing and cost the explanation.
///
/// **Call this BEFORE that rule.** An empty menu satisfies neither, and "no Complete
/// option" / "no stopping option" sends the author hunting for a missing flag on options
/// that do not exist. The corollary is that a menu with two defects is reported by
/// whichever check runs first — `validate_dag` returns the first `Err` it finds, not a
/// list — and a menu with a duplicate name AND no stopping option now reports the
/// duplicate. Either way the graph is refused; nothing downstream branches on which.
///
/// The `HashSet` is used for MEMBERSHIP ONLY and is never iterated, so nothing here varies
/// with its hash order. That matters more than it looks: `feasible` wraps this text as
/// `PlanError::Structural`, the Pure `ValidatePlan` tool memoizes it, and `drive_expand`
/// journals it in a `NodeFailed`, so a per-process message is a resume
/// `DeterminismViolation` — the full argument is in block 2b-quater.
fn check_menu_option_names<'a>(
    owner: &str,
    node: &NodeId,
    names: impl IntoIterator<Item = &'a str>,
) -> Result<(), OrchestratorError> {
    let mut seen = std::collections::HashSet::new();
    for name in names {
        if name.is_empty() {
            return Err(OrchestratorError::InvalidGraph(format!(
                "{owner} {node:?} has an option with an empty name; an operator could not \
                 type it"
            )));
        }
        if !seen.insert(name) {
            // The name twice, deliberately: `{:?}` quotes and escapes it so the value is
            // unambiguous even if it is whitespace or punctuation, while the second,
            // unquoted copy is the flag an operator can paste as-is. A single `{:?}` in
            // the flag would print `--option "approve"`, which is not what they type.
            return Err(OrchestratorError::InvalidGraph(format!(
                "{owner} {node:?} has a duplicate option name {name:?}; `--option {name}` \
                 would be ambiguous"
            )));
        }
    }
    // Last, not first: an early return above means `seen` is empty only when the menu was.
    if seen.is_empty() {
        return Err(OrchestratorError::InvalidGraph(format!(
            "{owner} {node:?} declares no options; it must offer at least one option"
        )));
    }
    Ok(())
}

impl Graph {
    /// Validate that the graph is strictly linear: node ids are distinct, the
    /// first node has no dependencies, and every subsequent node depends on
    /// exactly the immediately-prior node.
    pub fn validate_linear(&self) -> Result<(), OrchestratorError> {
        let mut seen = std::collections::HashSet::new();
        for node in &self.nodes {
            if !seen.insert(&node.id) {
                return Err(OrchestratorError::InvalidGraph(format!(
                    "duplicate node id: {:?}",
                    node.id
                )));
            }
        }
        for (i, node) in self.nodes.iter().enumerate() {
            if i == 0 {
                if !node.deps.is_empty() {
                    return Err(OrchestratorError::InvalidGraph(format!(
                        "first node {:?} must have no dependencies",
                        node.id
                    )));
                }
            } else {
                let prior = &self.nodes[i - 1].id;
                if node.deps.len() != 1 || &node.deps[0].on != prior {
                    return Err(OrchestratorError::InvalidGraph(format!(
                        "node {:?} must depend on exactly the prior node {:?}",
                        node.id, prior
                    )));
                }
            }
        }
        Ok(())
    }

    /// Validate that the graph is a well-formed DAG: node ids are distinct,
    /// every `Dep.on` references a declared node, and the combined hard+soft
    /// dependency graph is acyclic (a topological order exists). A linear line
    /// is the trivial DAG that [`validate_linear`](Self::validate_linear) also
    /// accepts.
    pub fn validate_dag(&self) -> Result<(), OrchestratorError> {
        self.validate_dag_into(&mut std::collections::HashSet::new())
    }

    /// [`Self::validate_dag`]'s body, with the AwaitSignal signal-key set (AG-8
    /// #136) threaded through the nested-graph recursion so a business-level key
    /// resolves to one subscriber per RUN, not per nesting level.
    fn validate_dag_into(
        &self,
        signal_keys: &mut std::collections::HashSet<String>,
    ) -> Result<(), OrchestratorError> {
        use std::collections::{HashMap, HashSet};

        // 1. Distinct node ids.
        let mut ids: HashSet<&NodeId> = HashSet::new();
        for node in &self.nodes {
            if !ids.insert(&node.id) {
                return Err(OrchestratorError::InvalidGraph(format!(
                    "duplicate node id: {:?}",
                    node.id
                )));
            }
        }

        // 1b. SP-6 s1 (whole-slice review): `/` is the executor's node-PATH separator, and
        // it belongs to the executor, not to the author. Every nested construct namespaces
        // its inner nodes by `format!("{prefix}/{id}")` (`executor::subgraph::namespace_graph`),
        // and the runtime paths `{map}/{i}`, `{loop}/{i}`, `{expand}/__plan__` are built the
        // same way — so an author-supplied id containing `/` is an ALIAS for some nested
        // node's generated id.
        //
        // The reviewer's graph: `Subgraph("sg"){gate}`, whose inner node namespaces to
        // `"sg/gate"`, declared beside a top-level node literally named `sg/gate`. It
        // validated, and one `SignalReceived{node:"sg/gate"}` completed BOTH — a HITL
        // decision meant for one human gate silently answering another. The two ids are
        // distinct at THIS level (block 1 sees `sg` and `sg/gate`), so nothing here could
        // catch it after the fact; the collision only exists once nesting has flattened the
        // namespaces, by which point the fold is keyed and the damage is done.
        //
        // Rejecting the separator outright, rather than detecting post-namespacing
        // collisions, is the less disruptive of the two options the review offered: it is a
        // pure syntactic rule needing no cross-level analysis, it holds for runtime-produced
        // plans too (`plan::feasible` validates through this same function, so an untrusted
        // planner cannot emit an aliasing id either), and it costs nothing — no graph in
        // this workspace uses `/` in an author-supplied id, and `-`, `_`, `.` and `:` are
        // all still available. This checks only what the AUTHOR wrote: the executor's own
        // generated paths are namespaced AFTER validation and are never revalidated.
        for node in &self.nodes {
            if node.id.0.contains('/') {
                return Err(OrchestratorError::InvalidGraph(format!(
                    "node id {:?} contains '/', which the executor reserves as the node-path \
                     separator for nested nodes (it would alias a namespaced node's id)",
                    node.id
                )));
            }
            for dep in &node.deps {
                if dep.on.0.contains('/') {
                    return Err(OrchestratorError::InvalidGraph(format!(
                        "node {:?} depends on {:?}, which contains the reserved '/' \
                         node-path separator",
                        node.id, dep.on
                    )));
                }
            }
        }

        // 1c. SP-6 s4 (whole-slice review): the executor's own reserved path SEGMENTS,
        // banned for the same reason 1b bans the separator and closing the vector 1b does
        // NOT reach.
        //
        // 1b makes `"lp/0/__gate__"` unauthorable in one piece, and until this block that
        // was mistaken for the whole rule. A `Loop`'s `Subgraph` body is namespaced under
        // `"{loop}/{i}"` (`executor::subgraph::namespace_graph`), so an inner node the
        // author simply named `__gate__` lands on exactly the path that `Loop`'s own gate
        // uses — no separator required. Both ids are legal at their own level, and the
        // collision exists only once nesting has flattened them.
        //
        // What it produced depended on the colliding node's KIND, and the quiet case was
        // the bad one. A WAITING inner kind writes the shared `deadlines` map, so
        // `run_human_loop_gate` takes its loud missing-menu refusal. A kind that COMPLETES
        // (`ModelCall`/`Agent`) writes nothing there: the gate sees no recorded wait, asks
        // normally, and publishes `LoopGateAwaited` at an id that already carries
        // `NodeCompleted` — so `torii`'s `signal_states` folds the node terminal,
        // `run list-paused` omits it and `run gate decide` refuses it as already
        // completed. The run pauses on a question no operator surface can show or answer;
        // with the supported indefinite SLA (`backed_by: human { timeout: None }`) it
        // waits there forever, and with a finite one the whole `Loop` dies at the deadline
        // taking every earlier iteration's spend with it.
        //
        // Equality on the WHOLE id, never `contains`: `my__gate__` namespaces to a path
        // the executor never generates, and a substring rule would refuse a legal graph.
        //
        // `__plan__` and `__select__` are refused by the same rule as uniformity and
        // defence in depth, NOT because either is reachable the way `__gate__` is: both
        // sit under an `Expand`, which has no static body an author can put a node in.
        // Checked here rather than only in `plan::feasible` because this function is what
        // BOTH intakes run — `Executor::start`/`run` for an authored graph, and `feasible`
        // for a planner's — so one rule covers an author and an untrusted planner at every
        // depth `validate_dag` recurses into.
        const RESERVED_SEGMENTS: [&str; 3] = [
            crate::plan::RESERVED_PLAN_ID,
            crate::plan::RESERVED_GATE_ID,
            crate::planner::RESERVED_SELECT_ID,
        ];
        for node in &self.nodes {
            if RESERVED_SEGMENTS.contains(&node.id.0.as_str()) {
                return Err(OrchestratorError::InvalidGraph(format!(
                    "node id {:?} is a path segment the executor reserves for its own \
                     synthesized nodes (a Loop's gate at \"{{loop}}/{{i}}/__gate__\", a \
                     planner sub-run at \"{{expand}}/__plan__\", a selector's spend at \
                     \"{{expand}}/__select__\"); nested under a Loop body it would collide \
                     with one of them once the path is namespaced",
                    node.id
                )));
            }
            for dep in &node.deps {
                if RESERVED_SEGMENTS.contains(&dep.on.0.as_str()) {
                    return Err(OrchestratorError::InvalidGraph(format!(
                        "node {:?} depends on {:?}, which is a path segment the executor \
                         reserves for its own synthesized nodes",
                        node.id, dep.on
                    )));
                }
            }
        }

        // 2. Every dependency references a declared node.
        for node in &self.nodes {
            for dep in &node.deps {
                if !ids.contains(&dep.on) {
                    return Err(OrchestratorError::InvalidGraph(format!(
                        "node {:?} depends on undeclared node {:?}",
                        node.id, dep.on
                    )));
                }
            }
        }

        // 2b. Per-node-kind sanity: a `Loop` needs at least one iteration — a
        // `max_iters == 0` Loop would complete degenerately with a null output, a
        // quiet degenerate path. Reject it loudly up front.
        for node in &self.nodes {
            if let NodeKind::Loop { max_iters: 0, .. } = &node.kind {
                return Err(OrchestratorError::InvalidGraph(format!(
                    "loop node {:?} has max_iters == 0 (must be >= 1)",
                    node.id
                )));
            }
        }

        // 2b-quart. AG-8 #143: a Loop budget needs its reserve (a reserve with no
        // budget defines the backstop threshold against nothing) and the reserve
        // must be smaller than the budget (a reserve ≥ budget trips the backstop
        // before iteration 0 — the same degenerate shape as `max_iters == 0`).
        for node in &self.nodes {
            let NodeKind::Loop {
                budget_micro_usd,
                synthesis_reserve_micro_usd,
                ..
            } = &node.kind
            else {
                continue;
            };
            match (budget_micro_usd, synthesis_reserve_micro_usd) {
                (Some(0), _) => {
                    return Err(OrchestratorError::InvalidGraph(format!(
                        "loop node {:?} has a zero budget (must be >= 1)",
                        node.id
                    )));
                }
                (None, Some(_)) => {
                    return Err(OrchestratorError::InvalidGraph(format!(
                        "loop node {:?} has a synthesis reserve but no budget to reserve against",
                        node.id
                    )));
                }
                (Some(budget), Some(reserve)) if reserve >= budget => {
                    return Err(OrchestratorError::InvalidGraph(format!(
                        "loop node {:?} has a synthesis reserve ({reserve} micro-USD) at or \
                         above its budget ({budget} micro-USD), so the backstop would trip \
                         before iteration 0",
                        node.id
                    )));
                }
                _ => {}
            }
        }

        // 2b-bis. SP-6 s1: an `AwaitSignal`'s timeout is a DURATION, and
        // `chrono::Duration` happily represents zero and negatives (they even
        // round-trip through serde). `now + (-1h)` is a deadline already in the past,
        // so such a node would journal its deadline and immediately report a TIMEOUT —
        // a confusing failure for what is really a malformed graph. Same argument as
        // `max_iters == 0` above: reject the degenerate node loudly up front. `None`
        // (wait indefinitely) is the legitimate way to express "no deadline".
        //
        // The far end is worse than confusing. `chrono::Duration` runs to ~292 million
        // years but `DateTime<Utc>` stops at year 262143, so a large-enough timeout makes
        // the executor's `now + timeout` **panic**, and a panic here is durable: driven
        // through `Scheduler::submit` the store row is enqueued BEFORE the drive, so every
        // later `tick()` reclaims that row's stale lease and panics again — a poison pill
        // that takes the worker process down. Both callers hand this function
        // caller-controlled bytes (`torii run submit <graph.json>`, and an untrusted
        // `Expand` planner's plan via `plan::feasible`), so it is refused here, before
        // anything durable exists.
        // AG-8 #136: business-level signal keys are single-subscriber — a key
        // collected here twice is two nodes on one business address, which a
        // keyed signal could not route unambiguously. The SET is the one
        // validate_dag allocated and the nested recursion shares.
        for node in &self.nodes {
            let NodeKind::AwaitSignal { timeout, key, .. } = &node.kind else {
                continue;
            };
            if let Some(timeout) = timeout {
                if *timeout <= chrono::Duration::zero() {
                    return Err(OrchestratorError::InvalidGraph(format!(
                        "await_signal node {:?} has a non-positive timeout ({timeout}); \
                         use `None` to wait indefinitely",
                        node.id
                    )));
                }
                if *timeout > MAX_AWAIT_SIGNAL_TIMEOUT {
                    return Err(OrchestratorError::InvalidGraph(format!(
                        "await_signal node {:?} has a timeout ({timeout}) beyond the \
                         {MAX_AWAIT_SIGNAL_TIMEOUT} maximum; use `None` to wait indefinitely",
                        node.id
                    )));
                }
            }
            if let Some(key) = key {
                if key.is_empty() {
                    return Err(OrchestratorError::InvalidGraph(format!(
                        "await_signal node {:?} has an empty signal key; \
                         omit `key` to wait for a node-addressed signal",
                        node.id
                    )));
                }
                if !signal_keys.insert(key.clone()) {
                    return Err(OrchestratorError::InvalidGraph(format!(
                        "await_signal key {key:?} is declared by more than one node; \
                         a business-level signal key has exactly one subscriber",
                    )));
                }
            }
        }

        // 2b-ter. SP-6 s2: a `HumanGate`'s menu must be usable, and must offer a way
        // FORWARD. Same principle as `max_iters == 0` and the non-positive timeout
        // above: reject the degenerate node loudly here rather than let it produce a
        // baffling runtime state. A gate whose every option Fails is a guaranteed dead
        // end however the human answers — which is a malformed graph, not a policy.
        //
        // The timeout bounds are s1's, applied to this kind too: a `HumanGate` computes
        // `now + timeout` through the SAME shared wait path `AwaitSignal` does (Task 3
        // extracts it), so it is bound by the SAME two-layer defence against that
        // arithmetic leaving the representable `DateTime<Utc>` range (`chrono::Duration`
        // reaches ~292 million years; `DateTime<Utc>` stops at year 262143) — see
        // `signal.rs`'s `run_await_signal` step 2 for the full argument. This check is
        // layer 1: it refuses the graph up front, so a submit never enqueues a run whose
        // gate carries an unrepresentable deadline. Layer 2 lives where the addition
        // actually happens — `checked_add_signed`, not `+`. Layer 2 is NOT there because
        // validation might have been skipped: `run_inner` and `start_inner` both call
        // `validate_dag` before any node runs. It is there because validation and the
        // arithmetic are separate code, and a node kind must not panic on its own however
        // it was reached — a panic unwinds through `Scheduler::tick`, which has already
        // claimed a batch and taken its leases, so it takes the worker down and abandons
        // every other run in that batch. Defence in depth is cheap; a poisoned worker is
        // not.
        for node in &self.nodes {
            let NodeKind::HumanGate {
                options, timeout, ..
            } = &node.kind
            else {
                continue;
            };
            // Empty / empty-name / duplicate — the rules every enumerated menu obeys,
            // shared with the human LOOP gate below (2b-ter-bis). Before the
            // `Complete`-option rule, so an empty menu is reported as an empty menu.
            check_menu_option_names(
                "human_gate node",
                &node.id,
                options.iter().map(|o| o.name.as_str()),
            )?;
            if !options.iter().any(|o| o.outcome == GateOutcome::Complete) {
                return Err(OrchestratorError::InvalidGraph(format!(
                    "human_gate node {:?} has no Complete option, so the run can never \
                     proceed past it however the human answers; at least one Complete \
                     option is required",
                    node.id
                )));
            }
            if let Some(t) = timeout {
                if *t <= chrono::Duration::zero() {
                    return Err(OrchestratorError::InvalidGraph(format!(
                        "human_gate node {:?} has a non-positive timeout ({t}); \
                         use `None` to wait indefinitely",
                        node.id
                    )));
                }
                if *t > MAX_AWAIT_SIGNAL_TIMEOUT {
                    return Err(OrchestratorError::InvalidGraph(format!(
                        "human_gate node {:?} has a timeout ({t}) beyond the \
                         {MAX_AWAIT_SIGNAL_TIMEOUT} maximum; use `None` to wait indefinitely",
                        node.id
                    )));
                }
            }
        }

        // 2b-ter-bis. SP-6 s4: a `GateSpec::Human`'s menu must be usable, and must offer
        // a way to STOP. Same principle as `max_iters == 0` and 2b-ter above: reject the
        // degenerate node loudly here rather than let it produce a baffling runtime state.
        //
        // The stopping-option rule is the sharper of the two. A menu with no `stops: true`
        // option is a loop that provably cannot converge however the human answers — it
        // runs to `max_iters` and reports a non-converged result, having asked a person
        // `max_iters` times to no purpose. That is a malformed graph, and catching it is
        // the entire reason s4 puts the menu on the GRAPH rather than on the
        // `AgentDefinition`: a registry menu is invisible here, exactly as s3's §5.5
        // records for the human backing itself.
        //
        // The converse is NOT checked. A menu whose every option stops is degenerate
        // ("approve once, then stop") but legitimate, and rejecting it would be policy
        // rather than structure. Contrast 2b-ter, which DOES require a `Complete` option:
        // there, every-option-Fails is a guaranteed dead end; here, every-option-stops
        // still completes the loop normally.
        //
        // Like 2b/2b-bis/2b-ter, this block walks `self.nodes` at ONE level and does not
        // itself recurse. Every nesting level is covered because block 2c's (`Subgraph`
        // node, `Loop`'s `Subgraph` body) and block 2d's (`Branch` arms, `default`)
        // recursive `validate_dag()` calls run this block again down there — the same
        // wording 2b-quater uses, and worth repeating because 2c alone does NOT reach a
        // `Branch`. All four sites are pinned by
        // `validate_dag_recurses_into_a_nested_bad_human_loop_gate`.
        //
        // No timeout bounds are checked here — unlike 2b-ter — because a `GateSpec::Human`
        // carries no timeout. Its SLA is the ROLE's `backed_by: human { timeout }`, a
        // registry fact this function cannot see at all (`validate_dag` is pure over the
        // graph and takes no `Registry`).
        //
        // That does NOT mean the deadline arrives here pre-bounded, and the next reader
        // must not assume it does. The registry's layer-1 bound is `Registry::validate`,
        // which applies the SAME `MAX_AWAIT_SIGNAL_TIMEOUT` this block's siblings use. It
        // deliberately does NOT live in the frontmatter parser: `parse_fm_duration` is
        // purely syntactic (it bounds only against `chrono::TimeDelta`'s ~292-million-year
        // range, via its `try_*` constructors — far past the year-262143 `DateTime<Utc>`
        // ceiling 2b-bis/2b-ter argue about), and an `AgentDefinition` can arrive as a
        // jsonb row from Postgres without passing through that parser at all, so
        // `Registry::validate` is the one place that catches BOTH sources. Duplicating the
        // bound into the parser would just let the two copies drift.
        //
        // Layer 2 is unchanged and still required: the shared wait path computes the
        // deadline with `checked_add_signed`, not `+`, so a role that reached the executor
        // unvalidated fails its node instead of panicking a worker. Whichever task reuses
        // that path for this gate inherits layer 2 by construction — and must not "simplify"
        // it away on the strength of a validation that runs in different code.
        for node in &self.nodes {
            let NodeKind::Loop {
                gate: GateSpec::Human { menu, .. },
                ..
            } = &node.kind
            else {
                continue;
            };
            // The same three menu rules 2b-ter applies, from the same function — the
            // nouns differ, the rules do not. Before the stopping-option rule, so an
            // empty menu is reported as an empty menu rather than as one that cannot
            // converge.
            check_menu_option_names(
                "the human gate on loop node",
                &node.id,
                menu.iter().map(|o| o.name.as_str()),
            )?;
            if !menu.iter().any(|o| o.stops) {
                return Err(OrchestratorError::InvalidGraph(format!(
                    "loop node {:?} has a human gate with no stopping option, so the loop \
                     can never converge however the human answers — it would run to \
                     max_iters and ask a person that many times to no purpose; at least \
                     one option with `stops: true` is required",
                    node.id
                )));
            }
        }

        // 2b-ter-ter. AG-8 #139: an `AgentReasoning` marker must be non-empty. An
        // empty string is a substring of EVERY text, so the loop would stop on
        // iteration 0 whatever the reasoning said — silently. Same degenerate-node
        // principle as `max_iters == 0` above: reject loudly up front.
        for node in &self.nodes {
            let NodeKind::Loop {
                gate: GateSpec::AgentReasoning { stop_marker, .. },
                ..
            } = &node.kind
            else {
                continue;
            };
            if stop_marker.is_empty() {
                return Err(OrchestratorError::InvalidGraph(format!(
                    "loop node {:?} has an empty reasoning stop marker, which appears in \
                     every text, so the loop would stop on iteration 0 regardless of the \
                     reasoning; name the marker the agent writes to converge",
                    node.id
                )));
            }
        }

        // 2b-quater. SP-6 s2: CONDITIONAL exhaustiveness. Only when the author has
        // already coupled a `Branch` to a `HumanGate` do we require the arms to cover
        // every `Complete` option, and forbid an arm naming an option that was never
        // declared.
        //
        // Conditional, not mandatory, and that is the whole design. `validate_dag` is
        // deliberately syntactic — the `/` node-id ban was chosen over post-namespacing
        // collision detection precisely to avoid cross-node analysis — so an
        // unconditional rule would break that stance. And requiring a `Branch` on every
        // gate would put ceremony on approve-or-stop, which is the common shape.
        //
        // `Fail` options are exempt: a failing option never produces an output for a
        // `Branch` to switch on, so demanding an arm for one would be asking the author
        // to handle a value that cannot exist.
        //
        // This block, like 2b/2b-bis/2b-ter, only walks `self.nodes` at ONE level — it
        // does not itself recurse. A `Branch` and the `HumanGate` it switches on must
        // both be visible in the SAME `self.nodes` slice for this rule to fire: `on` is
        // a bare `NodeId`, not a path, so a gate nested one level down (inside a
        // `Subgraph`/`Loop` body) is invisible to a `Branch` at the outer level, and vice
        // versa — nothing in this codebase lets a `Branch` name a node outside its own
        // graph anyway (block 2's "undeclared node" check would already reject that
        // dependency). So a `Branch` and its `HumanGate` split across a nesting boundary
        // is not a hole this rule silently misses: it is a shape the rest of `validate_dag`
        // already forbids before this block would ever get the chance. Where both DO sit
        // together at some depth, block 2c's/2d's recursive `validate_dag()` calls run
        // this block again at that level, so the rule still fires wherever the pairing
        // exists.
        let gates: std::collections::HashMap<&NodeId, &Vec<GateOption>> = self
            .nodes
            .iter()
            .filter_map(|n| match &n.kind {
                NodeKind::HumanGate { options, .. } => Some((&n.id, options)),
                _ => None,
            })
            .collect();
        for node in &self.nodes {
            let NodeKind::Branch { on, arms, .. } = &node.kind else {
                continue;
            };
            let Some(options) = gates.get(on) else {
                continue;
            };
            // The arms in DECLARATION order, kept alongside the set. Both are needed and
            // they are not interchangeable: the set answers membership, the vector decides
            // what the message SAYS. Reporting off a `HashSet` walk — which this block did
            // — made the arm named vary between processes on identical input, and the same
            // applies to the `options` recital below. That is not cosmetic: `feasible`
            // wraps this text as `PlanError::Structural`, `ValidatePlan` (a **Pure** tool)
            // returns it as its memoized output, and `drive_expand` journals it in a
            // `NodeFailed` — so a per-process ordering is a resume `DeterminismViolation`.
            // `feasible` itself sorts its errors for exactly this reason, and its sort key
            // is `format!("{a:?}")` OVER THESE STRINGS, so a varying message also reorders
            // the vector around it. Block 2b-ter already keeps its `HashSet` for
            // membership only (`seen`); this is the same discipline.
            let armed_in_order: Vec<&str> = arms
                .iter()
                .filter_map(|(cond, _)| match cond {
                    BranchCond::FieldEquals(field, value) if field == "decision" => value.as_str(),
                    _ => None,
                })
                .collect();
            let armed: HashSet<&str> = armed_in_order.iter().copied().collect();
            for o in options
                .iter()
                .filter(|o| o.outcome == GateOutcome::Complete)
            {
                if !armed.contains(o.name.as_str()) {
                    return Err(OrchestratorError::InvalidGraph(format!(
                        "branch node {:?} switches on human_gate {:?} but has no arm for \
                         its Complete option {:?}; add an arm or the decision falls to \
                         `default` unnoticed",
                        node.id, on, o.name
                    )));
                }
            }
            let declared: HashSet<&str> = options.iter().map(|o| o.name.as_str()).collect();
            for a in &armed_in_order {
                if !declared.contains(a) {
                    return Err(OrchestratorError::InvalidGraph(format!(
                        "branch node {:?} has an arm for {:?}, which human_gate {:?} does \
                         not declare; its options are: {}",
                        node.id,
                        a,
                        on,
                        options
                            .iter()
                            .map(|o| o.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )));
                }
            }
        }

        // 2c. A `Subgraph`'s nested graph must itself be a valid DAG (recursive).
        // A `Loop` with a `Subgraph` body has a static nested graph too — recurse
        // into it (a `LoopBody::Expand` has no static graph, so no recursion).
        for node in &self.nodes {
            if let NodeKind::Subgraph { graph } = &node.kind {
                graph.validate_dag_into(signal_keys)?;
            }
            if let NodeKind::Loop {
                body: LoopBody::Subgraph(graph),
                ..
            } = &node.kind
            {
                graph.validate_dag_into(signal_keys)?;
            }
        }

        // 2d. A `Branch`'s `on` must be a Hard dep of the branch (so it runs first
        // and a failed `on` cascade-skips the branch). This also enforces the
        // "declared" invariant: a Hard dep on an undeclared node is already rejected
        // by the general dependency check (block 2 above), so no separate
        // `ids.contains(on)` clause is needed. Each arm's and the default's nested
        // graph must itself be a valid DAG (recursive).
        for node in &self.nodes {
            if let NodeKind::Branch { on, arms, default } = &node.kind {
                if !node
                    .deps
                    .iter()
                    .any(|d| &d.on == on && matches!(d.kind, EdgeKind::Hard))
                {
                    return Err(OrchestratorError::InvalidGraph(format!(
                        "branch {:?} must Hard-depend on its `on` node {:?}",
                        node.id, on
                    )));
                }
                for (_, g) in arms {
                    g.validate_dag_into(signal_keys)?;
                }
                default.validate_dag_into(signal_keys)?;
            }
        }

        // 3. Acyclic — Kahn's algorithm. `in_degree` counts each node's deps
        // (edges point dep.on → node); repeatedly retire zero-in-degree nodes.
        // If any remain, a cycle exists (no topological order).
        let mut in_degree: HashMap<&NodeId, usize> =
            self.nodes.iter().map(|n| (&n.id, n.deps.len())).collect();
        let mut dependents: HashMap<&NodeId, Vec<&NodeId>> = HashMap::new();
        for node in &self.nodes {
            for dep in &node.deps {
                dependents.entry(&dep.on).or_default().push(&node.id);
            }
        }

        let mut ready: Vec<&NodeId> = in_degree
            .iter()
            .filter(|(_, d)| **d == 0)
            .map(|(id, _)| *id)
            .collect();
        let mut retired = 0usize;
        while let Some(id) = ready.pop() {
            retired += 1;
            if let Some(downstream) = dependents.get(id) {
                for dep_node in downstream {
                    let d = in_degree.get_mut(*dep_node).expect("declared node");
                    *d -= 1;
                    if *d == 0 {
                        ready.push(dep_node);
                    }
                }
            }
        }
        if retired != self.nodes.len() {
            return Err(OrchestratorError::InvalidGraph(
                "dependency cycle: no topological order exists".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **SP-6 s1 whole-slice review, Minor.** `/` is the executor's node-path separator,
    /// so an author-supplied id containing one aliases a nested node's generated id.
    ///
    /// The reviewer's graph: `Subgraph("sg"){gate}` — whose inner node is namespaced to
    /// `"sg/gate"` — beside a TOP-LEVEL node literally named `sg/gate`. It passed
    /// `validate_dag`, and one `SignalReceived{node:"sg/gate"}` completed BOTH: a HITL
    /// decision meant for one human gate silently answered another.
    ///
    /// Rejected at every level `validate_dag` recurses into, because the alias is created
    /// by nesting and the offender can sit at any depth.
    #[test]
    fn validate_dag_rejects_a_path_separator_in_an_author_supplied_node_id() {
        let offender = || Graph {
            nodes: vec![node("sg/gate", vec![])],
        };
        let assert_rejects = |g: &Graph, what: &str| match g.validate_dag() {
            Err(OrchestratorError::InvalidGraph(m)) => assert!(
                m.contains("sg/gate") && m.contains('/'),
                "{what}: rejected, but not for the id: {m}"
            ),
            other => panic!("{what}: expected InvalidGraph, got {other:?}"),
        };

        assert_rejects(&offender(), "top level");
        assert_rejects(
            &Graph {
                nodes: vec![Node {
                    id: NodeId("s".into()),
                    kind: NodeKind::Subgraph {
                        graph: Box::new(offender()),
                    },
                    deps: vec![],
                }],
            },
            "nested in a Subgraph",
        );
        assert_rejects(
            &Graph {
                nodes: vec![Node {
                    id: NodeId("L".into()),
                    kind: NodeKind::Loop {
                        body: LoopBody::Subgraph(Box::new(offender())),
                        input: serde_json::json!({}),
                        gate: GateSpec::Pure(LoopGate::TextContains("x".into())),
                        max_iters: 3,
                        budget_micro_usd: None,
                        synthesis_reserve_micro_usd: None,
                    },
                    deps: vec![],
                }],
            },
            "nested in a Loop body",
        );
        assert_rejects(
            &Graph {
                nodes: vec![
                    node("on", vec![]),
                    Node {
                        id: NodeId("b".into()),
                        kind: NodeKind::Branch {
                            on: NodeId("on".into()),
                            arms: vec![(BranchCond::FieldTrue("go".into()), offender())],
                            default: Graph { nodes: vec![] },
                        },
                        deps: vec![Dep::hard("on")],
                    },
                ],
            },
            "nested in a Branch arm",
        );

        // A dep may not reach INTO a nested namespace either. Such a graph is refused
        // either way — block 2 would call the id undeclared — so the assertion is on the
        // MESSAGE: an author who wrote `Dep::hard("sg/gate")` meant the subgraph's inner
        // node, and "undeclared node" sends them looking for a typo instead of telling them
        // the separator is reserved and cross-level edges do not exist.
        match (Graph {
            nodes: vec![node("a", vec![]), node("b", vec![Dep::hard("sg/gate")])],
        })
        .validate_dag()
        {
            Err(OrchestratorError::InvalidGraph(m)) => assert!(
                m.contains("sg/gate") && m.contains("separator"),
                "a dep into a namespace is refused for the SEPARATOR, not as a typo: {m}"
            ),
            other => panic!("expected InvalidGraph, got {other:?}"),
        }
    }

    /// The other half: ordinary ids — including the punctuation authors actually use —
    /// keep validating, so the rejection cannot have been written as a blanket refusal.
    #[test]
    fn validate_dag_accepts_ordinary_author_supplied_node_ids() {
        for id in [
            "gate",
            "n1",
            "review-legal",
            "review_legal",
            "gate.2",
            "gate:2",
            "gate-c3a9f0e4-1b2d-4c5e-8a7b-9d0e1f2a3b4c",
        ] {
            let g = Graph {
                nodes: vec![node(id, vec![])],
            };
            assert!(g.validate_dag().is_ok(), "{id:?} must still validate");
        }
    }

    /// **SP-6 s4 whole-slice review, Important.** The sibling of the `/` ban above, and
    /// the vector it does NOT cover: a bare `__gate__` SEGMENT.
    ///
    /// s1's rule bans the separator, which makes `"lp/0/__gate__"` unauthorable in one
    /// piece — but a `Loop`'s `Subgraph` body is namespaced under `"{loop}/{i}"`, so an
    /// inner node the author simply named `__gate__` lands on exactly the path the Loop's
    /// own gate uses. Both ids are legal at their own level, and the collision only
    /// exists once nesting has flattened them, so nothing downstream can catch it.
    ///
    /// The consequence measured by review was the WORST available one, and it depended on
    /// the colliding node's kind. A WAITING inner kind writes into the shared `deadlines`
    /// map, so the gate arm takes its loud missing-menu refusal. A kind that COMPLETES
    /// (`ModelCall`/`Agent`) writes nothing there: the gate arm sees no recorded wait,
    /// asks normally, and publishes `LoopGateAwaited` at an id that already carries
    /// `NodeCompleted` — whereupon `torii`'s `signal_states` folds the node as terminal,
    /// `run list-paused` omits it, and `run gate decide` refuses it as already completed.
    /// With `backed_by: human { timeout: None }` the run then waits forever on a question
    /// no operator surface can show or answer.
    ///
    /// So it is refused HERE, where the id is authored, rather than at the arm that
    /// discovers it — the same reasoning the `/` ban used: a pure syntactic rule needing
    /// no cross-level analysis, holding for planner-produced graphs too (`plan::feasible`
    /// validates through this function), and costing nothing, since no graph in this
    /// workspace uses a reserved segment as an author-supplied id.
    #[test]
    fn validate_dag_rejects_a_reserved_gate_segment_in_an_author_supplied_node_id() {
        let offender = || Graph {
            nodes: vec![node(crate::plan::RESERVED_GATE_ID, vec![])],
        };
        let assert_rejects = |g: &Graph, what: &str| match g.validate_dag() {
            Err(OrchestratorError::InvalidGraph(m)) => assert!(
                m.contains("__gate__") && m.contains("reserve"),
                "{what}: rejected, but not for the reserved segment: {m}"
            ),
            other => panic!("{what}: expected InvalidGraph, got {other:?}"),
        };

        assert_rejects(&offender(), "top level");
        assert_rejects(
            &Graph {
                nodes: vec![Node {
                    id: NodeId("s".into()),
                    kind: NodeKind::Subgraph {
                        graph: Box::new(offender()),
                    },
                    deps: vec![],
                }],
            },
            "nested in a Subgraph",
        );
        // The live vector: this is the nesting that actually produces the collision.
        assert_rejects(
            &Graph {
                nodes: vec![Node {
                    id: NodeId("L".into()),
                    kind: NodeKind::Loop {
                        body: LoopBody::Subgraph(Box::new(offender())),
                        input: serde_json::json!({}),
                        gate: GateSpec::Pure(LoopGate::TextContains("x".into())),
                        max_iters: 3,
                        budget_micro_usd: None,
                        synthesis_reserve_micro_usd: None,
                    },
                    deps: vec![],
                }],
            },
            "nested in a Loop body",
        );
        assert_rejects(
            &Graph {
                nodes: vec![
                    node("on", vec![]),
                    Node {
                        id: NodeId("b".into()),
                        kind: NodeKind::Branch {
                            on: NodeId("on".into()),
                            arms: vec![(BranchCond::FieldTrue("go".into()), offender())],
                            default: Graph { nodes: vec![] },
                        },
                        deps: vec![Dep::hard("on")],
                    },
                ],
            },
            "nested in a Branch arm",
        );

        // The two SIBLING reserved segments are refused by the same rule. Neither is
        // reachable as a collision the way `__gate__` is — `"{expand}/__plan__"` and
        // `"{expand}/__select__"` sit under an `Expand`, which has no static body for an
        // author to put a node in — so this half is defence in depth and uniformity, not
        // a fix. Stated that way rather than claimed as a live vector.
        for reserved in [
            crate::plan::RESERVED_PLAN_ID,
            crate::planner::RESERVED_SELECT_ID,
        ] {
            assert_rejects(
                &Graph {
                    nodes: vec![node(reserved, vec![])],
                },
                reserved,
            );
        }

        // And a DEP naming one, for the same reason the separator ban checks deps: the
        // author meant some node, and "undeclared node" would send them hunting a typo.
        match (Graph {
            nodes: vec![
                node("a", vec![]),
                node("b", vec![Dep::hard(crate::plan::RESERVED_GATE_ID)]),
            ],
        })
        .validate_dag()
        {
            Err(OrchestratorError::InvalidGraph(m)) => assert!(
                m.contains("__gate__") && m.contains("reserve"),
                "a dep on a reserved segment is refused as reserved, not as a typo: {m}"
            ),
            other => panic!("expected InvalidGraph, got {other:?}"),
        }
    }

    /// The other half, mirroring the separator ban's: an id that merely CONTAINS a
    /// reserved segment as a substring is not the reserved segment, and must still
    /// validate. The rule is equality on the whole id, not a `contains` — an author's
    /// `__gate__like` or `my__gate__` namespaces to a path the executor never generates.
    #[test]
    fn validate_dag_accepts_ids_that_merely_resemble_a_reserved_segment() {
        for id in ["__gate__like", "my__gate__", "gate", "_gate_", "__plan__2"] {
            let g = Graph {
                nodes: vec![node(id, vec![])],
            };
            assert!(g.validate_dag().is_ok(), "{id:?} must still validate");
        }
    }

    #[test]
    fn validate_dag_rejects_a_zero_iteration_loop() {
        let graph = Graph {
            nodes: vec![Node {
                id: NodeId("L".into()),
                kind: NodeKind::Loop {
                    body: LoopBody::ModelCall { chain: "c".into() },
                    input: serde_json::json!({}),
                    gate: GateSpec::Pure(LoopGate::TextContains("x".into())),
                    max_iters: 0,
                    budget_micro_usd: None,
                    synthesis_reserve_micro_usd: None,
                },
                deps: vec![],
            }],
        };
        assert!(matches!(
            graph.validate_dag(),
            Err(OrchestratorError::InvalidGraph(_))
        ));
    }

    /// SP-6 s1: `chrono::Duration` permits negatives and zero, and both round-trip
    /// through serde perfectly — so a malformed graph reaches the executor, journals a
    /// deadline that is already in the past (or exactly `now`), and reports a TIMEOUT.
    /// That is a confusing failure for what is really an authoring mistake, so it is
    /// rejected loudly up front, exactly as `max_iters == 0` is.
    #[test]
    fn validate_dag_rejects_an_empty_await_signal_key() {
        let graph = Graph {
            nodes: vec![Node {
                id: NodeId("gate".into()),
                kind: NodeKind::AwaitSignal {
                    timeout: None,
                    key: Some("".into()),
                    approvers: None,
                },
                deps: vec![],
            }],
        };
        let err = graph
            .validate_dag()
            .expect_err("an empty key would be a meaningless business-level signal");
        assert!(
            matches!(err, OrchestratorError::InvalidGraph(_)),
            "expected InvalidGraph, got {err:?}"
        );
    }

    #[test]
    fn validate_dag_rejects_two_await_signal_nodes_sharing_a_key() {
        // Single subscriber per key: an ambiguous key is a malformed graph, not a
        // runtime surprise.
        let mk = |id: &str| Node {
            id: NodeId(id.into()),
            kind: NodeKind::AwaitSignal {
                timeout: None,
                key: Some("order-42".into()),
                approvers: None,
            },
            deps: vec![],
        };
        let graph = Graph {
            nodes: vec![mk("a"), mk("b")],
        };
        let err = graph.validate_dag().expect_err("two nodes on one key");
        assert!(
            matches!(err, OrchestratorError::InvalidGraph(_)),
            "expected InvalidGraph, got {err:?}"
        );
    }

    #[test]
    fn validate_dag_accepts_distinct_keys_and_node_addressed_nodes() {
        let mk = |id: &str, key: Option<&str>| Node {
            id: NodeId(id.into()),
            kind: NodeKind::AwaitSignal {
                timeout: None,
                key: key.map(str::to_string),
                approvers: None,
            },
            deps: vec![],
        };
        let graph = Graph {
            nodes: vec![mk("a", Some("k1")), mk("b", Some("k2")), mk("c", None)],
        };
        graph
            .validate_dag()
            .expect("distinct keys and a node-addressed node coexist");
    }

    #[test]
    fn await_signal_key_defaults_to_none_and_roundtrips() {
        // Graphs submitted before the key existed have no `key` field — they parse
        // as node-addressed, exactly today's behavior.
        let old: NodeKind = serde_json::from_str(r#"{"AwaitSignal":{"timeout":null}}"#).unwrap();
        assert!(matches!(
            old,
            NodeKind::AwaitSignal {
                timeout: None,
                key: None,
                approvers: None
            }
        ));

        let keyed = NodeKind::AwaitSignal {
            timeout: None,
            key: Some("order-42".into()),
            approvers: None,
        };
        let back: NodeKind = serde_json::from_str(&serde_json::to_string(&keyed).unwrap()).unwrap();
        assert!(matches!(
            back,
            NodeKind::AwaitSignal { timeout: None, key: Some(ref k), approvers: None } if k == "order-42"
        ));
    }

    #[test]
    fn validate_dag_rejects_an_empty_agent_reasoning_stop_marker() {
        let graph = Graph {
            nodes: vec![Node {
                id: NodeId("lp".into()),
                kind: NodeKind::Loop {
                    body: LoopBody::Subgraph(Box::new(Graph {
                        nodes: vec![Node {
                            id: NodeId("inner".into()),
                            kind: NodeKind::ModelCall {
                                chain: "c".into(),
                                payload: serde_json::json!({}),
                            },
                            deps: vec![],
                        }],
                    })),
                    input: serde_json::json!({}),
                    gate: GateSpec::AgentReasoning {
                        agent: crate::registry::AgentRef("a".into()),
                        stop_marker: "".into(),
                    },
                    max_iters: 3,
                    budget_micro_usd: None,
                    synthesis_reserve_micro_usd: None,
                },
                deps: vec![],
            }],
        };
        let err = graph
            .validate_dag()
            .expect_err("an empty marker stops every loop on iteration 0");
        assert!(
            matches!(err, OrchestratorError::InvalidGraph(_)),
            "expected InvalidGraph, got {err:?}"
        );
    }

    #[test]
    fn agent_reasoning_serde_roundtrips_and_agent_stays_parseable() {
        let g = GateSpec::AgentReasoning {
            agent: crate::registry::AgentRef("a".into()),
            stop_marker: "STOP".into(),
        };
        let s = serde_json::to_string(&g).unwrap();
        let back: GateSpec = serde_json::from_str(&s).unwrap();
        assert!(matches!(
            back,
            GateSpec::AgentReasoning { ref stop_marker, .. } if stop_marker == "STOP"
        ));
        // The pre-existing Agent variant's JSON still parses untouched.
        let old: GateSpec =
            serde_json::from_str(r#"{"Agent":{"agent":"a","stop_when":{"TextContains":"STOP"}}}"#)
                .unwrap();
        assert!(matches!(old, GateSpec::Agent { .. }));
    }

    #[test]
    fn validate_dag_rejects_a_reserve_without_a_budget() {
        let graph = Graph {
            nodes: vec![Node {
                id: NodeId("lp".into()),
                kind: NodeKind::Loop {
                    body: LoopBody::ModelCall { chain: "c".into() },
                    input: serde_json::json!({}),
                    gate: GateSpec::Pure(LoopGate::FieldTrue("halt".into())),
                    max_iters: 3,
                    budget_micro_usd: None,
                    synthesis_reserve_micro_usd: Some(1_000),
                },
                deps: vec![],
            }],
        };
        let err = graph
            .validate_dag()
            .expect_err("a reserve with no budget defines nothing");
        assert!(
            matches!(err, OrchestratorError::InvalidGraph(_)),
            "expected InvalidGraph, got {err:?}"
        );
    }

    #[test]
    fn validate_dag_rejects_a_reserve_at_or_above_the_budget() {
        let mk = |budget: u64, reserve: u64| Graph {
            nodes: vec![Node {
                id: NodeId("lp".into()),
                kind: NodeKind::Loop {
                    body: LoopBody::ModelCall { chain: "c".into() },
                    input: serde_json::json!({}),
                    gate: GateSpec::Pure(LoopGate::FieldTrue("halt".into())),
                    max_iters: 3,
                    budget_micro_usd: Some(budget),
                    synthesis_reserve_micro_usd: Some(reserve),
                },
                deps: vec![],
            }],
        };
        for (b, r) in [(1_000, 1_000), (1_000, 2_000)] {
            assert!(
                mk(b, r)
                    .validate_dag()
                    .unwrap_err()
                    .to_string()
                    .contains("reserve"),
                "reserve {r} ≥ budget {b} must reject"
            );
        }
        mk(10_000, 1_000)
            .validate_dag()
            .expect("a reserve smaller than the budget validates");
    }

    #[test]
    fn validate_dag_rejects_a_zero_budget() {
        let graph = Graph {
            nodes: vec![Node {
                id: NodeId("lp".into()),
                kind: NodeKind::Loop {
                    body: LoopBody::ModelCall { chain: "c".into() },
                    input: serde_json::json!({}),
                    gate: GateSpec::Pure(LoopGate::FieldTrue("halt".into())),
                    max_iters: 3,
                    budget_micro_usd: Some(0),
                    synthesis_reserve_micro_usd: None,
                },
                deps: vec![],
            }],
        };
        let err = graph
            .validate_dag()
            .expect_err("a zero budget is a degenerate node");
        assert!(
            matches!(err, OrchestratorError::InvalidGraph(_)),
            "expected InvalidGraph, got {err:?}"
        );
    }

    #[test]
    fn loop_budget_defaults_to_none_and_roundtrips() {
        // Pre-#143 graphs have no budget fields and parse exactly as unbudgeted.
        let old: NodeKind =
            serde_json::from_str(r#"{"Loop":{"body":{"ModelCall":{"chain":"c"}},"input":{},"gate":{"Pure":{"FieldTrue":"halt"}},"max_iters":3}}"#).unwrap();
        assert!(matches!(
            old,
            NodeKind::Loop {
                budget_micro_usd: None,
                synthesis_reserve_micro_usd: None,
                ..
            }
        ));
    }

    #[test]
    fn validate_dag_rejects_a_non_positive_await_signal_timeout() {
        for bad in [
            chrono::Duration::seconds(-3600),
            chrono::Duration::zero(),
            chrono::Duration::nanoseconds(-1),
        ] {
            let graph = Graph {
                nodes: vec![Node {
                    id: NodeId("gate".into()),
                    kind: NodeKind::AwaitSignal {
                        timeout: Some(bad),
                        key: None,
                        approvers: None,
                    },
                    deps: vec![],
                }],
            };
            let err = graph
                .validate_dag()
                .expect_err("a non-positive timeout is a degenerate node");
            assert!(
                matches!(err, OrchestratorError::InvalidGraph(_)),
                "expected InvalidGraph for {bad:?}, got {err:?}"
            );
        }
    }

    /// **SP-6 s1 whole-slice review, Critical.** The other end of the same guard.
    /// `chrono::Duration` reaches ~292 million years, but a `DateTime<Utc>` stops at
    /// year 262143 — so `now + timeout` does not merely produce a silly deadline, it
    /// **panics** (`DateTime + TimeDelta overflowed`) inside `run_await_signal`. Driven
    /// through `Scheduler::submit` the store row is enqueued BEFORE the drive, so the
    /// panic leaves a durable `(Waking, next_wake: None)` row that every later `tick()`
    /// reclaims and re-panics on: a poison pill that takes the worker down with it.
    ///
    /// This is the JSON the reviewer submitted, verbatim — `TimeDelta::MAX`, i.e.
    /// `i64::MAX` milliseconds — because both reachable callers hand `validate_dag`
    /// caller-controlled bytes: `torii run submit <graph.json>` and an `Expand`
    /// planner's emitted plan (`plan::feasible` validates through this same function).
    #[test]
    fn validate_dag_rejects_an_await_signal_timeout_that_cannot_be_added_to_now() {
        /// Rejected, and rejected FOR THE GATE — a nested case that merely errors (say,
        /// because the wrapper is malformed) would prove nothing about the recursion.
        fn assert_rejects_the_gate(graph: &Graph, what: &str) {
            match graph.validate_dag() {
                Err(OrchestratorError::InvalidGraph(m)) => assert!(
                    m.contains("await_signal node") && m.contains("gate"),
                    "{what}: rejected, but not for the gate's timeout: {m}"
                ),
                other => panic!("{what}: expected InvalidGraph, got {other:?}"),
            }
        }

        let json = r#"{"nodes":[{"id":"gate","kind":{"AwaitSignal":{"timeout":[9223372036854775,807000000]}},"deps":[]}]}"#;
        let graph: Graph = serde_json::from_str(json).expect("the reviewer's input parses");
        assert_rejects_the_gate(&graph, "the reviewer's graph");

        // `validate_dag` recurses into `Subgraph` and a `Loop`'s `Subgraph` body, so the
        // guard must reject a NESTED offender too — otherwise the poison pill just moves
        // one level down, which is exactly where a planner-emitted plan lands.
        assert_rejects_the_gate(
            &Graph {
                nodes: vec![Node {
                    id: NodeId("S".into()),
                    kind: NodeKind::Subgraph {
                        graph: Box::new(graph.clone()),
                    },
                    deps: vec![],
                }],
            },
            "nested in a Subgraph",
        );
        assert_rejects_the_gate(
            &Graph {
                nodes: vec![Node {
                    id: NodeId("L".into()),
                    kind: NodeKind::Loop {
                        body: LoopBody::Subgraph(Box::new(graph.clone())),
                        input: serde_json::json!({}),
                        gate: GateSpec::Pure(LoopGate::TextContains("x".into())),
                        max_iters: 3,
                        budget_micro_usd: None,
                        synthesis_reserve_micro_usd: None,
                    },
                    deps: vec![],
                }],
            },
            "nested in a Loop body",
        );
    }

    /// The other half of the guard above: a POSITIVE timeout and an ABSENT one (the
    /// indefinite HITL gate — the common case) must both still validate, so the
    /// rejection cannot have been written as a blanket refusal of `AwaitSignal`.
    ///
    /// The upper bound must not cost anyone a REAL deadline, so the accepted set spans
    /// from the smallest representable tick to `i32::MAX` seconds (~68 years) — longer
    /// than any human gate, and still comfortably under the bound.
    #[test]
    fn validate_dag_accepts_a_positive_or_absent_await_signal_timeout() {
        for ok in [
            Some(chrono::Duration::nanoseconds(1)),
            Some(chrono::Duration::seconds(3600)),
            Some(chrono::Duration::seconds(i64::from(i32::MAX))),
            None,
        ] {
            let graph = Graph {
                nodes: vec![Node {
                    id: NodeId("gate".into()),
                    kind: NodeKind::AwaitSignal {
                        timeout: ok,
                        key: None,
                        approvers: None,
                    },
                    deps: vec![],
                }],
            };
            assert!(
                graph.validate_dag().is_ok(),
                "a well-formed AwaitSignal must validate: {ok:?}"
            );
        }
    }

    fn gate(options: Vec<GateOption>, timeout: Option<chrono::Duration>) -> Graph {
        Graph {
            nodes: vec![Node {
                id: NodeId("release".into()),
                kind: NodeKind::HumanGate {
                    options,
                    timeout,
                    approvers: None,
                },
                deps: vec![],
            }],
        }
    }

    fn opt(name: &str, outcome: GateOutcome) -> GateOption {
        GateOption {
            name: name.to_string(),
            outcome,
        }
    }

    fn gate_then_branch(arms: Vec<&str>, options: Vec<GateOption>) -> Graph {
        Graph {
            nodes: vec![
                Node {
                    id: NodeId("release".into()),
                    kind: NodeKind::HumanGate {
                        options,
                        timeout: None,
                        approvers: None,
                    },
                    deps: vec![],
                },
                Node {
                    id: NodeId("route".into()),
                    kind: NodeKind::Branch {
                        on: NodeId("release".into()),
                        arms: arms
                            .into_iter()
                            .map(|a| {
                                (
                                    BranchCond::FieldEquals(
                                        "decision".into(),
                                        serde_json::json!(a),
                                    ),
                                    Graph { nodes: vec![] },
                                )
                            })
                            .collect(),
                        default: Graph { nodes: vec![] },
                    },
                    deps: vec![Dep::hard(NodeId("release".into()))],
                },
            ],
        }
    }

    /// AC6. The check is CONDITIONAL — it fires only when the author has ALREADY coupled
    /// a Branch to a gate. `validate_dag` is deliberately syntactic (the `/` id ban was
    /// chosen over cross-level collision detection for exactly that reason), so an
    /// unconditional cross-node rule would break that stance, and requiring a Branch on
    /// every gate would put ceremony on the common approve-or-stop shape.
    #[test]
    fn a_branch_on_a_gate_must_cover_every_complete_option() {
        let three = vec![
            opt("ship", GateOutcome::Complete),
            opt("hold", GateOutcome::Complete),
            opt("reject", GateOutcome::Fail),
        ];

        // Covers both Complete options — legal. A Fail option needs no arm: it never
        // produces an output for a Branch to switch on.
        gate_then_branch(vec!["ship", "hold"], three.clone())
            .validate_dag()
            .expect("both Complete options are handled");

        // Missing an arm for `hold` — the exact bug this exists to catch: someone adds a
        // third option and forgets the arm, and it silently falls to `default`.
        let e = gate_then_branch(vec!["ship"], three.clone())
            .validate_dag()
            .expect_err("hold is unhandled");
        let msg = format!("{e}");
        assert!(
            msg.contains("hold"),
            "must name the unhandled option: {msg}"
        );
        assert!(msg.contains("release"), "must name the gate: {msg}");

        // An arm naming an option the gate never declares — a typo, caught statically.
        let e = gate_then_branch(vec!["ship", "hold", "shipp"], three)
            .validate_dag()
            .expect_err("shipp is undeclared");
        assert!(format!("{e}").contains("shipp"), "{e}");
    }

    /// **This message must be byte-identical across processes**, because it does not stay
    /// a message: `feasible` wraps it as `PlanError::Structural(e.to_string())`, which
    /// `ValidatePlan::call` returns as its output — and `ValidatePlan` is a **Pure** tool,
    /// whose memoized output must be deterministic or a resume raises a
    /// `DeterminismViolation`. `Executor::drive_expand` journals the same text as
    /// `NodeFailed { error: "… infeasible plan: {errs:?}" }`. `feasible`'s own error sort
    /// (`errs.sort_by(format!("{a:?}"))`) is keyed on these strings too, so a varying
    /// message reorders the whole vector as well as itself.
    ///
    /// Both halves used to iterate `HashSet`s, and both varied. Measured across six
    /// consecutive processes: six different orderings of the recited menu, and — with two
    /// undeclared arms — the arm NAMED alternated between runs on identical input.
    /// `plan.rs` already sorts `feasible`'s errors for exactly this stated reason; this is
    /// the same rule one layer down.
    ///
    /// The two literals are pinned in DECLARATION order specifically because neither is
    /// alphabetical: `ship, hold, escalate, reject` sorts to `escalate, hold, reject,
    /// ship`, and `zzz_first` precedes `aaa_second` only in the order the author wrote the
    /// arms. A `HashSet` walk, or a sort, fails both.
    #[test]
    fn an_undeclared_arm_is_reported_deterministically_in_declaration_order() {
        let options = vec![
            opt("ship", GateOutcome::Complete),
            opt("hold", GateOutcome::Complete),
            opt("escalate", GateOutcome::Complete),
            opt("reject", GateOutcome::Fail),
        ];

        // (a) the recited MENU is the gate's `options`, in the order they are declared.
        let e = gate_then_branch(vec!["ship", "hold", "escalate", "typo"], options.clone())
            .validate_dag()
            .expect_err("`typo` is undeclared");
        let msg = format!("{e}");
        assert!(
            msg.contains("its options are: ship, hold, escalate, reject"),
            "the menu must be recited in DECLARATION order — this string is journaled and \
             memoized by a Pure tool, so a per-process ordering is a resume divergence: \
             {msg}"
        );

        // (b) with TWO undeclared arms, the one NAMED is the first in `arms` order.
        let e = gate_then_branch(
            vec!["ship", "hold", "escalate", "zzz_first", "aaa_second"],
            options,
        )
        .validate_dag()
        .expect_err("both extra arms are undeclared");
        let msg = format!("{e}");
        assert!(
            msg.contains("zzz_first"),
            "the FIRST offending arm in declaration order is the one reported: {msg}"
        );
        assert!(
            !msg.contains("aaa_second"),
            "…and only that one — reporting whichever the set happened to yield is what \
             made the arm named alternate between processes: {msg}"
        );
    }

    /// A gate with NO Branch downstream is legal: approve-or-stop is the common shape and
    /// must not be forced to add ceremony.
    #[test]
    fn a_gate_without_a_branch_is_legal() {
        gate(
            vec![
                opt("approve", GateOutcome::Complete),
                opt("reject", GateOutcome::Fail),
            ],
            None,
        )
        .validate_dag()
        .expect("a gate needs no Branch");
    }

    /// A `Fail` option never produces an output for a `Branch` to switch on, so it needs
    /// no arm — only `Complete` options are exhaustiveness-checked. Guards the `filter(|o|
    /// o.outcome == GateOutcome::Complete)` above: widening that filter to cover `Fail`
    /// options too would ask the author to handle a value that cannot exist, and must
    /// turn this test RED.
    #[test]
    fn a_fail_option_needs_no_arm() {
        let opts = vec![
            opt("ship", GateOutcome::Complete),
            opt("reject", GateOutcome::Fail),
        ];
        gate_then_branch(vec!["ship"], opts)
            .validate_dag()
            .expect("Fail option `reject` needs no arm");
    }

    /// A gate must offer a real choice, and at least one way FORWARD. Same principle as
    /// `max_iters == 0` and a non-positive timeout: reject the degenerate node loudly at
    /// validation rather than let it produce a baffling runtime state.
    ///
    /// Every assertion also requires the error NAME THE NODE (`"release"`, the id
    /// `gate()` builds) — a stronger, reword-proof property than a phrase pin, and the
    /// same one every s1 sibling requires (`m.contains("gate")`, `m.contains("sg/gate")`).
    #[test]
    fn a_degenerate_gate_is_rejected() {
        // No options at all: nothing to pick.
        let e = gate(vec![], None)
            .validate_dag()
            .expect_err("empty options");
        assert!(format!("{e}").contains("release"), "{e}");
        assert!(format!("{e}").contains("at least one option"), "{e}");

        // Every option fails: the run can NEVER proceed past this node, so the graph
        // is a guaranteed dead end however the human answers.
        let e = gate(
            vec![
                opt("reject", GateOutcome::Fail),
                opt("deny", GateOutcome::Fail),
            ],
            None,
        )
        .validate_dag()
        .expect_err("no Complete option");
        assert!(format!("{e}").contains("release"), "{e}");
        assert!(format!("{e}").contains("at least one Complete"), "{e}");

        // Duplicate names: `decide --option approve` would be ambiguous.
        let e = gate(
            vec![
                opt("approve", GateOutcome::Complete),
                opt("approve", GateOutcome::Fail),
            ],
            None,
        )
        .validate_dag()
        .expect_err("duplicate names");
        assert!(format!("{e}").contains("release"), "{e}");
        assert!(format!("{e}").contains("duplicate"), "{e}");

        // An empty name cannot be typed at the CLI.
        let e = gate(vec![opt("", GateOutcome::Complete)], None)
            .validate_dag()
            .expect_err("empty name");
        assert!(format!("{e}").contains("release"), "{e}");
        assert!(format!("{e}").contains("empty"), "{e}");
    }

    /// The timeout bounds are s1's, reused verbatim — a `HumanGate` computes `now +
    /// timeout` through the same shared code path, so it is bound by the same two-layer
    /// defence (see the `2b-ter` block's doc comment) against that arithmetic leaving the
    /// representable `DateTime<Utc>` range.
    ///
    /// Every assertion also requires the error NAME THE NODE (`"release"`), the same
    /// stronger property `a_degenerate_gate_is_rejected` pins.
    #[test]
    fn a_gate_timeout_obeys_the_same_bounds_as_await_signal() {
        let ok = vec![opt("approve", GateOutcome::Complete)];

        let e = gate(ok.clone(), Some(chrono::Duration::zero()))
            .validate_dag()
            .expect_err("zero timeout");
        assert!(format!("{e}").contains("release"), "{e}");
        assert!(format!("{e}").contains("non-positive"), "{e}");

        let e = gate(ok.clone(), Some(chrono::Duration::hours(-1)))
            .validate_dag()
            .expect_err("negative timeout");
        assert!(format!("{e}").contains("release"), "{e}");
        assert!(format!("{e}").contains("non-positive"), "{e}");

        let e = gate(
            ok.clone(),
            Some(MAX_AWAIT_SIGNAL_TIMEOUT + chrono::Duration::days(1)),
        )
        .validate_dag()
        .expect_err("over the century bound");
        // Not `contains("too long")`: that phrasing was dropped (Minor 4) to restore the
        // `use \`None\`` remedy s1's sibling message carries. Assert the node name and the
        // limit VALUE instead of a phrase, so a future reword of the sentence around them
        // cannot silently stop testing the thing that matters — which timeout, and which
        // node — without also breaking compilation of a stale phrase pin.
        assert!(format!("{e}").contains("release"), "{e}");
        assert!(
            format!("{e}").contains(&MAX_AWAIT_SIGNAL_TIMEOUT.to_string()),
            "{e}"
        );

        // The legitimate range still validates.
        gate(ok.clone(), None).validate_dag().expect("indefinite");
        gate(ok.clone(), Some(chrono::Duration::hours(48)))
            .validate_dag()
            .expect("48h SLA");
        gate(ok, Some(MAX_AWAIT_SIGNAL_TIMEOUT))
            .validate_dag()
            .expect("exactly the bound");
    }

    /// The 2b-ter block above only walks `self.nodes` at ONE level, same as 2b/2b-bis —
    /// it relies on block 2c's recursion (`graph.validate_dag()` on a `Subgraph`'s nested
    /// graph, and on a `Loop`'s `Subgraph` body) to reach a `HumanGate` buried inside one.
    /// Since that recursion calls the FULL `validate_dag` — not just the acyclic check —
    /// a degenerate nested `HumanGate` is caught the same way a degenerate nested
    /// `AwaitSignal` already is
    /// (`validate_dag_rejects_an_await_signal_timeout_that_cannot_be_added_to_now`, which
    /// this test mirrors for BOTH nesting shapes that sibling covers).
    #[test]
    fn validate_dag_recurses_into_a_nested_human_gate() {
        // Rejected, and rejected FOR THE GATE — a nested case that merely errors (say,
        // because the wrapper is malformed) would prove nothing about the recursion.
        fn assert_rejects_the_gate(graph: &Graph, what: &str) {
            match graph.validate_dag() {
                Err(OrchestratorError::InvalidGraph(m)) => assert!(
                    m.contains("release") && m.contains("at least one Complete"),
                    "{what}: rejected, but not for the nested gate's missing Complete \
                     option: {m}"
                ),
                other => panic!("{what}: expected InvalidGraph, got {other:?}"),
            }
        }

        let degenerate = || gate(vec![opt("reject", GateOutcome::Fail)], None);

        assert_rejects_the_gate(
            &Graph {
                nodes: vec![Node {
                    id: NodeId("s".into()),
                    kind: NodeKind::Subgraph {
                        graph: Box::new(degenerate()),
                    },
                    deps: vec![],
                }],
            },
            "nested in a Subgraph",
        );
        assert_rejects_the_gate(
            &Graph {
                nodes: vec![Node {
                    id: NodeId("L".into()),
                    kind: NodeKind::Loop {
                        body: LoopBody::Subgraph(Box::new(degenerate())),
                        input: serde_json::json!({}),
                        gate: GateSpec::Pure(LoopGate::TextContains("x".into())),
                        max_iters: 3,
                        budget_micro_usd: None,
                        synthesis_reserve_micro_usd: None,
                    },
                    deps: vec![],
                }],
            },
            "nested in a Loop body",
        );
    }

    #[test]
    fn branch_cond_matches_each_variant() {
        let out = serde_json::json!({ "status": "b", "done": true, "text": "hello world" });
        assert!(BranchCond::FieldEquals("status".into(), serde_json::json!("b")).matches(&out));
        assert!(!BranchCond::FieldEquals("status".into(), serde_json::json!("a")).matches(&out));
        assert!(BranchCond::FieldTrue("done".into()).matches(&out));
        assert!(!BranchCond::FieldTrue("missing".into()).matches(&out));
        assert!(!BranchCond::FieldTrue("status".into()).matches(&out)); // "b" is not `true`
        assert!(BranchCond::TextContains("world".into()).matches(&out));
        assert!(!BranchCond::TextContains("zzz".into()).matches(&out));
        // TextContains only inspects `text`.
        assert!(
            !BranchCond::TextContains("b".into()).matches(&serde_json::json!({ "status": "b" }))
        );
    }

    #[test]
    fn loop_gate_should_stop_is_pure_over_output() {
        let text = LoopGate::TextContains("DONE".into());
        assert!(text.should_stop(&serde_json::json!({ "text": "all DONE here" })));
        assert!(!text.should_stop(&serde_json::json!({ "text": "keep going" })));
        assert!(!text.should_stop(&serde_json::json!({ "other": "DONE" }))); // only checks `text`
        let field = LoopGate::FieldTrue("done".into());
        assert!(field.should_stop(&serde_json::json!({ "done": true })));
        assert!(!field.should_stop(&serde_json::json!({ "done": false })));
        assert!(!field.should_stop(&serde_json::json!({ "done": "true" }))); // strict: JSON true only
        assert!(!field.should_stop(&serde_json::json!({})));
    }

    /// AC1 — the new variant round-trips through serde.
    #[test]
    fn a_human_gate_spec_round_trips_through_serde() {
        let gate = GateSpec::Human {
            agent: crate::registry::AgentRef("reviewer".into()),
            menu: vec![
                LoopGateOption {
                    name: "keep-going".into(),
                    stops: false,
                },
                LoopGateOption {
                    name: "good-enough".into(),
                    stops: true,
                },
            ],
            approvers: None,
        };
        let json = serde_json::to_string(&gate).expect("serialises");
        // Pin the wire bytes, not just the round-trip: a round-trip alone is invariant
        // under `#[serde(rename = "halts")] pub stops: bool` (renames both directions
        // together). The mutation with teeth is that rename PLUS `#[serde(default)]` —
        // a missing `stops`/`halts` field then silently reads as `false`, flipping every
        // stopping option in an already-persisted `scheduled_runs.graph` row to
        // non-stopping, which is the exact failure this variant exists to prevent. This
        // assertion is what would catch it; it is not redundant with the round-trip above.
        assert_eq!(
            json,
            r#"{"Human":{"agent":"reviewer","menu":[{"name":"keep-going","stops":false},{"name":"good-enough","stops":true}]}}"#
        );
        let back: GateSpec = serde_json::from_str(&json).expect("deserialises");
        match back {
            GateSpec::Human {
                agent,
                menu,
                approvers: None,
            } => {
                assert_eq!(agent.0, "reviewer");
                assert_eq!(menu.len(), 2);
                assert!(!menu[0].stops, "keep-going must not stop the loop");
                assert!(menu[1].stops, "good-enough must stop the loop");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// AC1 — additivity: a graph using no `Human` gate serialises exactly as it does
    /// today. Guards against a change to the TAGGING REPRESENTATION — `#[serde(tag =
    /// …)]`, `untagged`, a rename — silently rewriting every existing
    /// `scheduled_runs.graph` row.
    ///
    /// It does NOT catch variant REORDERING, and that is not a gap here: externally
    /// tagged serde (today's default, unchanged by this variant) keys JSON by variant
    /// NAME, so order cannot affect the output or name-matched deserialisation. Order
    /// would only matter under `untagged` or an index-based binary format, and this
    /// workspace persists `Graph` as JSON/jsonb everywhere (no `bincode`/`postcard`/
    /// `rmp_serde`/`ciborium`/`serde_cbor` in any crate). If one is ever added, this
    /// test stops being sufficient and a round-trip through THAT format is what closes
    /// the gap.
    #[test]
    fn an_existing_pure_gate_serialises_unchanged_by_the_new_variant() {
        let gate = GateSpec::Pure(LoopGate::TextContains("DONE".into()));
        assert_eq!(
            serde_json::to_string(&gate).expect("serialises"),
            r#"{"Pure":{"TextContains":"DONE"}}"#
        );
    }

    /// A single-node `Loop` gated by `GateSpec::Human`, valid in every respect EXCEPT
    /// whatever the caller puts in `menu` — the menu is the variable under test here, so
    /// it is deliberately not required to be well-formed. Everything else is fixed so a
    /// rejection can only be the menu's doing.
    fn human_gated_loop(menu: Vec<LoopGateOption>) -> Graph {
        Graph {
            nodes: vec![Node {
                id: NodeId("lp".into()),
                kind: NodeKind::Loop {
                    body: LoopBody::ModelCall { chain: "c".into() },
                    input: serde_json::json!({ "prompt": "start" }),
                    gate: GateSpec::Human {
                        agent: crate::registry::AgentRef("reviewer".into()),
                        menu,
                        approvers: None,
                    },
                    max_iters: 3,
                    budget_micro_usd: None,
                    synthesis_reserve_micro_usd: None,
                },
                deps: vec![],
            }],
        }
    }

    /// AC2 — a menu with no stopping option is a loop that provably cannot converge; it
    /// runs to `max_iters` however the human answers. That is a malformed graph, not a
    /// policy, and it is the whole reason the menu lives on the graph rather than the
    /// registry: only here can it be caught statically.
    #[test]
    fn validate_dag_rejects_a_human_loop_gate_with_no_stopping_option() {
        let g = human_gated_loop(vec![
            LoopGateOption {
                name: "again".into(),
                stops: false,
            },
            LoopGateOption {
                name: "more".into(),
                stops: false,
            },
        ]);
        let err = g.validate_dag().expect_err("must reject");
        let msg = format!("{err}");
        assert!(
            msg.contains("no stopping option"),
            "must name the defect: {msg}"
        );
        assert!(msg.contains("lp"), "must name the node: {msg}");
    }

    /// AC2 — an empty menu leaves the human nothing to pick.
    ///
    /// This rule and the two below come from `check_menu_option_names`, shared with the s2
    /// `HumanGate` block, so each also asserts the error NAMES THE NODE (`"lp"`): the
    /// shared function is told which node it is validating, and a message that lost the id
    /// would leave an author with no way to find the offending menu. Same property
    /// `a_degenerate_gate_is_rejected` pins on the other caller.
    #[test]
    fn validate_dag_rejects_a_human_loop_gate_with_an_empty_menu() {
        let err = human_gated_loop(vec![])
            .validate_dag()
            .expect_err("must reject");
        assert!(format!("{err}").contains("no options"), "{err}");
        assert!(format!("{err}").contains("lp"), "must name the node: {err}");
    }

    /// AC2 — `--option x` would be ambiguous.
    #[test]
    fn validate_dag_rejects_a_duplicate_option_name_in_a_human_loop_gate() {
        let g = human_gated_loop(vec![
            LoopGateOption {
                name: "x".into(),
                stops: false,
            },
            LoopGateOption {
                name: "x".into(),
                stops: true,
            },
        ]);
        let err = g.validate_dag().expect_err("must reject");
        assert!(format!("{err}").contains("duplicate"), "{err}");
        assert!(format!("{err}").contains("lp"), "must name the node: {err}");
    }

    /// AC2 — an operator could not type it.
    #[test]
    fn validate_dag_rejects_an_empty_option_name_in_a_human_loop_gate() {
        let g = human_gated_loop(vec![LoopGateOption {
            name: String::new(),
            stops: true,
        }]);
        let err = g.validate_dag().expect_err("must reject");
        assert!(format!("{err}").contains("empty name"), "{err}");
        assert!(format!("{err}").contains("lp"), "must name the node: {err}");
    }

    /// AC2 — the valid shape is accepted. A menu with ONLY stopping options is legal:
    /// "approve once, then stop" is degenerate but legitimate, and rejecting it would be
    /// policy rather than structure.
    #[test]
    fn validate_dag_accepts_a_well_formed_human_loop_gate() {
        human_gated_loop(vec![
            LoopGateOption {
                name: "again".into(),
                stops: false,
            },
            LoopGateOption {
                name: "done".into(),
                stops: true,
            },
        ])
        .validate_dag()
        .expect("a menu with a stopping option is valid");

        human_gated_loop(vec![LoopGateOption {
            name: "done".into(),
            stops: true,
        }])
        .validate_dag()
        .expect("an all-stopping menu is degenerate but legal");
    }

    /// AC2 — the rule fires at DEPTH, at every site `validate_dag` descends into.
    ///
    /// What this does NOT test is that the 2b-ter-bis block itself walks the tree: it does
    /// not, and is not meant to. Like 2b/2b-bis/2b-ter it iterates `self.nodes` at ONE
    /// level. Depth is delivered by the recursive `validate_dag()` calls in block **2c**
    /// (a `Subgraph` node's graph, and a `Loop`'s `Subgraph` body) and block **2d** (a
    /// `Branch`'s arm graphs and its `default`) — the same wording 2b-quater's comment
    /// uses, and the reason a `Branch` reader must be sent to 2d rather than to 2c.
    ///
    /// So what this test guards is the COMPOSITION of the two: the rule sits inside the
    /// body those calls re-enter, AND every descent site still re-enters it. That is not
    /// free, because each site is its own line of code that a later edit can drop — and
    /// dropping one is invisible to the five top-level s4 tests, none of which nest.
    ///
    /// Each case is separately load-bearing, mutation-checked one recursion at a time:
    /// dropping 2c's `NodeKind::Subgraph` recursion reddens this test at case 1 (alongside
    /// four pre-existing depth tests, and no other s4 test); dropping 2c's
    /// `LoopBody::Subgraph` recursion, case 2; dropping 2d's `arms` recursion, case 3;
    /// dropping 2d's `default` recursion, case 4 — and that last mutation reddens NOTHING
    /// else in the crate, so case 4 is currently the only guard on it. Note what does NOT
    /// discriminate: disabling the 2b-ter-bis loop wholesale reddens all five s4 rejection
    /// tests together, which proves the block runs at all and says nothing about depth.
    ///
    /// The `Loop`-body and `Branch`-arm shapes are the ones AC2 and the file's precedents
    /// name: `validate_dag_recurses_into_a_nested_human_gate` covers `Subgraph` +
    /// `Loop`-body for the s2 gate, and
    /// `validate_dag_rejects_a_path_separator_in_an_author_supplied_node_id` covers all of
    /// them for the s1 id rule.
    #[test]
    fn validate_dag_recurses_into_a_nested_bad_human_loop_gate() {
        // Rejected, and rejected FOR THE NESTED GATE — a nested case that merely errors
        // (say, because the wrapper is malformed) would prove nothing about the recursion.
        // Hence both halves: the inner node's id AND the menu's actual defect.
        fn assert_rejects_the_gate(graph: &Graph, what: &str) {
            match graph.validate_dag() {
                Err(OrchestratorError::InvalidGraph(m)) => assert!(
                    m.contains("lp") && m.contains("no stopping option"),
                    "{what}: rejected, but not for the nested gate's missing stopping \
                     option: {m}"
                ),
                other => panic!("{what}: expected InvalidGraph, got {other:?}"),
            }
        }

        let offender = || {
            human_gated_loop(vec![LoopGateOption {
                name: "again".into(),
                stops: false,
            }])
        };

        assert_rejects_the_gate(
            &Graph {
                nodes: vec![Node {
                    id: NodeId("sub".into()),
                    kind: NodeKind::Subgraph {
                        graph: Box::new(offender()),
                    },
                    deps: vec![],
                }],
            },
            "nested in a Subgraph",
        );
        assert_rejects_the_gate(
            &Graph {
                nodes: vec![Node {
                    id: NodeId("outer".into()),
                    kind: NodeKind::Loop {
                        body: LoopBody::Subgraph(Box::new(offender())),
                        input: serde_json::json!({}),
                        // The OUTER loop's own gate is pure and well-formed, so the only
                        // thing 2b-ter-bis can complain about is the inner one.
                        gate: GateSpec::Pure(LoopGate::TextContains("x".into())),
                        max_iters: 3,
                        budget_micro_usd: None,
                        synthesis_reserve_micro_usd: None,
                    },
                    deps: vec![],
                }],
            },
            "nested in a Loop body",
        );
        assert_rejects_the_gate(
            &Graph {
                nodes: vec![
                    node("on", vec![]),
                    Node {
                        id: NodeId("b".into()),
                        kind: NodeKind::Branch {
                            on: NodeId("on".into()),
                            arms: vec![(BranchCond::FieldTrue("go".into()), offender())],
                            default: Graph { nodes: vec![] },
                        },
                        deps: vec![Dep::hard("on")],
                    },
                ],
            },
            "nested in a Branch arm",
        );
        assert_rejects_the_gate(
            &Graph {
                nodes: vec![
                    node("on", vec![]),
                    Node {
                        id: NodeId("b".into()),
                        kind: NodeKind::Branch {
                            on: NodeId("on".into()),
                            arms: vec![],
                            default: offender(),
                        },
                        deps: vec![Dep::hard("on")],
                    },
                ],
            },
            "nested in a Branch default",
        );
    }

    /// A minimal node carrying a throwaway `ModelCall` kind — `validate_dag`
    /// inspects only ids + deps, never the kind.
    fn node(id: &str, deps: Vec<Dep>) -> Node {
        Node {
            id: NodeId(id.into()),
            kind: NodeKind::ModelCall {
                chain: "c".into(),
                payload: serde_json::json!({}),
            },
            deps,
        }
    }

    #[test]
    fn validate_dag_accepts_a_linear_line() {
        // a → b → c: a line is a valid DAG.
        let g = Graph {
            nodes: vec![
                node("a", vec![]),
                node("b", vec![Dep::hard("a")]),
                node("c", vec![Dep::hard("b")]),
            ],
        };
        assert!(g.validate_dag().is_ok());
    }

    #[test]
    fn validate_dag_accepts_a_diamond_with_mixed_edges() {
        // a → {b, c} → d, where d soft-depends on c and hard-depends on b.
        let g = Graph {
            nodes: vec![
                node("a", vec![]),
                node("b", vec![Dep::hard("a")]),
                node("c", vec![Dep::hard("a")]),
                node("d", vec![Dep::hard("b"), Dep::soft("c")]),
            ],
        };
        assert!(g.validate_dag().is_ok(), "a diamond is acyclic");
    }

    #[test]
    fn validate_dag_rejects_a_cycle() {
        // a → b → a: no topological order exists.
        let g = Graph {
            nodes: vec![
                node("a", vec![Dep::hard("b")]),
                node("b", vec![Dep::hard("a")]),
            ],
        };
        let err = g.validate_dag().expect_err("a cycle has no topo order");
        assert!(matches!(err, OrchestratorError::InvalidGraph(_)), "{err:?}");
    }

    #[test]
    fn validate_dag_rejects_a_dep_on_an_undeclared_node() {
        let g = Graph {
            nodes: vec![node("a", vec![Dep::hard("ghost")])],
        };
        let err = g
            .validate_dag()
            .expect_err("a dep must reference a declared node");
        assert!(matches!(err, OrchestratorError::InvalidGraph(_)), "{err:?}");
    }

    #[test]
    fn validate_dag_rejects_duplicate_node_ids() {
        let g = Graph {
            nodes: vec![node("a", vec![]), node("a", vec![])],
        };
        let err = g.validate_dag().expect_err("node ids must be distinct");
        assert!(matches!(err, OrchestratorError::InvalidGraph(_)), "{err:?}");
    }

    #[test]
    fn validate_dag_accepts_a_soft_self_free_multi_root() {
        // Two independent roots feeding one sink — still a DAG.
        let g = Graph {
            nodes: vec![
                node("a", vec![]),
                node("b", vec![]),
                node("sink", vec![Dep::soft("a"), Dep::soft("b")]),
            ],
        };
        assert!(g.validate_dag().is_ok());
    }

    #[test]
    fn validate_dag_recurses_into_subgraphs() {
        let nested_cycle = Graph {
            nodes: vec![
                Node {
                    id: NodeId("a".into()),
                    kind: NodeKind::ModelCall {
                        chain: "c".into(),
                        payload: serde_json::json!(0),
                    },
                    deps: vec![Dep {
                        on: NodeId("b".into()),
                        kind: EdgeKind::Hard,
                    }],
                },
                Node {
                    id: NodeId("b".into()),
                    kind: NodeKind::ModelCall {
                        chain: "c".into(),
                        payload: serde_json::json!(0),
                    },
                    deps: vec![Dep {
                        on: NodeId("a".into()),
                        kind: EdgeKind::Hard,
                    }],
                },
            ],
        };
        let outer = Graph {
            nodes: vec![Node {
                id: NodeId("s".into()),
                kind: NodeKind::Subgraph {
                    graph: Box::new(nested_cycle),
                },
                deps: vec![],
            }],
        };
        assert!(
            matches!(
                outer.validate_dag(),
                Err(OrchestratorError::InvalidGraph(_))
            ),
            "a nested cycle is rejected recursively"
        );

        let nested_ok = Graph {
            nodes: vec![
                Node {
                    id: NodeId("a".into()),
                    kind: NodeKind::ModelCall {
                        chain: "c".into(),
                        payload: serde_json::json!(0),
                    },
                    deps: vec![],
                },
                Node {
                    id: NodeId("b".into()),
                    kind: NodeKind::ModelCall {
                        chain: "c".into(),
                        payload: serde_json::json!(0),
                    },
                    deps: vec![Dep {
                        on: NodeId("a".into()),
                        kind: EdgeKind::Hard,
                    }],
                },
            ],
        };
        let outer_ok = Graph {
            nodes: vec![Node {
                id: NodeId("s".into()),
                kind: NodeKind::Subgraph {
                    graph: Box::new(nested_ok),
                },
                deps: vec![],
            }],
        };
        assert!(outer_ok.validate_dag().is_ok());
    }

    #[test]
    fn validate_dag_rejects_a_cycle_in_a_loop_subgraph_body() {
        // A `Loop` with a `Subgraph` body carries a static nested graph; a cycle
        // inside it must be rejected recursively (SP-3 s5), mirroring the top-level
        // `Subgraph` recursion in `validate_dag_recurses_into_subgraphs`.
        let nested_cycle = Graph {
            nodes: vec![
                Node {
                    id: NodeId("a".into()),
                    kind: NodeKind::ModelCall {
                        chain: "c".into(),
                        payload: serde_json::json!(0),
                    },
                    deps: vec![Dep {
                        on: NodeId("b".into()),
                        kind: EdgeKind::Hard,
                    }],
                },
                Node {
                    id: NodeId("b".into()),
                    kind: NodeKind::ModelCall {
                        chain: "c".into(),
                        payload: serde_json::json!(0),
                    },
                    deps: vec![Dep {
                        on: NodeId("a".into()),
                        kind: EdgeKind::Hard,
                    }],
                },
            ],
        };
        let outer = Graph {
            nodes: vec![Node {
                id: NodeId("L".into()),
                kind: NodeKind::Loop {
                    body: LoopBody::Subgraph(Box::new(nested_cycle)),
                    input: serde_json::json!({}),
                    gate: GateSpec::Pure(LoopGate::TextContains("x".into())),
                    max_iters: 1,
                    budget_micro_usd: None,
                    synthesis_reserve_micro_usd: None,
                },
                deps: vec![],
            }],
        };
        assert!(
            matches!(
                outer.validate_dag(),
                Err(OrchestratorError::InvalidGraph(_))
            ),
            "a cycle in a Loop's Subgraph body is rejected recursively"
        );
    }

    /// **SP-OPS-1.2 (analysis §2.4) — `Expand.planner` is REQUIRED in JSON.**
    ///
    /// This replaces `expand_deserializes_without_planner_as_injected`, which pinned the
    /// opposite and encoded the bug. `#[serde(default)]` resolved a missing `planner` to
    /// `PlannerRef::Injected` — but `Injected` is the *test* variant (its own doc says
    /// "deterministic/test") and `with_planner` has zero production callers, so every
    /// hand-written `Expand` graph died mid-run with "no planner wired", AFTER the run had
    /// started. Making the field required moves that failure to parse time.
    ///
    /// `Select` is deliberately NOT the default either: no planning-area registry content
    /// ships, so defaulting to it would only swap the message for "no planning candidates".
    /// A kind with no usable default must not have one.
    #[test]
    fn expand_without_planner_is_a_parse_error_naming_the_field() {
        let err = serde_json::from_str::<NodeKind>(r#"{"Expand":{"input":{}}}"#)
            .expect_err("a missing `planner` must not silently resolve to the test variant");
        assert!(
            err.to_string().contains("planner"),
            "the parse error must name the missing field so an author can fix it: {err}"
        );
    }

    /// The companion to the above: specifying `planner` explicitly still works, for every
    /// variant. Without this, making the field required could pass its own test while
    /// breaking the graphs that DO declare a planner.
    #[test]
    fn expand_with_an_explicit_planner_still_parses() {
        for (j, want) in [
            (
                r#"{"Expand":{"input":{},"planner":"Injected"}}"#,
                PlannerRef::Injected,
            ),
            (
                r#"{"Expand":{"input":{},"planner":"Select"}}"#,
                PlannerRef::Select,
            ),
        ] {
            let k: NodeKind = serde_json::from_str(j).expect(j);
            let NodeKind::Expand { planner, .. } = k else {
                panic!("expected Expand from {j}")
            };
            assert_eq!(planner, want, "{j}");
        }
    }

    /// **The durable-graph safety check for SP-OPS-1.2.** `scheduled_runs.graph` holds
    /// serde-serialized graphs, so requiring `planner` on the way IN would strand every
    /// stored graph if serialization could ever omit it. It cannot — there is no
    /// `skip_serializing_if` on the field — and this pins that: a round-trip through
    /// `to_string` must always carry `planner`, so an already-enqueued run still wakes.
    #[test]
    fn a_serialized_expand_always_carries_planner_so_stored_graphs_still_load() {
        let k = NodeKind::Expand {
            input: serde_json::json!({}),
            planner: PlannerRef::Injected,
        };
        let s = serde_json::to_string(&k).unwrap();
        assert!(
            s.contains("\"planner\""),
            "serialization must emit `planner` or enqueued graphs would fail to reload: {s}"
        );
        serde_json::from_str::<NodeKind>(&s).expect("a serialized Expand must round-trip");
    }

    #[test]
    fn planner_ref_agent_roundtrips() {
        let r = PlannerRef::Agent(crate::registry::AgentRef("planner".into()));
        let s = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<PlannerRef>(&s).unwrap(), r);
    }

    /// #193: an old graph (no `approvers` anywhere) loads as OPEN — every one
    /// of the five answerable variants — which is today's behavior exactly.
    #[test]
    fn an_old_graph_without_approvers_loads_as_open() {
        let cases = [
            r#"{"AwaitSignal":{"timeout":null,"key":null}}"#,
            r#"{"HumanGate":{"options":[],"timeout":null}}"#,
            r#"{"Agent":{"agent":"a","input":null,"phase":null}}"#,
            r#"{"Loop":{"body":{"ModelCall":{"chain":"c"}},"input":null,"gate":{"Human":{"agent":"r","menu":[]}},"max_iters":1}}"#,
            r#"{"Loop":{"body":{"ModelCall":{"chain":"c"}},"input":null,"gate":{"HumanOnce":{"agent":"r"}},"max_iters":1}}"#,
        ];
        for json in cases {
            let kind: NodeKind = serde_json::from_str(json).expect("old graph still loads");
            let approvers = match &kind {
                NodeKind::AwaitSignal { approvers, .. }
                | NodeKind::HumanGate { approvers, .. }
                | NodeKind::Agent { approvers, .. } => approvers,
                NodeKind::Loop {
                    gate: GateSpec::Human { approvers, .. } | GateSpec::HumanOnce { approvers, .. },
                    ..
                } => approvers,
                other => panic!("wrong variant: {other:?}"),
            };
            assert!(approvers.is_none(), "absent approvers read as open: {json}");
        }
    }

    /// #193: a graph WITH approver lists round-trips intact.
    #[test]
    fn approver_lists_round_trip_through_serde() {
        let kind = NodeKind::HumanGate {
            options: vec![],
            timeout: None,
            approvers: Some(vec![crate::principal::Principal::with_role("alice", "ops")]),
        };
        let back: NodeKind = serde_json::from_str(&serde_json::to_string(&kind).unwrap()).unwrap();
        match back {
            NodeKind::HumanGate { approvers, .. } => assert_eq!(
                approvers,
                Some(vec![crate::principal::Principal::with_role("alice", "ops")])
            ),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// SP-6 s1: confirms (by actually round-tripping, not just compiling) that
    /// `chrono::Duration` serializes/deserializes under `serde_json` given this crate's
    /// `chrono = { features = ["serde"] }` — the fact `AwaitSignal.timeout` relies on.
    #[test]
    fn await_signal_timeout_roundtrips_as_a_chrono_duration() {
        let k = NodeKind::AwaitSignal {
            timeout: Some(chrono::Duration::seconds(3600)),
            key: None,
            approvers: None,
        };
        let s = serde_json::to_string(&k).unwrap();
        let back: NodeKind = serde_json::from_str(&s).unwrap();
        match back {
            NodeKind::AwaitSignal {
                timeout,
                key,
                approvers: None,
            } => {
                assert_eq!(timeout, Some(chrono::Duration::seconds(3600)));
                assert_eq!(key, None);
            }
            other => panic!("expected AwaitSignal, got {other:?}"),
        }

        let none = NodeKind::AwaitSignal {
            timeout: None,
            key: None,
            approvers: None,
        };
        let s = serde_json::to_string(&none).unwrap();
        assert!(matches!(
            serde_json::from_str::<NodeKind>(&s).unwrap(),
            NodeKind::AwaitSignal {
                timeout: None,
                key: None,
                approvers: None
            }
        ));
    }

    /// Every node kind an author can write must be DOCUMENTED on the feature doc that
    /// promises to enumerate them — not merely mentioned somewhere in its prose.
    ///
    /// `execution-graph.md`'s status paragraph opens "Implemented node kinds: …", and every
    /// node-kind slice before this one updated it (`Subgraph`, `Branch`, `Loop` bodies).
    /// SP-6 s1 edited the module README row that LINKS to that page — marking the feature
    /// "SP-1/3 · SP-6-1" with `AwaitSignal` — while leaving the page itself at eight of
    /// nine, so the two surfaces contradicted each other and a graph author following the
    /// link concluded HITL was not available.
    ///
    /// Asserted against the enum rather than against a hand-kept list, so the next node
    /// kind cannot ship undocumented either.
    ///
    /// **The first version of this guard did not work, and its failure is the reason the
    /// rule below is shaped the way it is.** It was `doc.contains(variant)` — a bare
    /// substring search over the whole 161-line file — which cannot tell "this kind is
    /// documented" from "this name occurs in a sentence". `HumanGate` was named twice
    /// before it had a single line of documentation: once as a forward reference in the
    /// BODY of the `AwaitSignal` bullet ("`HumanGate` (s2) and human-as-Agent (s3) are
    /// typed wrappers over it"), and once in the aspirational "Node kinds: …" sentence
    /// below the blockquote — a sentence that also names `Tool`, which has never been a
    /// variant at all. So the guard was GREEN across the whole commit that introduced the
    /// variant, and the RED the slice plan predicted never happened. A guard that passes
    /// while the thing it guards is absent is worse than no guard, because it is believed.
    ///
    /// So this asks for the two shapes the page actually uses to document a kind, and it
    /// asks for them **cumulatively**:
    ///
    /// * **Rule 1, every variant** — a backticked name in the "Implemented node kinds:"
    ///   paragraph, bounded to that one markdown paragraph. That paragraph is a CLOSED
    ///   enumeration: it opens by promising to list the implemented kinds, so a kind it
    ///   omits is a kind the page states does not exist.
    /// * **Rule 2, additionally, every kind added since `Subgraph`** — its own bullet, a
    ///   line whose HEAD is ``> - **`Name …`**``. Matching the head, not the line, is what
    ///   makes the forward reference inside another kind's bullet body insufficient. The
    ///   five kinds in `GRANDFATHERED` predate the bullet convention and have no bullet to
    ///   find, so rule 1 alone documents them.
    ///
    /// **The two rules were ALTERNATIVES until SP-6 s2's review, and that is how the
    /// enumeration went stale.** `HumanGate` shipped with a full bullet and satisfied the
    /// `has_own_bullet || (grandfathered && in the enumeration)` test, so the guard stayed
    /// green while the sentence a reader hits FIRST — "Implemented node kinds: …" — still
    /// listed nine of ten and still carried the marker `SP-6-1`. An author reading it top
    /// to bottom concluded the kind did not exist, which is the exact failure the guard was
    /// written for, one paragraph away from where it was found.
    ///
    /// Neither shape is reachable from prose, which is the whole point: `Tool` is the
    /// standing proof that a mention on this page is not a promise about the code.
    #[test]
    fn every_node_kind_is_documented_in_the_execution_graph_feature_doc() {
        // The variant names, read off the source of truth rather than restated.
        let src = include_str!("graph.rs");
        let decl = src
            .split_once("pub enum NodeKind {")
            .expect("the enum is declared here")
            .1;
        let body = decl.split_once("\n}\n").expect("the enum ends").0;
        let variants: Vec<&str> = body
            .lines()
            .filter_map(|l| {
                let t = l.trim_start();
                // A variant line is four-space-indented and starts a `Name {` or `Name(`.
                if l.starts_with("    ") && !l.starts_with("     ") && !t.starts_with("//") {
                    t.split(|c: char| !c.is_alphanumeric())
                        .next()
                        .filter(|n| n.chars().next().is_some_and(char::is_uppercase))
                } else {
                    None
                }
            })
            .collect();
        assert!(
            variants.len() >= 10,
            "the variant scrape broke — found {variants:?}"
        );

        let doc = include_str!("../../../docs/features/orchestrator/execution-graph.md");

        // The kinds that predate the per-kind bullet convention: they are documented by
        // the status enumeration alone, and retro-fitting five bullets is not this test's
        // job. FROZEN — adding a name here to make this test pass is exactly the move the
        // test exists to catch, so a new kind gets a bullet instead. Every entry is checked
        // against the scrape below, so a renamed variant cannot leave a dead free pass.
        const GRANDFATHERED: [&str; 5] = ["ModelCall", "Agent", "Map", "Consolidate", "Loop"];
        for legacy in GRANDFATHERED {
            assert!(
                variants.contains(&legacy),
                "`{legacy}` is grandfathered out of the bullet requirement but is no longer \
                 a `NodeKind` variant — remove it here rather than leave an entry that \
                 exempts nothing"
            );
        }

        // The "Implemented node kinds:" enumeration, bounded to its OWN markdown paragraph
        // (up to the first blank blockquote line). Deliberately not the whole status
        // blockquote: the prose after that break names most of the kinds again while
        // documenting none of them, and reading it would re-open the hole above.
        let status = doc
            .split_once("Implemented node kinds:")
            .expect("the feature doc still opens with its node-kind enumeration")
            .1
            .split("\n>\n")
            .next()
            .expect("the enumeration paragraph ends");

        // `> - **`Name` …` at the HEAD of a line. The `> ` is stripped so a bullet that
        // later moves out of the blockquote still counts, and the character after the name
        // must be non-alphanumeric so a `HumanGateV2` bullet cannot document `HumanGate`.
        let has_own_bullet = |v: &str| {
            doc.lines().any(|l| {
                let l = l.trim_start();
                let l = l.strip_prefix("> ").unwrap_or(l);
                l.strip_prefix("- **`")
                    .and_then(|rest| rest.strip_prefix(v))
                    .is_some_and(|after| !after.starts_with(|c: char| c.is_alphanumeric()))
            })
        };

        // RULE 1, and it applies to EVERY variant including the ones with a bullet. The
        // paragraph promises to enumerate the implemented kinds, so an omission is not a
        // gap in the docs — it is the page stating the kind does not exist.
        let unlisted: Vec<&str> = variants
            .iter()
            .copied()
            .filter(|v| !status.contains(&format!("`{v}`")))
            .collect();
        assert!(
            unlisted.is_empty(),
            "node kinds implemented but MISSING FROM THE ENUMERATION in \
             docs/features/orchestrator/execution-graph.md: {unlisted:?} — the \
             \"Implemented node kinds:\" paragraph is a CLOSED list and must name every \
             variant backticked (a bullet further down does not excuse the omission; see \
             this test's doc comment)"
        );

        // RULE 2, ADDITIONAL to rule 1 rather than an alternative to it: every kind added
        // since `Subgraph` also owns a bullet that says what it DOES.
        let undocumented: Vec<&str> = variants
            .iter()
            .copied()
            .filter(|&v| !GRANDFATHERED.contains(&v) && !has_own_bullet(v))
            .collect();
        assert!(
            undocumented.is_empty(),
            "node kinds implemented but not DOCUMENTED in docs/features/orchestrator/\
             execution-graph.md: {undocumented:?} — each needs its own \
             `> - **`Name {{ … }}`** — …` bullet (a mention in someone else's prose is not \
             documentation; see this test's doc comment)"
        );
    }

    /// Every `GateSpec` variant must be named where the feature doc ENUMERATES them.
    ///
    /// The sibling of `every_node_kind_is_documented_in_the_execution_graph_feature_doc`,
    /// and it exists because that test cannot see this: a `Loop`'s gate is not a
    /// `NodeKind`, so SP-6 s4 could add a third way for a loop to stop with the whole
    /// workspace green while the page still read "**`GateSpec`** is **`Pure(LoopGate)`**
    /// … or **`Agent { … }`**". That sentence is a CLOSED enumeration — it says what
    /// `GateSpec` *is* — so a variant it omits is a variant the page states does not
    /// exist, which is the same failure the node-kind guard was written for, one type
    /// away. It cost s1 a reader who concluded HITL was unavailable.
    ///
    /// Bounded to the enumeration itself rather than to the whole file, for that test's
    /// reason: `Human` occurs in this page's prose in several unrelated senses
    /// (`AwaitSignal`'s "a human answers", `HumanGate`'s bullet), and a bare
    /// `doc.contains` would have been GREEN before this slice wrote a word.
    ///
    /// **The bound is an explicit MARKER PAIR in the markdown, not a heuristic.** It was
    /// first written as "up to the next blank blockquote line", which the doc's own growth
    /// then stretched to a 3.8 KB span covering three further paragraphs about human loop
    /// gates — re-creating the `doc.contains` weakness the paragraph above rejects, since
    /// any one of those sentences mentioning `` `Human` `` would keep the guard green with
    /// the enumeration sentence silently emptied. A comment pair cannot drift that way, and
    /// it tells the next author writing in this blockquote which side of the line to write
    /// on.
    ///
    /// Only rule 1 (the enumeration) applies. There is no per-gate-kind bullet convention
    /// to hold a variant to — the gate kinds are documented inside the `Loop` paragraph,
    /// which is where an author reading about loops will be.
    #[test]
    fn every_gate_spec_variant_is_documented_in_the_execution_graph_feature_doc() {
        let src = include_str!("graph.rs");
        let body = src
            .split_once("pub enum GateSpec {")
            .expect("the enum is declared here")
            .1
            .split_once("\n}\n")
            .expect("the enum ends")
            .0;
        let variants: Vec<&str> = body
            .lines()
            .filter_map(|l| {
                let t = l.trim_start();
                // A variant line is four-space-indented and starts a `Name {` or `Name(`.
                if l.starts_with("    ") && !l.starts_with("     ") && !t.starts_with("//") {
                    t.split(|c: char| !c.is_alphanumeric())
                        .next()
                        .filter(|n| n.chars().next().is_some_and(char::is_uppercase))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            variants,
            vec!["Pure", "Agent", "AgentReasoning", "HumanOnce", "Human"],
            "the variant scrape broke, or a gate kind was added/renamed — update this \
             expectation together with the feature doc"
        );

        let doc = include_str!("../../../docs/features/orchestrator/execution-graph.md");
        // The enumeration, bounded by the marker pair the page carries for exactly this
        // purpose. Everything outside it in the same blockquote is about what a gate DOES,
        // not about which kinds exist — and only the markers keep that distinction from
        // eroding as the page grows.
        let enumeration = doc
            .split_once("<!-- gate-spec-enumeration -->")
            .expect("the feature doc still marks where the gate-kind enumeration starts")
            .1
            .split_once("<!-- /gate-spec-enumeration -->")
            .expect("…and where it ends")
            .0;
        assert!(
            enumeration.contains("**`GateSpec`** is"),
            "the markers must bracket the enumeration SENTENCE, not some other prose: \
             {enumeration}"
        );

        // A backticked name whose next character is non-alphanumeric, so `` `Pure(LoopGate)` ``
        // documents `Pure` while `` `HumanGate` `` — a DIFFERENT node kind this page also
        // discusses — does not document `Human`.
        let named = |v: &str| {
            let needle = format!("`{v}");
            enumeration.match_indices(&needle).any(|(i, m)| {
                enumeration[i + m.len()..]
                    .chars()
                    .next()
                    .is_some_and(|c| !c.is_alphanumeric() && c != '_')
            })
        };
        let unlisted: Vec<&str> = variants.iter().copied().filter(|v| !named(v)).collect();
        assert!(
            unlisted.is_empty(),
            "gate kinds implemented but MISSING FROM THE ENUMERATION in \
             docs/features/orchestrator/execution-graph.md: {unlisted:?} — the \
             \"**`GateSpec`** is …\" sentence says what a gate CAN be, so a kind it omits \
             is a kind the page states does not exist"
        );
    }
}
