//! Plan types + the pure validator (SP-3 slice 4A). A planner emits a
//! `PlannedGraph` (the executable `Graph` + a `NodePlan` metadata side-map);
//! `parse_plan` + `feasible` are the deterministic gate used both by the planner's
//! `validate_plan` tool and by `run_expand` before journaling `PlanExpanded`.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::graph::{GateSpec, Graph, LoopBody, MapBody, NodeKind};
use crate::ids::NodeId;
use crate::registry::Registry;

/// Path segment reserved for the planner sub-run (`"{expand}/__plan__"`); a plan
/// node may not use it as its id (would collide once namespaced).
pub const RESERVED_PLAN_ID: &str = "__plan__";

/// Path segment reserved for a Loop's gate-agent (`"{loop}/{i}/__gate__"`); a plan
/// node may not use it as its id (an Expand-body plan node would namespace to the
/// gate path and collide). Reserved for all plans (harmless for gate-less top-level
/// Expands) so `feasible` needs no path context.
pub const RESERVED_GATE_ID: &str = "__gate__";

/// Human-meaningful plan metadata for one node (viz + tracking + declared needs).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct NodePlan {
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub needs: NodeNeeds,
}

/// A node's declared requirements — doubles as its planner-selected activation set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct NodeNeeds {
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub agents: Vec<String>,
    #[serde(default)]
    pub self_discover: bool,
}

/// What a planner emits: the executable graph + its per-node metadata (local ids).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedGraph {
    pub graph: Graph,
    #[serde(default)]
    pub node_plans: HashMap<NodeId, NodePlan>,
}

/// A feasibility/parse error over a produced plan.
#[derive(Debug, Clone, PartialEq)]
pub enum PlanError {
    Parse(String),
    Structural(String),
    UnknownAgent(String),
    UnknownSkill(String),
    UnknownTool(String),
    ReservedNodeId(String),
    TooManyNodes { count: usize, limit: usize },
}

/// Parse planner output JSON into a `PlannedGraph`.
pub fn parse_plan(text: &str) -> Result<PlannedGraph, PlanError> {
    serde_json::from_str(text).map_err(|e| PlanError::Parse(e.to_string()))
}

/// Recursively check every agent ref against the registry: top-level `Agent`
/// nodes, the `MapBody::Agent` body of `Map`/`Consolidate` nodes, a `Loop`'s
/// `LoopBody::Agent` body and its `GateSpec::Agent`/`GateSpec::Human` GATE (and,
/// descending, a `LoopBody::Subgraph` body's graph), and — mirroring `validate_dag`'s
/// recursion — the same inside every `Subgraph`'s graph and every `Branch`'s
/// arm/`default` graphs. An unknown agent anywhere must fail feasibility, not only at
/// splice time (where it would `?`-propagate as a fatal, non-resumable hard halt).
/// `Expand` (top-level or a `LoopBody::Expand` body) has no static nested graph (its
/// plan is produced at runtime), so it is not recursed into. Accumulates into `errs`
/// (all errors, no short-circuit).
fn check_agent_refs(graph: &Graph, registry: &Registry, errs: &mut Vec<PlanError>) {
    for n in &graph.nodes {
        match &n.kind {
            NodeKind::Agent { agent, .. } => {
                if registry.agent(&agent.0).is_none() {
                    errs.push(PlanError::UnknownAgent(agent.0.clone()));
                }
            }
            NodeKind::Map { body, .. } | NodeKind::Consolidate { body, .. } => {
                if let MapBody::Agent(agent) = body
                    && registry.agent(&agent.0).is_none()
                {
                    errs.push(PlanError::UnknownAgent(agent.0.clone()));
                }
            }
            NodeKind::Loop { body, gate, .. } => {
                match body {
                    LoopBody::Agent(agent) => {
                        if registry.agent(&agent.0).is_none() {
                            errs.push(PlanError::UnknownAgent(agent.0.clone()));
                        }
                    }
                    // A `Subgraph` body has a static nested graph — recurse (mirrors the
                    // top-level `Subgraph` node). `ModelCall`/`Expand` have no static
                    // agent ref to resolve here (`Expand`'s plan is checked at splice).
                    LoopBody::Subgraph(g) => check_agent_refs(g, registry, errs),
                    LoopBody::ModelCall { .. } | LoopBody::Expand { .. } => {}
                }
                // The GATE names an agent too, and until the SP-6 s4 Task 2 review this
                // arm bound only `body`, so neither variant's ref was resolved. The cost
                // was not a worse message: an untrusted `Expand` planner could splice
                // `Loop { gate: … agent: "ghost" }`, `feasible` accepted it, iteration 0
                // spent a full body's tokens, and only then did `drive_agent` surface
                // `UnknownAgent` through `?` — the fatal, non-resumable halt this whole
                // function exists to pre-empt. `GateSpec::Human` is checked identically:
                // a human gate resolves its `AgentRef` for the QUESTION (the role's
                // `system_prompt`) exactly as an agent gate does for the answerer, so an
                // unresolvable ref is just as fatal there.
                //
                // EXISTENCE only. Whether the ref's BACKING suits the variant stays with
                // the executor: a human-backed role reached through `GateSpec::Agent` is
                // already refused there, loudly and journaled (`drive_agent`'s
                // `non_top_level_sites` rule), and the mirror rule — a model-backed role
                // under `GateSpec::Human` — arrives with the arm itself in s4. Both facts
                // are readable from the `&Registry` this function already holds, so the
                // temptation to check them here is real. The reason not to is that the
                // runtime must enforce them ANYWAY: `feasible` runs over planner output,
                // while a hand-authored graph reaches the executor through
                // `Executor::start` / `torii run submit`, which validate the GRAPH and
                // never call this function. A copy here would guard the one path that is
                // already guarded, and drift from the copy that guards both.
                match gate {
                    GateSpec::Agent { agent, .. }
                    | GateSpec::AgentReasoning { agent, .. }
                    | GateSpec::Human { agent, .. }
                    | GateSpec::HumanOnce { agent, .. } => {
                        if registry.agent(&agent.0).is_none() {
                            errs.push(PlanError::UnknownAgent(agent.0.clone()));
                        }
                    }
                    GateSpec::Pure(_) => {}
                }
            }
            NodeKind::Subgraph { graph } => check_agent_refs(graph, registry, errs),
            NodeKind::Branch { arms, default, .. } => {
                for (_, g) in arms {
                    check_agent_refs(g, registry, errs);
                }
                check_agent_refs(default, registry, errs);
            }
            _ => {}
        }
    }
}

/// Recursively reject a node id that IS one of the executor's reserved path segments —
/// `__plan__` (planner sub-run), `__gate__` (a `Loop`'s gate) or `__select__` (a planner
/// selector's spend).
///
/// **It recurses, and until the SP-6 s4 whole-slice review it did not.** The walk saw
/// `plan.graph.nodes` alone, on the recorded reasoning that "nested ids namespace deeper
/// under their parent path and can't collide". That is true of `__plan__` and
/// `__select__`, which live under an `Expand` (no static body for a plan node to sit in),
/// and FALSE of `__gate__`: a `Loop`'s `Subgraph` body is namespaced under
/// `"{loop}/{i}"`, so a plan node named `__gate__` in that body lands on exactly the
/// path that `Loop`'s own gate uses. Four places in s4 asserted the opposite — that a
/// planner therefore could not emit the segment — and `feasible` measured `Ok(())` on
/// `Loop { body: Subgraph([__gate__]), gate: Human }`.
///
/// The nesting set mirrors [`check_agent_refs`] exactly, and for the same reason: those
/// are the graphs this function can see statically. An `Expand` body's plan is produced
/// at runtime and is checked by its own `feasible` call at splice time.
///
/// `Graph::validate_dag`'s block 1c refuses the same shape structurally, so this walk is
/// not the only guard. It is still owed: `validate_dag` returns one `InvalidGraph` string,
/// while `ValidatePlan` hands a planner the typed `ReservedNodeId(id)` it can act on.
fn check_reserved_ids(graph: &Graph, errs: &mut Vec<PlanError>) {
    for n in &graph.nodes {
        if n.id.0 == RESERVED_PLAN_ID
            || n.id.0 == RESERVED_GATE_ID
            || n.id.0 == crate::planner::RESERVED_SELECT_ID
        {
            errs.push(PlanError::ReservedNodeId(n.id.0.clone()));
        }
        match &n.kind {
            NodeKind::Subgraph { graph } => check_reserved_ids(graph, errs),
            NodeKind::Loop {
                body: LoopBody::Subgraph(g),
                ..
            } => check_reserved_ids(g, errs),
            NodeKind::Branch { arms, default, .. } => {
                for (_, g) in arms {
                    check_reserved_ids(g, errs);
                }
                check_reserved_ids(default, errs);
            }
            _ => {}
        }
    }
}

/// Pure feasibility: structure (validate_dag) + registry-resolvable agent refs
/// (top-level `Agent` nodes, the `Map`/`Consolidate` `MapBody::Agent` bodies, a
/// `Loop`'s `LoopBody::Agent` body and its `GateSpec::Agent`/`GateSpec::Human` gate,
/// and recursively through nested `Subgraph`/`Branch` graphs plus a
/// `LoopBody::Subgraph` body) + each `NodePlan.needs` (agents/skills/tools) +
/// reserved-id (recursively — see `check_reserved_ids`) + node-count. Returns ALL
/// errors.
pub fn feasible(
    plan: &PlannedGraph,
    registry: &Registry,
    max_nodes: usize,
) -> Result<(), Vec<PlanError>> {
    let mut errs = Vec::new();

    if let Err(e) = plan.graph.validate_dag() {
        errs.push(PlanError::Structural(e.to_string()));
    }
    if plan.graph.nodes.len() > max_nodes {
        errs.push(PlanError::TooManyNodes {
            count: plan.graph.nodes.len(),
            limit: max_nodes,
        });
    }
    // Reserved ids, at EVERY depth this function can see — see `check_reserved_ids`.
    check_reserved_ids(&plan.graph, &mut errs);
    // Agent refs, recursing into nested Subgraph/Branch graphs.
    check_agent_refs(&plan.graph, registry, &mut errs);
    for np in plan.node_plans.values() {
        for a in &np.needs.agents {
            if registry.agent(a).is_none() {
                errs.push(PlanError::UnknownAgent(a.clone()));
            }
        }
        for s in &np.needs.skills {
            if registry.skill(s).is_none() {
                errs.push(PlanError::UnknownSkill(s.clone()));
            }
        }
        for t in &np.needs.tools {
            if registry.tool(t).is_none() {
                errs.push(PlanError::UnknownTool(t.clone()));
            }
        }
    }

    // Stable, process-independent error order — `ValidatePlan` is a Pure tool, so
    // its `{errors}` output must be deterministic (the node_plans HashMap and any
    // other accumulation source iterate in arbitrary order). `PlanError` has no
    // `Ord`; the debug-string key is a pragmatic total order over every variant.
    errs.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
    if errs.is_empty() { Ok(()) } else { Err(errs) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effect::EffectClass;
    use crate::graph::{
        Aggregation, BranchCond, Dep, GateSpec, Graph, LoopBody, LoopGate, LoopGateOption, MapBody,
        Node, NodeKind,
    };
    use crate::registry::{
        Activation, AgentBacking, AgentDefinition, AgentRef, Permissions, Registry, SkillDef,
        ToolSpec,
    };
    use std::collections::HashMap;

    fn agent_reg() -> Registry {
        Registry::default().with_agent(AgentDefinition {
            default_planner: false,
            tool_limits: Default::default(),
            confirm_tools: Vec::new(),
            confirm_timeout: None,
            escalate_to: None,
            name: "researcher".into(),
            area: "research".into(),
            kind: "reasoning".into(),
            chain: Some("research.bulk".into()),
            chains: HashMap::new(),
            grants: HashMap::new(),
            tools: vec![],
            skills: vec![],
            system_prompt: "r".into(),
            backed_by: AgentBacking::Model,
            min_output_tokens: None,
        })
    }
    fn mc(id: &str, dep: Option<&str>) -> Node {
        Node {
            id: NodeId(id.into()),
            kind: NodeKind::ModelCall {
                chain: "research.bulk".into(),
                payload: serde_json::json!({}),
            },
            deps: dep.map(|d| vec![Dep::hard(d)]).unwrap_or_default(),
        }
    }

    #[test]
    fn parse_plan_roundtrips_a_planned_graph() {
        let text = r#"{"graph":{"nodes":[{"id":"n1","kind":{"ModelCall":{"chain":"research.bulk","payload":{}}},"deps":[]}]},"node_plans":{"n1":{"label":"do it"}}}"#;
        let plan = parse_plan(text).expect("parses");
        assert_eq!(plan.graph.nodes.len(), 1);
        assert_eq!(plan.node_plans[&NodeId("n1".into())].label, "do it");
    }

    #[test]
    fn parse_plan_without_node_plans_defaults_empty() {
        let text = r#"{"graph":{"nodes":[]}}"#;
        let plan = parse_plan(text).expect("parses");
        assert!(plan.node_plans.is_empty());
    }

    #[test]
    fn parse_plan_rejects_malformed_json() {
        assert!(matches!(parse_plan("not json"), Err(PlanError::Parse(_))));
    }

    #[test]
    fn feasible_accepts_a_clean_plan() {
        let plan = PlannedGraph {
            graph: Graph {
                nodes: vec![mc("n1", None)],
            },
            node_plans: HashMap::new(),
        };
        assert!(feasible(&plan, &agent_reg(), 512).is_ok());
    }

    #[test]
    fn feasible_reports_all_error_classes() {
        // dangling agent (via NodePlan.needs), reserved id, cycle, over-cap.
        let mut node_plans = HashMap::new();
        node_plans.insert(
            NodeId("n1".into()),
            NodePlan {
                label: "x".into(),
                description: None,
                needs: NodeNeeds {
                    agents: vec!["ghost".into()],
                    ..Default::default()
                },
            },
        );
        let plan = PlannedGraph {
            graph: Graph {
                nodes: vec![
                    Node {
                        id: NodeId("__plan__".into()),
                        kind: mc("z", None).kind,
                        deps: vec![],
                    },
                    mc("n1", None),
                ],
            },
            node_plans,
        };
        let errs = feasible(&plan, &agent_reg(), 1).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| matches!(e, PlanError::UnknownAgent(a) if a == "ghost"))
        );
        assert!(
            errs.iter()
                .any(|e| matches!(e, PlanError::ReservedNodeId(_)))
        );
        assert!(
            errs.iter()
                .any(|e| matches!(e, PlanError::TooManyNodes { .. }))
        );
    }

    #[test]
    fn feasible_reports_a_reserved_gate_id() {
        // An untrusted Expand-body planner emitting a node id `"__gate__"` would
        // namespace to `"{loop}/{i}/__gate__"` and collide with the gate-agent path
        // (same effect_id → a later resume dies with DeterminismViolation). `feasible`
        // must reject it, exactly like the reserved `"__plan__"` segment.
        let plan = PlannedGraph {
            graph: Graph {
                nodes: vec![Node {
                    id: NodeId("__gate__".into()),
                    kind: mc("z", None).kind,
                    deps: vec![],
                }],
            },
            node_plans: HashMap::new(),
        };
        let errs = feasible(&plan, &agent_reg(), 512).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| matches!(e, PlanError::ReservedNodeId(id) if id == "__gate__"))
        );
    }

    #[test]
    fn feasible_reports_a_reserved_select_id() {
        // The third reserved segment. A selector's own model call is journaled under
        // `"{expand}/__select__"` so its spend reaches the ledger; an untrusted planner
        // emitting a node id `"__select__"` namespaces to exactly that path, collides
        // on effect_id, and kills the next resume with DeterminismViolation — the same
        // defect the s5 review found for `"__gate__"`.
        let plan = PlannedGraph {
            graph: Graph {
                nodes: vec![Node {
                    id: NodeId("__select__".into()),
                    kind: mc("z", None).kind,
                    deps: vec![],
                }],
            },
            node_plans: HashMap::new(),
        };
        let errs = feasible(&plan, &agent_reg(), 512).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| matches!(e, PlanError::ReservedNodeId(id) if id == "__select__"))
        );
    }

    /// **SP-6 s4 whole-slice review, Minor.** The reserved-id walk used to see
    /// `plan.graph.nodes` and nothing else, on the reasoning that "nested ids namespace
    /// deeper under their parent path and can't collide". That reasoning holds for
    /// `__plan__` and `__select__` and is FALSE for `__gate__`: a `Loop`'s `Subgraph`
    /// body namespaces under `"{loop}/{i}"`, so a plan node named `__gate__` in that body
    /// lands on exactly the gate's own path.
    ///
    /// Four places in the s4 slice asserted the opposite — that `feasible` reserves the
    /// segment, so a planner cannot emit it. Measured before the fix:
    /// `feasible(Loop { body: Subgraph([__gate__]), gate: Human }) == Ok(())`.
    ///
    /// Both errors are expected and both are asserted: `validate_dag`'s block 1c refuses
    /// the graph structurally at every depth, and this walk names the id in the typed
    /// `ReservedNodeId` variant the `ValidatePlan` tool reports back to the planner. The
    /// structural one alone would leave a planner reading "invalid graph" with no id.
    #[test]
    fn feasible_reports_a_reserved_gate_id_nested_in_a_loop_body() {
        let inner = Graph {
            nodes: vec![Node {
                id: NodeId(RESERVED_GATE_ID.into()),
                kind: mc("z", None).kind,
                deps: vec![],
            }],
        };
        let plan = PlannedGraph {
            graph: Graph {
                nodes: vec![Node {
                    id: NodeId("lp".into()),
                    kind: NodeKind::Loop {
                        body: LoopBody::Subgraph(Box::new(inner)),
                        input: serde_json::json!({}),
                        gate: GateSpec::Human {
                            agent: AgentRef("researcher".into()),
                            menu: vec![LoopGateOption {
                                name: "ship".into(),
                                stops: true,
                            }],
                            approvers: None,
                        },
                        max_iters: 3,
                        budget_micro_usd: None,
                        synthesis_reserve_micro_usd: None,
                    },
                    deps: vec![],
                }],
            },
            node_plans: HashMap::new(),
        };
        let errs = feasible(&plan, &agent_reg(), 512).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| matches!(e, PlanError::ReservedNodeId(id) if id == RESERVED_GATE_ID)),
            "the nested reserved id must be named, not merely refused: {errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| matches!(e, PlanError::Structural(m) if m.contains(RESERVED_GATE_ID))),
            "…and `validate_dag`'s own block 1c refuses it too: {errs:?}"
        );
    }

    /// The same walk through the other two nestings it now recurses into — a `Subgraph`
    /// node's graph and a `Branch`'s arm — so the recursion is pinned at every site
    /// `check_agent_refs` reaches rather than only at the one that motivated it.
    #[test]
    fn feasible_reports_a_reserved_id_nested_in_a_subgraph_or_a_branch_arm() {
        let offender = || Graph {
            nodes: vec![Node {
                id: NodeId(RESERVED_GATE_ID.into()),
                kind: mc("z", None).kind,
                deps: vec![],
            }],
        };
        let named = |graph: Graph, what: &str| {
            let plan = PlannedGraph {
                graph,
                node_plans: HashMap::new(),
            };
            let errs = feasible(&plan, &agent_reg(), 512).unwrap_err();
            assert!(
                errs.iter()
                    .any(|e| matches!(e, PlanError::ReservedNodeId(id) if id == RESERVED_GATE_ID)),
                "{what}: {errs:?}"
            );
        };

        named(
            Graph {
                nodes: vec![Node {
                    id: NodeId("sg".into()),
                    kind: NodeKind::Subgraph {
                        graph: Box::new(offender()),
                    },
                    deps: vec![],
                }],
            },
            "nested in a Subgraph",
        );
        named(
            Graph {
                nodes: vec![
                    mc("on", None),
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
        named(
            Graph {
                nodes: vec![
                    mc("on", None),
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

    #[test]
    fn feasible_reports_a_structural_cycle() {
        let plan = PlannedGraph {
            graph: Graph {
                nodes: vec![mc("a", Some("b")), mc("b", Some("a"))],
            },
            node_plans: HashMap::new(),
        };
        let errs = feasible(&plan, &agent_reg(), 512).unwrap_err();
        assert!(errs.iter().any(|e| matches!(e, PlanError::Structural(_))));
    }

    /// An `Agent` node (used only inside nested graphs here) naming `agent`.
    fn agent_node(id: &str, agent: &str) -> Node {
        Node {
            id: NodeId(id.into()),
            kind: NodeKind::Agent {
                agent: AgentRef(agent.into()),
                input: serde_json::json!({}),
                phase: None,
                approvers: None,
            },
            deps: vec![],
        }
    }
    fn a_tool(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: None,
            input_schema: serde_json::json!({}),
            effect_class: EffectClass::Pure,
            ttl_secs: None,
            source: None,
            permissions: Permissions::default(),
            activation: Activation::default(),
            credentials: vec![],
            llm_retry_on_failure: false,
        }
    }

    #[test]
    fn feasible_reports_unknown_skill_and_tool_in_needs() {
        // node_plans[*].needs references an unregistered skill AND tool.
        let mut node_plans = HashMap::new();
        node_plans.insert(
            NodeId("n1".into()),
            NodePlan {
                label: "x".into(),
                description: None,
                needs: NodeNeeds {
                    skills: vec!["ghost_skill".into()],
                    tools: vec!["ghost_tool".into()],
                    ..Default::default()
                },
            },
        );
        let plan = PlannedGraph {
            graph: Graph {
                nodes: vec![mc("n1", None)],
            },
            node_plans,
        };
        let errs = feasible(&plan, &agent_reg(), 512).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| matches!(e, PlanError::UnknownSkill(s) if s == "ghost_skill"))
        );
        assert!(
            errs.iter()
                .any(|e| matches!(e, PlanError::UnknownTool(t) if t == "ghost_tool"))
        );
    }

    #[test]
    fn feasible_accepts_needs_referencing_registered_skill_and_tool() {
        // Positive path: needs resolve against a registry holding the skill + tool.
        let reg = agent_reg()
            .with_skill(SkillDef {
                name: "concise".into(),
                description: None,
                body: "b".into(),
                activation: Activation::default(),
            })
            .with_tool(a_tool("calc"));
        let mut node_plans = HashMap::new();
        node_plans.insert(
            NodeId("n1".into()),
            NodePlan {
                label: "x".into(),
                description: None,
                needs: NodeNeeds {
                    skills: vec!["concise".into()],
                    tools: vec!["calc".into()],
                    ..Default::default()
                },
            },
        );
        let plan = PlannedGraph {
            graph: Graph {
                nodes: vec![mc("n1", None)],
            },
            node_plans,
        };
        assert!(feasible(&plan, &reg, 512).is_ok());
    }

    #[test]
    fn feasible_error_order_is_deterministic() {
        // Two unknown-agent needs (accumulated by iterating a HashMap) must render
        // in a stable order across repeated calls — the Pure-tool determinism prop.
        let mut node_plans = HashMap::new();
        node_plans.insert(
            NodeId("n1".into()),
            NodePlan {
                label: "x".into(),
                description: None,
                needs: NodeNeeds {
                    agents: vec!["ghost_a".into(), "ghost_b".into()],
                    ..Default::default()
                },
            },
        );
        let plan = PlannedGraph {
            graph: Graph {
                nodes: vec![mc("n1", None)],
            },
            node_plans,
        };
        let first = feasible(&plan, &agent_reg(), 512).unwrap_err();
        for _ in 0..8 {
            assert_eq!(feasible(&plan, &agent_reg(), 512).unwrap_err(), first);
        }
    }

    #[test]
    fn feasible_recurses_agent_ref_check_into_nested_subgraph() {
        // A nested Subgraph's Agent{agent:"ghost"} must be caught (not only at runtime).
        let inner = Graph {
            nodes: vec![agent_node("a", "ghost")],
        };
        let plan = PlannedGraph {
            graph: Graph {
                nodes: vec![Node {
                    id: NodeId("s".into()),
                    kind: NodeKind::Subgraph {
                        graph: Box::new(inner),
                    },
                    deps: vec![],
                }],
            },
            node_plans: HashMap::new(),
        };
        let errs = feasible(&plan, &agent_reg(), 512).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| matches!(e, PlanError::UnknownAgent(a) if a == "ghost"))
        );
    }

    #[test]
    fn feasible_reports_unknown_agent_in_a_map_body() {
        // A `Map` (also `Consolidate`/`Loop`) carries its agent in `body`, not as a
        // top-level `Agent` node — an unknown one must still be caught pre-splice.
        let plan = PlannedGraph {
            graph: Graph {
                nodes: vec![Node {
                    id: NodeId("m".into()),
                    kind: NodeKind::Map {
                        body: MapBody::Agent(AgentRef("ghost".into())),
                        over: vec![serde_json::json!({})],
                        concurrency: 1,
                        aggregation: Aggregation::BestEffort,
                    },
                    deps: vec![],
                }],
            },
            node_plans: HashMap::new(),
        };
        let errs = feasible(&plan, &agent_reg(), 512).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| matches!(e, PlanError::UnknownAgent(a) if a == "ghost"))
        );
    }

    #[test]
    fn feasible_recurses_agent_ref_check_into_branch_arms_and_default() {
        // Both a Branch arm graph AND its default graph are descended into.
        let arm = Graph {
            nodes: vec![agent_node("arm", "ghost_arm")],
        };
        let default = Graph {
            nodes: vec![agent_node("def", "ghost_default")],
        };
        // validate_dag requires the Branch to Hard-depend on its `on` predecessor.
        let plan = PlannedGraph {
            graph: Graph {
                nodes: vec![
                    mc("p", None),
                    Node {
                        id: NodeId("b".into()),
                        kind: NodeKind::Branch {
                            on: NodeId("p".into()),
                            arms: vec![(BranchCond::FieldTrue("go".into()), arm)],
                            default,
                        },
                        deps: vec![Dep::hard("p")],
                    },
                ],
            },
            node_plans: HashMap::new(),
        };
        let errs = feasible(&plan, &agent_reg(), 512).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| matches!(e, PlanError::UnknownAgent(a) if a == "ghost_arm"))
        );
        assert!(
            errs.iter()
                .any(|e| matches!(e, PlanError::UnknownAgent(a) if a == "ghost_default"))
        );
    }

    /// **SP-6 s4 Task 2 review, Minor.** A `Loop`'s GATE names an agent too, and until
    /// this test `check_agent_refs` bound only `body` — so neither `GateSpec::Agent`'s
    /// nor `GateSpec::Human`'s ref was resolved here.
    ///
    /// The cost is not "an error with a worse message". An untrusted `Expand` planner can
    /// splice `Loop { gate: … agent: "ghost" }`; `feasible` accepted it, so iteration 0
    /// ran — a full body's tokens — and only then did `drive_agent` surface
    /// `OrchestratorError::UnknownAgent` through `?`, i.e. as a fatal, non-resumable hard
    /// halt rather than a pre-splice refusal. Every other agent-bearing position in this
    /// file is checked before that spend; the gate is now one of them.
    ///
    /// Both variants, because they are separate fields on separate arms: a check written
    /// for one does not reach the other, which is exactly how `Human` arrived beside an
    /// already-unchecked `Agent`.
    #[test]
    fn feasible_reports_an_unknown_agent_in_a_loop_gate() {
        let gated = |gate: GateSpec| PlannedGraph {
            graph: Graph {
                nodes: vec![Node {
                    id: NodeId("lp".into()),
                    kind: NodeKind::Loop {
                        // A `ModelCall` body, so the only agent ref in the graph is the
                        // gate's — an `UnknownAgent` here can have no other source.
                        body: LoopBody::ModelCall {
                            chain: "research.bulk".into(),
                        },
                        input: serde_json::json!({}),
                        gate,
                        max_iters: 3,
                        budget_micro_usd: None,
                        synthesis_reserve_micro_usd: None,
                    },
                    deps: vec![],
                }],
            },
            node_plans: HashMap::new(),
        };
        let names = |errs: &[PlanError]| {
            errs.iter()
                .filter_map(|e| match e {
                    PlanError::UnknownAgent(a) => Some(a.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        let errs = feasible(
            &gated(GateSpec::Agent {
                agent: AgentRef("ghost_gate".into()),
                stop_when: LoopGate::TextContains("DONE".into()),
            }),
            &agent_reg(),
            512,
        )
        .unwrap_err();
        assert!(
            names(&errs).iter().any(|a| a == "ghost_gate"),
            "GateSpec::Agent's ref must be resolved: {errs:?}"
        );

        let errs = feasible(
            &gated(GateSpec::Human {
                agent: AgentRef("ghost_human".into()),
                // A well-formed menu, so `validate_dag` has nothing to say and the only
                // error left is the one under test.
                menu: vec![LoopGateOption {
                    name: "done".into(),
                    stops: true,
                }],
                approvers: None,
            }),
            &agent_reg(),
            512,
        )
        .unwrap_err();
        assert_eq!(
            names(&errs),
            vec!["ghost_human".to_string()],
            "GateSpec::Human's ref must be resolved, and be the ONLY complaint: {errs:?}"
        );

        // The other half: a gate naming a REGISTERED agent still passes, so the rule
        // cannot have been written as a blanket refusal of gated loops.
        feasible(
            &gated(GateSpec::Human {
                agent: AgentRef("researcher".into()),
                menu: vec![LoopGateOption {
                    name: "done".into(),
                    stops: true,
                }],
                approvers: None,
            }),
            &agent_reg(),
            512,
        )
        .expect("a registered gate agent is feasible");
    }
}
