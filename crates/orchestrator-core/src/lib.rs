//! `sensei-orchestrator-core` — zero-I/O core types for the sensei orchestrator:
//! the graph, effect, and journal vocabulary shared by the executor and its
//! journal stores. Depends on nothing else in the workspace (not the gateway).

pub mod budget;
pub mod clock;
pub mod content;
pub mod context;
pub mod credential;
pub mod effect;
pub mod error;
pub mod graph;
pub mod hooks;
pub mod ids;
pub mod journal;
pub mod plan;
pub mod planner;
pub mod principal;
pub mod reconcile;
pub mod redact;
pub mod registry;
pub mod scheduler;

pub use budget::{
    CONTEXT_FLOOR_FRACTION, MICRO_USD_PER_USD, MIN_OUTPUT_TOKENS, MoneyBudget, RunBudget,
    TokenBudget, TokenUsage,
};
pub use clock::{Clock, SystemClock};
pub use content::{ContentRef, ContentStore, Digest, EffectOutput, digest_of};
pub use context::{ContextKey, ContextRef, ContextStore, Scope};
pub use credential::{CredentialBroker, Secret};
pub use effect::{EffectClass, EffectId, effect_id};
pub use error::{JournalError, OrchestratorError};
pub use graph::{
    Aggregation, BranchCond, Dep, EdgeKind, GateOption, GateOutcome, GateSpec, Graph, LoopBody,
    LoopGate, LoopGateOption, MapBody, Node, NodeKind, PlannerRef,
};
pub use hooks::{ModelAttempt, OrchestratorHooks};
pub use ids::{NodeId, RunId, Seq};
pub use journal::{
    ChildStatus, CompactChild, ExecutionJournal, FORMAT_VERSION, JournalEvent,
    MAX_HUMAN_CONTEXT_BYTES, MAX_HUMAN_TEXT_BYTES, MAX_SIGNAL_PAYLOAD_BYTES, ObservationMeta,
    Snapshot, signal_deadlines,
};
pub use plan::{
    NodeNeeds, NodePlan, PlanError, PlannedGraph, RESERVED_PLAN_ID, feasible, parse_plan,
};
pub use planner::{
    ChoiceAnswer, ChoiceOption, ChoiceOrder, ChoiceOrderKind, ChoiceQuestion, ChoiceRef,
    ModelDispatch, PLANNER_AREA, Planner, PlannerSelector, RESERVED_SELECT_ID, RulePlannerSelector,
};
pub use principal::{Authorizer, Principal};
pub use reconcile::{ReconcileOutcome, ReconcileProvider, idempotency_key};
pub use redact::{PatternRedactor, Redactor};
pub use registry::{
    Activation, AgentBacking, AgentDefinition, AgentRef, ChainBinding, ConfigSource, ConfigStore,
    NetworkPolicy, Permissions, Registry, RegistryConfig, RegistryHandle, ResourceCaps,
    SemanticScorer, SkillDef, ToolSpec, validate_args_against_schema,
};
pub use scheduler::{
    NeverWake, RunLock, RunStatus, ScheduledRun, SchedulerStore, UncontendedRunLock, WakeAttempt,
    WakeReceiver,
};
