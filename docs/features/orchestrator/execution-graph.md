---
title: Execution Graph
doctype: feature
module: orchestrator
status: partial
phase: 3
spec: SP-1, SP-3, SP-6
source: crates/orchestrator*
---

# Execution Graph

> **Status: Partial (Phase 3 · SP-1/3 · SP-6-4).** Design §10. Implemented node kinds:
> `ModelCall`, `Agent`, `Map`, `Consolidate`, **`Loop`** (leaf + graph bodies +
> gate-agent + **human gate**), **`Subgraph`**, **`Branch`**, **`Expand`** (runtime
> PlanDelta / planner-driven), **`AwaitSignal`** (SP-6 s1 — the HITL primitive) and
> **`HumanGate`** (SP-6 s2 — the typed menu over it).
> Typed `hard`/`soft` edges + `validate_dag` + the round-based ready-node
> scheduler are live.
>
> **`validate_dag` rules that apply to EVERY node kind** (SP-6 s1): an
> author-supplied node id, and any dep on one, may not contain **`/`** — that is the
> executor's node-path separator, so an id containing one is an ALIAS for some nested
> construct's generated id (`Subgraph("sg")`'s inner `gate` is `"sg/gate"`, and a
> top-level node literally named `sg/gate` used to validate beside it, so ONE
> `SignalReceived` completed both). The rule is purely syntactic, checks only what the
> author wrote — the executor's own `{map}/{i}`, `{loop}/{i}/__gate__`,
> `{expand}/__plan__` paths are generated after validation — and holds for runtime plans
> too, since `plan::feasible` validates through the same function.
> **And (SP-6 s4) an author-supplied node id may not BE one of the reserved segments
> `__plan__` / `__gate__` / `__select__`** (equality on the whole id, so `my__gate__` is
> fine). The separator ban alone was not enough: a `Loop`'s `Subgraph` body is namespaced
> under `"{loop}/{i}"`, so an inner node named `__gate__` lands on exactly that `Loop`'s
> own gate path with no separator written anywhere. Where the colliding node COMPLETES
> rather than waits, the gate went on to ask at an id already carrying `NodeCompleted` —
> which `torii` folds as terminal, so `run list-paused` omitted the node and
> `run gate decide` refused it, leaving the run paused on a question no operator surface
> could show or answer. **`Loop`** (SP-1 loop-node
> [`../../superpowers/specs/2026-08-10-sp1-loop-node-design.md`](../../superpowers/specs/2026-08-10-sp1-loop-node-design.md)
> + SP-3 slice 5 loops-of-graphs
> [`../../superpowers/specs/2026-08-14-sp3-coordinator-loops-of-graphs-design.md`](../../superpowers/specs/2026-08-14-sp3-coordinator-loops-of-graphs-design.md)):
> `NodeKind::Loop { body: LoopBody, input, gate: GateSpec, max_iters }` iterates
> `body` at path `"{loop}/{i}"` until the `gate` says Stop or `max_iters` is reached.
> **`LoopBody`** is a **leaf** (`ModelCall`/`Agent` — threads the iteration's output
> text into the next as input, the classic refine) or a **graph** body:
> **`Subgraph`** drives an authored DAG fresh each iteration (no thread — the gate
> decides stop) and **`Expand`** plans+executes each iteration, threading the whole
> iteration output into the next planning input (the **refine** that powers the
> coordinator).
> <!-- The CLOSED list of GateSpec variants lives between the two markers below, and
>      every_gate_spec_variant_is_documented_in_the_execution_graph_feature_doc
>      (orchestrator-core/src/graph.rs) asserts every implemented variant is named inside
>      them. Keep prose about what a gate DOES outside them: the guard was previously
>      bounded by a heuristic that grew to cover three later paragraphs, at which point a
>      passing mention of `Human` anywhere in them would have kept it green with the
>      sentence below silently emptied. -->
> <!-- gate-spec-enumeration -->
> **`GateSpec`** is **`Pure(LoopGate)`** (a deterministic predicate over
> the iteration output — recomputed on resume, no journaling; the leaf-body convergence
> path), **`Agent { agent, stop_when }`** — a **gate-agent** driven at the reserved
> `"{loop}/{i}/__gate__"` whose journaled answer feeds a pure `stop_when` predicate (the
> semantic Continue|Stop is an LLM decision, memoized ⇒ a resume replays it; graph bodies
> converge via the gate-agent, since a pure gate can't match a nested sink map) — or
> **`AgentReasoning { agent, stop_marker }`** (AG-8 #139), the same gate-agent
> drive where the stop verdict is `stop_marker` in the agent's reasoning text
> instead of a predicate — or
> **`Human { agent, menu }`** (SP-6 s4), where a PERSON picks from an enumerated
> `menu: Vec<LoopGateOption { name, stops }>` at that same reserved path, once per
> iteration, and the chosen option's `stops` is the decision (`true` converges, `false`
> runs another iteration subject to `max_iters`) — or
> **`HumanOnce { agent }`** (AG-8 #140), where a PERSON is asked ONCE, at the Loop's own
> id, for the free-text stop condition the loop re-evaluates against every iteration's
> output.
> <!-- /gate-spec-enumeration -->
> It journals
> `LoopGateAwaited{node,deadline,prompt,menu}` and pauses; a
> `LoopGateDecided{node,option,actor}` resumes it, and the drive that HONOURS that
> decision records a `LoopGateSettled{node,option}` so no later drive re-derives an
> already-settled gate against a clock that has since passed its deadline (all three new
> variants ⇒ `FORMAT_VERSION` stays 1). The `AgentRef` earns its place twice — the role's `system_prompt` and
> activated skills compose the question through the MODEL path's own prompt assembly
> (the iteration output arrives as `## Context`, truncated; the authored half fails
> loudly over its own cap), and its `backed_by: human { timeout }` is the SLA — which is
> why the variant takes a role rather than a bare question string. There is deliberately
> no `stop_when`: under a human backing a pure predicate is either inert or applied to a
> magic option-name vocabulary, where `TextContains("halt")` against a menu emitting
> `"stop"` silently yields a loop that runs to `max_iters`. Two rules diverge from the
> gate-agent on purpose. The **menu is DURABLE**: after the first ask every decision is
> validated against the JOURNALED menu, so editing the graph cannot retroactively change
> what an answer meant, and an option matching nothing in it fails loudly rather than
> defaulting either way. And the **deadline is read BEFORE the decision** — s2's
> ordering, inverting s3's — because "continue" authorizes another iteration of SPEND,
> which is an approval, so a late one must not sanction tokens the SLA said to stop
> waiting for. An **expired** gate FAILS the Loop rather than converging, **whether or
> not a decision was journaled**: the arm has not read the fold at that point and
> structurally cannot know, so its message names the DEADLINE and never "no decision".
> (This sentence said "expired UNDECIDED gate", which is the s3 ordering the whole rule
> exists to refuse — the one-line "fix" that makes the code match it is exactly what
> `a_decision_after_the_deadline_does_not_continue_the_loop` reddens on.) Converging
> instead is refused for its own reason: silence is not consent, and "silence means stop"
> would report SUCCESS with nobody asked.
> `validate_dag` rejects an empty menu, duplicate or empty option names, and a menu with
> no `stops: true` option — a loop that provably cannot converge however the human
> answers — at every depth it recurses into. The gate resolves no chain and never
> reaches the gateway, so it spends NOTHING, which matters more here than at any other
> human site: the decision being made *is* whether to spend more.
> **Operator surface (SP-6 s4, shipped):** `torii run gate decide <run> --node
> "{loop}/{i}/__gate__" --option <name>` — the same verb a `HumanGate` takes, validating
> the option and the deadline against the JOURNAL before appending anything and refusing
> `--note` (a loop gate's decision records none, so it could only be dropped); `run
> signal` and `run agent answer` each refuse the node naming the verb and the kind that
> would work; and `run list-paused` renders it as the FOURTH row shape — `options` and
> `question` both present, which is what tells a loop gate from the other three — leaving
> the listing once its decision has been HONOURED.
> Cap-without-Stop completes best-effort (`converged: false`) — never a bare fail
> (§10.3); a body/gate failure fails the Loop (naming the iteration), a body/gate pause
> pauses it. Resume replays completed iterations + gate decisions from the memo (zero
> re-spend) and stops at the same iteration. A loop-of-`Expand`s is bounded by the
> run-scoped expansion/node/depth caps (charged per iteration, seeded across resume).
> Output: `{ iterations, converged, output }`.
> **The coordinator** = `Loop{ body: Expand{planner}, gate: Agent{…} }` —
> plan→execute→gate→replan, native and resume-safe. Its budget backstop (AG-8 #143)
> is `budget_micro_usd`/`synthesis_reserve_micro_usd` on the `Loop`: once the run's
> money spend crosses budget minus reserve, iteration stops best-effort
> (`converged: false`) and exactly one finalize turn runs at `"{loop}/finalize"`.
> A failed iteration replans within the loop's own `iterations` bound (AG-8 #144):
> the next planner input carries the failure, and a loop whose every iteration
> failed fails with the last failure instead of completing silently. State is
> carried across iterations (AG-8 #145): every planner input is
> `{ original_input, previous_output, last_failure }` — the loop's original input
> (never dropped), the latest successful output, and the preceding failure.
> Iterations planned fresh by a journal-continuation drive run at a lower tier
> (AG-8 #146): `Executor::with_resume_chain` rewrites a resumed coordinator's
> produced `ModelCall`-chained nodes to the fallback chain before journaling,
> so the tier is stable across the seam; journaled iterations replay verbatim,
> and fresh runs never see the tier.
> **Deferred:** a timeout budget backstop, and Subgraph-body cross-iteration
> state (plan-scope blackboard).
>
> - **`Subgraph { graph }`** (SP-3 slice 1) — a node whose work is a nested DAG,
>   driven under the node's path (`{node}/…`) in the same run (namespaced ids ⇒ nested
>   effects nest via `effect_id`; resume replays inner nodes with no re-spend). Output
>   is the **sink map** (`{sink_id: output}` for each terminal node). A nested
>   failure/pause propagates to the node (`Failed`/`Paused`) and thus to the outer
>   scheduler. `validate_dag` recurses into nested graphs. Nesting depth is capped by
>   `Executor::with_max_depth` (default 8) → loud `GlobalCapExceeded`.
>   **Known limitation:** a fresh `run` returns the synthesized sink map under the
>   node's id, but a terminal re-`start` reconstructs `outputs` from the journal's
>   per-node `EffectRecorded` — the **namespaced inner nodes** (`{node}/…`), not the
>   sink map (which is never journaled). This fresh-vs-terminal asymmetry is shared
>   with `Map`/`Loop` synthesized outputs; captured, not fixed, in this slice.
>   **Deferred:** cross-boundary input/context (plan-scope blackboard),
>   Loop-over-Subgraph (slice 5), runtime `PlanDelta` (slice 3), node-count/expansion
>   caps (slice 3).
> - **`Branch { on, arms, default }`** (SP-3 slice 2) — a deterministic conditional:
>   tests predecessor `on`'s memoized output with a pure `BranchCond`
>   (`FieldEquals`/`FieldTrue`/`TextContains`, first match wins, required `default`) and
>   runs the selected arm as a nested graph under `{branch}/{label}/…` (reusing the
>   Subgraph machinery). The decision is recomputed on resume (no branch journaling);
>   only the selected arm runs. `on` must be a declared Hard dep (a failed `on`
>   cascade-skips the branch). Output = the selected arm's sink map; failure/pause
>   propagate like `Subgraph`. The output sink-map keys are the SELECTED arm's local
>   sink ids, so they vary by arm — a downstream consumer that needs a stable key
>   should give every arm a common sink node id (e.g. `result`).
> - **`Expand { input, planner }`** (SP-3 slices 3/4A/4B) — a node whose subgraph is
>   produced at **runtime** by a `Planner`, journaled as `PlanExpanded` and spliced under
>   the node's path (reconstructed on resume from the journal — the planner is **not**
>   re-invoked). `PlannerRef::{Injected, Agent, Select}` chooses the planner: an injected
>   trait, a journaled ReAct planner sub-run at `"{expand}/__plan__"`, or a
>   `PlannerSelector` that picks a `planning`-area agent for the goal (its pick journaled
>   as `PlannerSelected`). A pure `feasible` gate validates the plan (agent-refs, reserved
>   ids `__plan__`/`__gate__`/`__select__`, DAG, node count) before splicing; run-scoped
>   `max_expansions`/`max_nodes`/`max_depth` caps backstop self-DoS (a breach is a hard
>   `GlobalCapExceeded`). Output = the spliced subgraph's sink map; failure/pause propagate
>   like `Subgraph`.
> - **`AwaitSignal { timeout: Option<Duration> }`** (SP-6 s1) — the **HITL primitive**: a
>   node that PAUSES until an external signal arrives, with an optional deadline that
>   **fails** it. `HumanGate` (s2, landed) and **human-as-Agent (s3, landed —
>   `AgentBacking::Human` on an `AgentDefinition`, so a `NodeKind::Agent` whose `AgentRef`
>   resolves to a human-backed role waits instead of calling a model; legal ONLY as a
>   top-level `Agent` node)** are the typed wrappers over it. That position rule is about
>   the NODE KIND, not about the role: since SP-6 s4 a human-backed role has a second legal
>   use site, as the `agent` of a `GateSpec::Human` (above), where it supplies the loop
>   gate's question and its SLA — and where a MODEL-backed role is refused loudly, the
>   mirror of the same rule. A
>   three-way fold read over two node-keyed journal events (`SignalAwaited{node,deadline}`
>   · `SignalReceived{node,payload}`, both new variants ⇒ `FORMAT_VERSION` stays 1),
>   **preceded by a terminal check**: a folded `NodeFailed` for this node returns `Failed`
>   unconditionally, so a signal arriving after the deadline can never resurrect an expired
>   gate. Otherwise: *signal folded* ⇒ `Completed(payload)`, never re-asks; *nothing
>   recorded* ⇒ journal `SignalAwaited` + pause on the deadline; *deadline recorded and
>   `now >= deadline`* ⇒ `NodeFailed`, loud; *deadline recorded and `now < deadline`* ⇒
>   re-pause on the **same absolute instant**. The deadline is journaled rather than
>   recomputed because `now + timeout` per execution means every resume pushes it forward —
>   a run force-woken every ten minutes with a one-hour timeout never expires. Signals fold
>   **last-wins** (an operator can correct a decision) and deadlines **first-wins**
>   (overwriting IS the never-expires bug). `validate_dag` rejects a non-positive timeout
>   and one over **`MAX_AWAIT_SIGNAL_TIMEOUT`** (100 Julian years) — `DateTime<Utc>` stops
>   at year 262143 while `chrono::Duration` reaches ~292 million, so an unbounded timeout
>   PANICKED the executor on `now + timeout`; longer than a century is not a deadline, it is
>   `None`. Operator surface: **`torii run signal <run> --node <id> (--payload | --payload-file)`**;
>   `torii run list-paused` names every awaiting node and its deadline.
> - **`HumanGate { options, timeout }`** (SP-6 s2) — the TYPED layer over `AwaitSignal`: a
>   human picks one of an enumerated menu, and each `GateOption` declares its own
>   `GateOutcome` — `Complete` (the decision becomes the node's output, dependents run)
>   or `Fail` (`NodeFailed`, hard-edge dependents cascade-skip). Output on `Complete` is
>   `{"decision","actor","note"}`, which `BranchCond::FieldEquals("decision", …)` matches
>   directly, so `Branch` is reused unchanged. **`actor` is ATTRIBUTION, not
>   AUTHENTICATION**: it is whatever string the caller supplied (`--as`, defaulting to
>   `$USER`), so it records who *claimed* to decide, and it must NOT be branched on as an
>   access control — nothing rejects `FieldEquals("actor", "alice")`, because the
>   exhaustiveness rule below filters arms on `field == "decision"` only, so an actor-keyed
>   arm validates silently and an author could believe they had written two-person
>   sign-off. The MENU IS DURABLE: `GateAwaited` journals
>   the options the human was actually shown, so editing the graph cannot retroactively
>   change what their answer meant. Answerable ONLY by `GateDecided` — a raw
>   `SignalReceived` on a gate is ignored. A recorded deadline is checked BEFORE any
>   decision is read, so a decision that lands late cannot approve an expired gate (its
>   accepted cost: a decision delivered inside the SLA is discarded if no drive folds it
>   before the deadline). `validate_dag` rejects an empty menu, duplicate
>   or empty option names, a menu with no `Complete` option (a guaranteed dead end), and
>   the same timeout bounds as `AwaitSignal` — plus **conditional exhaustiveness**: when a
>   `Branch.on` names a `HumanGate`, that Branch's arms must cover every `Complete` option
>   and may name no option the gate does not declare. `Fail` options are exempt (a failing
>   option never produces an output for a `Branch` to switch on) and a gate with NO
>   `Branch` is legal — the rule fires only on the coupling. It is the only rule in this
>   slice that rejects a graph whose `HumanGate` is itself correct. Operator surface:
>   `torii run gate approve|reject|decide`; `torii run list-paused` renders each gate's
>   menu (`gate: ship|hold`) beside its deadline.

A hierarchical, runtime-expandable graph. Node kinds: `Agent`, `Tool`, `Loop`,
`Subgraph`, `Branch`, `Map`, `Consolidate`, `HumanGate`. Edges are typed
**hard** (cascade-skip) vs **soft** (tolerate absence); `Map`/`Consolidate`
carry a completion policy (`fail_fast | best_effort | quorum`). A planner node
can emit a `PlanDelta` subgraph spliced in at runtime (journaled).

## Scenarios

```gherkin
Feature: Execution graph
  Scenario: Soft-edge partial failure still consolidates
    Given a Map of 5 searches over soft edges with quorum(min=3)
    And 2 searches fail
    Then Consolidate runs on the 3 successes and records a failure manifest

  Scenario: Hard-edge failure cascade-skips dependents
    Given node B depends on node A via a hard edge
    And A fails
    Then B is skipped

  Scenario: A loop of a subgraph repeats until its gate says stop
    Given a Loop over a Subgraph with a gate returning Continue then Stop
    Then the subgraph runs twice and the loop exits

  Scenario: Runtime PlanDelta is journaled and replays identically
    Given a planner node emits a subgraph
    Then PlanExpanded is journaled and resume reconstructs the same graph
```

## Notes

- Design intent: budget is the primary loop backstop, `max_iters` secondary. The
  budget shipped with AG-8 #143 (`budget_micro_usd` + `synthesis_reserve_micro_usd`
  on the `Loop`, with the finalize turn); `max_iters` stays the count backstop.
  On exhaustion
  a Loop finalizes best-effort (`converged: false`) rather than failing bare
  (design §10.3). The budget/timeout backstop + reserved-synthesis-budget are
  deferred.
