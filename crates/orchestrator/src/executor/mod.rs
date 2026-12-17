//! The deterministic executor: drives a linear `ModelCall` graph through the
//! gateway, journaling every step so a crashed run can resume (Task 4).

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;

use gateway::Gateway;
use orchestrator_core::{
    AgentRef, Clock, ContentStore, ContextKey, ContextRef, ContextStore, EffectClass, EffectId,
    EffectOutput, ExecutionJournal, Graph, JournalEvent, NodeId, NodeKind, ObservationMeta,
    OrchestratorError, OrchestratorHooks, PLANNER_AREA, Planner, PlannerSelector, Registry,
    RegistryHandle, RunBudget, RunId, Scope, Seq, SystemClock, TokenBudget, effect_id,
};
use serde::{Deserialize, Serialize};

use crate::agent::tools::{ReconcileRegistry, ToolRegistry};

mod agent;
mod answer;
mod branch;
mod content;
mod dispatch;
mod durability;
mod escalation;
mod expand;
mod fanout;
mod gate;
mod human;
pub(crate) mod selector;
mod signal;
mod subgraph;
mod support;
mod tool_policy;
use support::{
    GatewayDisposition, build_request, classify_gateway_error, consolidate_compaction_target,
    fold_journal, input_hash, project_agent_outputs, ready_nodes,
};

/// Who a run's model calls are metered against (gh#241 S19). One
/// [`Executor`] drives many runs, so the caller is resolved per run, at
/// dispatch — never a per-executor value (that would charge every run to
/// one subject) and never a journaled field (limits frozen at submit
/// would outlive a cap the operator lowered mid-pause; the journal stays
/// untouched). Independent of `with_issuer`: the issuer is a human-gate
/// principal, the caller is a metering identity — a consumer's resolver
/// may derive one from the other.
#[async_trait::async_trait]
pub trait CallerResolver: Send + Sync {
    /// The caller for `run`. `Ok(None)` dispatches without identity
    /// (refused by the gateway under `require_auth`); `Err` fails the
    /// node and nothing is dispatched.
    async fn caller(
        &self,
        run: RunId,
    ) -> Result<Option<kernel::types::request::AuthContext>, OrchestratorError>;
}

/// The deterministic executor over a durable journal, wired to the gateway.
#[derive(Clone)]
pub struct Executor {
    gateway: Arc<Gateway>,
    journal: Arc<dyn ExecutionJournal>,
    version: String,
    registry: Arc<Registry>,
    tools: Arc<ToolRegistry>,
    max_steps: usize,
    /// SP-OPS-1.3: total attempts a node gets before a retryable gateway failure becomes
    /// terminal. **Default 1 — retry OFF, behaviour byte-identical.**
    ///
    /// Opt-in because the blast radius is wider than "retry a transient 500". The
    /// gateway marks an exhaustion retryable when ANY candidate hit a non-limit fault,
    /// and an unclassified provider error is a non-limit fault — while the genuinely
    /// terminal cases (auth, credits) exhaust as `AllGated` and pause for a human rather
    /// than reaching this path at all. So enabling it retries essentially every provider
    /// failure, which costs latency and possibly spend against a permanently broken
    /// setup. That is the right default for many deployments and the wrong one to impose.
    ///
    /// With the default, a transient failure still terminates the run — the condition
    /// analysis §2.2 describes. The mechanism is here and tested; the default is a
    /// deployment decision.
    max_transient_attempts: u32,
    /// Max nesting depth (Subgraph levels; SP-3 self-DoS backstop). Default 8.
    max_depth: usize,
    concurrency: usize,
    /// The content-addressed store (§7.4) an over-threshold effect output is
    /// split into. `None` (the default) means no CAS is wired, so every output
    /// stays inline in the journal (the slice-1/2 behavior); wire a shared store
    /// via [`with_content_store`](Self::with_content_store) to enable the split —
    /// shared across the crash/resume boundary so a resume reads blobs back.
    content: Option<Arc<dyn ContentStore>>,
    /// An optional secret [`Redactor`](orchestrator_core::Redactor) (SP-4 s2) applied
    /// to every effect output at the two LEAF sites BEFORE it is journaled or fed back
    /// to the agent. `None` (the default) ⇒ outputs pass through verbatim (the slice-1
    /// behavior, byte-identical). Pure ⇒ live == journaled == replayed, so a resume
    /// reproduces the scrub exactly (no determinism drift).
    redactor: Option<Arc<dyn orchestrator_core::Redactor>>,
    /// An optional [`CredentialBroker`](orchestrator_core::CredentialBroker) (SP-4) the
    /// executor resolves a tool's declared credential refs against, injecting the secrets
    /// into the per-call `ToolContext` (Task 3). `None` (the default) ⇒ no credentials are
    /// resolved — inert until wired.
    credential_broker: Option<Arc<dyn orchestrator_core::CredentialBroker>>,
    /// SP-4 s3: base dir for the per-run workspace jail (`base/<run_id>/`). `None` ⇒ no fs
    /// tools / byte-identical. Set via [`with_workspace_root`](Self::with_workspace_root).
    workspace_root_base: Option<std::path::PathBuf>,
    /// SP-4 s4: the injected OS-confinement backend for the `shell` tool (default `None` ⇒
    /// the tool refuses loud). Set via [`with_sandbox`](Self::with_sandbox).
    sandbox: Option<Arc<dyn crate::agent::sandbox::Sandbox>>,
    /// The serialized-byte size **above which** an effect output is stored in the
    /// `ContentStore` (as a [`ContentRef`]) instead of inline. Only consulted
    /// when a `content` store is wired.
    cas_threshold: usize,
    /// The wall-clock an Observation's TTL is checked against (default
    /// `SystemClock`) — injected so tests can control time deterministically.
    clock: Arc<dyn Clock>,
    /// Reconcile providers, queried when a Mutation is in-doubt on resume.
    reconcilers: Arc<ReconcileRegistry>,
    /// The scoped blackboard (§8) node outputs publish to and agent prompts read
    /// dependency context from. Optional/injected — no store wired ⇒ every
    /// blackboard step is a no-op (slice-4 behavior byte-identical).
    context: Option<Arc<dyn ContextStore>>,
    /// Best-effort observability hooks (§15). `None` ⇒ no firing (byte-identical).
    hooks: Option<Arc<dyn OrchestratorHooks>>,
    /// #205: dispatch AGENT ReAct turns over `Gateway::execute_stream` instead
    /// of `Gateway::execute`, forwarding each content chunk to
    /// `on_agent_stream_chunk` and each fallover step to
    /// `on_agent_model_attempt`. **Default false — behavior byte-identical:
    /// every turn dispatches unary exactly as before.** Streaming is
    /// OBSERVABLE ONLY: the completed turn is assembled from the stream and
    /// journaled in the same shape a unary turn journals, so replay/resume
    /// never reads chunks. Only the agent turn path is affected — no other
    /// producer streams. Set via [`with_agent_streaming`](Self::with_agent_streaming).
    streaming: bool,
    /// A hot-reload handle (SP-2 slice 5). When wired, each run pins the handle's
    /// current registry + config generation at entry. `None` ⇒ the fixed `registry`.
    handle: Option<RegistryHandle>,
    /// The injected planner an `Expand` node produces its subgraph from (SP-3
    /// slice 3). `None` ⇒ an `Expand` node fails loudly (byte-identical for graphs
    /// without `Expand`).
    planner: Option<Arc<dyn Planner>>,
    /// The injected selector a `PlannerRef::Select` node uses to pick a planner agent
    /// (slice 4B). `None` ⇒ a `Select` node fails loudly.
    selector: Option<Arc<dyn PlannerSelector>>,
    /// Max runtime expansions (`PlanDelta`s) per run — a self-DoS cap. Default 32.
    max_expansions: usize,
    /// Max cumulative spliced-node count per run — a self-DoS cap. Default 512.
    max_nodes: usize,
    /// Run-scoped expansion counters (seeded from the journal on resume) the caps
    /// are checked against. Reset per run by `run_inner`/`start_inner`.
    expansion_counters: Arc<ExpansionCounters>,
    /// AG-8 #146: the fallback chain a resumed coordinator re-plans at (the
    /// lower tier). Configured via
    /// [`with_resume_chain`](Self::with_resume_chain); `None` (the default) ⇒
    /// resumed iterations re-plan at the planner's own chains, byte-identical.
    resume_chain: Option<String>,
    /// Whether THIS drive continues a journaled run (`start` with a non-empty
    /// journal) rather than starting a fresh one. Set on the per-drive clone in
    /// `start_inner` exactly like the expansion seed; read by the Loop-`Expand`
    /// arm to decide whether the resume tier applies.
    resumed: bool,
    /// #193: who submits runs started by THIS executor, journaled onto
    /// `RunStarted.issuer` at submit, so the answer APIs can honor "the issuer
    /// may always answer" from the journal rather than from whichever executor
    /// happens to be answering. `None` (the default) ⇒ runs are submitted
    /// with no issuer — the approver lists then stand alone. Set via
    /// [`with_issuer`](Self::with_issuer).
    issuer: Option<orchestrator_core::Principal>,
    /// #193: the identity validator the answer APIs consult before journaling
    /// a human answer. `None` (the default) ⇒ identity is taken on trust and
    /// only the approver-list / issuer match runs. Set via
    /// [`with_authorizer`](Self::with_authorizer).
    authorizer: Option<Arc<dyn orchestrator_core::Authorizer>>,
    /// gh#241 S19: resolves the billing identity (`AuthContext`) for the
    /// run being driven; both gateway call sites stamp it onto requests
    /// that carry no auth of their own. `None` (the default) ⇒ no stamping,
    /// byte-identical dispatch. Set via
    /// [`with_caller_resolver`](Self::with_caller_resolver).
    caller_resolver: Option<Arc<dyn CallerResolver>>,
}

/// The terminal outcome of a run: the nodes that completed, the first failure,
/// the nodes cascade-skipped by a failure (across hard edges), and each node's
/// memoized output. A run with a failure is not marked `RunCompleted` (it stays
/// resumable), but soft-dependents of the failure still run and appear in
/// `completed`.
#[derive(Debug, Default)]
pub struct RunOutcome {
    pub completed: Vec<NodeId>,
    pub failed: Option<(NodeId, String)>,
    pub skipped: Vec<NodeId>,
    pub outputs: HashMap<NodeId, serde_json::Value>,
    /// Set when the run halted on a durable pause (§7.3) — e.g. an in-doubt
    /// Mutation whose reconcile was `Indeterminate`. Like `failed`, a pause
    /// suppresses `RunCompleted`; the run stays resumable.
    pub paused: Option<PauseInfo>,
}

/// A durable pause: the run stopped resumable (no `RunCompleted`) at `node`,
/// never blindly applying/memoizing the effect in question (§7.3).
#[derive(Debug, Clone)]
pub struct PauseInfo {
    pub node: NodeId,
    pub reason: String,
}

/// Serde adapters for the two map shapes a JSON OBJECT cannot carry (AG-8
/// #148): tuple keys and integer keys both serialize as `[[key, value], …]`
/// arrays, which JSON can always read back. Used by [`Fold::context`] and
/// [`Fold::decision_rows`].
fn ser_map_pairs<K, V, S>(map: &HashMap<K, V>, serializer: S) -> Result<S::Ok, S::Error>
where
    K: Serialize,
    V: Serialize,
    S: serde::Serializer,
{
    map.iter().collect::<Vec<_>>().serialize(serializer)
}

fn de_map_pairs<'de, K, V, D>(deserializer: D) -> Result<HashMap<K, V>, D::Error>
where
    K: Deserialize<'de> + Eq + Hash,
    V: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Vec::<(K, V)>::deserialize(deserializer).map(|v| v.into_iter().collect())
}

/// The state folded from a journal on resume: the effect memo plus which nodes
/// have already been started/completed (so an Agent node's `NodeStarted`/
/// `NodeCompleted` are appended at most once across resumes).
///
/// AG-8 #148: [`Fold`] is itself the snapshot payload — `write_snapshot`
/// serializes the fold folded through the current `Seq` and a resume parses it
/// back and folds only the tail. The three drive-local fields
/// (`live_money`, `live_spend`, `serial_gate`) are excluded: they are per-drive
/// counters by construction and restart at zero on every drive.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Fold {
    /// The highest journal `Seq` this fold has been folded through (`None`
    /// before any event). The resume seam: a snapshot writes this fold at
    /// `covered_seq`, and `write_snapshot` reaches it by folding this drive's
    /// own deltas onto it, so the stored state is always exact at its `seq`.
    covered_seq: Option<Seq>,
    /// Each node's **last** recorded output as a ref-or-inline (no blob
    /// loaded), mirroring `fold_journal`'s second return — embedded here so a
    /// snapshot carries it instead of re-deriving it from the journal head.
    node_last_output: HashMap<NodeId, EffectOutput>,
    /// Completed nodes in completion order (the ordered mirror of
    /// [`Fold::completed`]), for reconstructing a terminal outcome the same
    /// order the full fold produces.
    completed_order: Vec<NodeId>,
    /// Each effect's structural id → its recorded `(input_hash, output)`. The
    /// output is a ref-or-inline [`EffectOutput`]: folding stores it verbatim
    /// (no blob load); a node materializes lazily via [`Executor::materialize`]
    /// only when it replays the effect.
    memo: HashMap<EffectId, (String, EffectOutput)>,
    started: std::collections::HashSet<NodeId>,
    completed: std::collections::HashSet<NodeId>,
    /// The nodes whose `NodeSkipped` is already journaled, so
    /// [`cascade_skip_from`](Executor::cascade_skip_from) appends each at most once across
    /// resumes.
    ///
    /// The counterpart of `started`/`completed`, and it exists for the same bounded-growth
    /// reason the SP-6 s4 review found at the `Loop`: a run whose node FAILED terminally
    /// journals no `RunCompleted`, so it stays resumable and every later wake re-drives it,
    /// re-fails it and re-cascades. `DriveState.terminal` bounds the cascade WITHIN one
    /// drive — that is the "each node is skipped at most once" its doc means — and nothing
    /// bounded it ACROSS drives, so a dead run appended one `NodeSkipped` per hard
    /// dependent per wake, forever (measured 1 / 2 / 3 rows over three drives).
    ///
    /// `RunOutcome.skipped` is unaffected: the in-process outcome still reports every
    /// cascade-skipped node on every drive. Only the durable append is guarded.
    skipped: std::collections::HashSet<NodeId>,
    /// Effect ids that journaled an `EffectIntent` → the journaled idempotency key
    /// (§7.3, SP-4 s5). An id here with no matching `EffectRecorded` is in-doubt on
    /// resume; reconcile queries the provider by THIS key.
    intents: std::collections::HashMap<EffectId, String>,
    /// Each `Observation` effect's recorded freshness + provenance (§7.1). A memo
    /// hit whose `fetched_at + ttl` has lapsed (per the injected `Clock`) is
    /// re-read instead of replayed.
    observations: HashMap<EffectId, ObservationMeta>,
    /// Blackboard entries folded from `ContextWrite` events (§8). On resume the
    /// store is rehydrated from these (refs, no blob load), and a completed node
    /// whose key is already here is NOT re-published — the guard against a
    /// memoized replay re-`put`ting (which would collide) or re-journaling.
    #[serde(
        serialize_with = "ser_map_pairs",
        deserialize_with = "de_map_pairs",
        default
    )]
    context: HashMap<(Scope, ContextKey), ContextRef>,
    /// Runtime graph expansions folded from `PlanExpanded` events (§4.4). The
    /// structural analog of `memo`: on resume, `run_expand` replays the journaled
    /// subgraph for a node found here — never re-invoking the planner.
    expansions: HashMap<NodeId, Graph>,
    /// Planner selections folded from `PlannerSelected` (§4.5). On resume the `Select`
    /// arm reuses the recorded agent — the selector is NOT re-invoked.
    selections: std::collections::HashMap<NodeId, orchestrator_core::AgentRef>,
    /// SP-6 s1: signals delivered per `AwaitSignal` node, folded from `SignalReceived`.
    /// LAST delivery wins (`insert` overwrites) — an operator must be able to correct a
    /// mistaken decision before the run resumes, so a later signal supersedes an earlier
    /// one for the same node.
    signals: HashMap<NodeId, serde_json::Value>,
    /// AG-8 #136: business-level signals, folded per KEY from `SignalReceivedKey`
    /// — the exact counterpart of [`Fold::signals`]: LAST delivery wins per key,
    /// and an `AwaitSignal` consults this map through the `key` it declares on
    /// itself. Newtype-free by design: the fold cannot resolve key→node (that
    /// needs the graph), so the node does the lookup, not the fold.
    keyed_signals: HashMap<String, serde_json::Value>,
    /// SP-6 s1: what each WAITING node recorded when it began waiting, folded from
    /// `SignalAwaited` and — since SP-6 s2, s3 and s4 — from `GateAwaited`,
    /// `AgentAwaited` and `LoopGateAwaited` too, so that "has this node begun asking?"
    /// has ONE answer for all FOUR waiting kinds. Keep this list of writers current:
    /// every one of them is an `entry().or_insert` in `fold_journal`, and
    /// [`wait_or_expire`](Executor::wait_or_expire) reads the map without knowing which
    /// kind wrote it — so a reader that reasons about which kinds can be present is
    /// reasoning off THIS sentence. All four do: `run_await_signal`'s missing-ask arm,
    /// `run_human_gate`'s missing-menu arm, `run_human_agent`'s missing-question arm and
    /// `run_human_loop_gate`'s missing-menu arm, each pairing this shared map with its own
    /// kind-specific record ([`Fold::signal_asks`], [`Fold::menus`],
    /// [`Fold::agent_prompts`], [`Fold::loop_gate_asks`]). All four writers and all four
    /// readers now exist.
    ///
    /// FIRST record wins — the opposite of `signals`, and deliberately
    /// so: if a later `SignalAwaited` could overwrite it, every resume would push the
    /// deadline forward, and a run force-woken every ten minutes with a one-hour timeout
    /// would NEVER expire.
    ///
    /// The VALUE is itself an `Option`, so the two layers mean different things:
    /// *key absent* = this node has never begun waiting; `Some(None)` = it began waiting
    /// with **no deadline** — the indefinite HITL gate, since s3 also the indefinite
    /// human agent (`AgentBacking::Human { timeout: None }`) and since s4 the indefinite
    /// human LOOP gate, whose agent is backed the same way. Folding that `None` as a
    /// real value — rather than dropping it — is what makes the deadline-less arm of
    /// [`run_await_signal`](Executor::run_await_signal) node-keyed idempotent: without it
    /// the node re-journals `SignalAwaited` on every drive, and a re-drive is NOT
    /// human-bounded (a dep-free sibling that pauses with a deadline in the same round
    /// keeps the whole run auto-wakeable). The same holds for the s2, s3 and s4 kinds,
    /// which re-journal `GateAwaited`/`AgentAwaited`/`LoopGateAwaited` respectively — see
    /// `a_deadline_less_gate_records_that_it_began_asking`,
    /// `a_deadline_less_human_agent_records_that_it_began_asking` and
    /// `a_deadline_less_loop_gate_records_that_it_began_asking`.
    deadlines: HashMap<NodeId, Option<chrono::DateTime<chrono::Utc>>>,
    /// SP-6 s1: the nodes that began waiting **as an `AwaitSignal`**, from `SignalAwaited`
    /// alone.
    ///
    /// The exact counterpart of [`Fold::menus`], [`Fold::agent_prompts`] and
    /// [`Fold::loop_gate_asks`], which answer the same per-kind question for the other
    /// three waiting kinds by carrying a payload only that kind writes.
    /// `SignalAwaited` carries no payload beyond the deadline — which goes
    /// into the SHARED `deadlines` map — so the per-kind record has to be its own set;
    /// without it `run_await_signal` had no way to tell "I began waiting" from "some other
    /// kind began waiting at my id", and paused forever on the latter.
    signal_asks: std::collections::HashSet<NodeId>,
    /// SP-6 s2: each `HumanGate`'s decision, folded from `GateDecided`. LAST wins, like
    /// `signals` and for the same reason: an operator must be able to correct a mistaken
    /// decision before the run resumes.
    gate_decisions: HashMap<NodeId, GateDecision>,
    /// SP-6 s2: the MENU each `HumanGate` published when it began asking, folded from
    /// `GateAwaited`. FIRST wins — the human was shown THIS menu, and a later ask must
    /// not retroactively change what their answer meant.
    ///
    /// `deadlines` is folded from `GateAwaited` too, so the "has this node begun asking?"
    /// question stays in one place — as of s4 for all four waiting kinds, not two.
    menus: HashMap<NodeId, Vec<orchestrator_core::GateOption>>,
    /// SP-6 s3: each human-backed agent node's answer, from `AgentAnswered`. LAST wins,
    /// like `signals`/`gate_decisions` and for the same reason: an operator must be able
    /// to correct an answer before the run resumes.
    agent_answers: HashMap<NodeId, AgentAnswer>,
    /// SP-6 s3: the QUESTION each human-backed agent node published when it began
    /// asking, from `AgentAwaited`. FIRST wins — the human was asked THIS question, and
    /// a later ask must not retroactively change what their answer was to.
    ///
    /// `deadlines` is folded from `AgentAwaited` too, for the same reason it is folded
    /// from `GateAwaited`: "has this node begun asking?" stays one question, and
    /// `wait_or_expire` reads only `deadline_for`.
    agent_prompts: HashMap<NodeId, String>,
    /// SP-6 s4: each loop gate's decision, from `LoopGateDecided`. LAST wins, like
    /// `signals`/`gate_decisions`/`agent_answers` and for the same reason: an operator
    /// must be able to correct a mistaken decision before the run resumes.
    loop_gate_decisions: HashMap<NodeId, LoopGateDecision>,
    /// SP-6 s4: the MENU and QUESTION each loop gate published when it began asking, from
    /// `LoopGateAwaited`. FIRST wins — the human was shown THIS menu and asked THIS
    /// question, and a later ask must not retroactively change what their answer meant.
    ///
    /// Carried as one map rather than two because both come from the same event and are
    /// read together by the same arm; splitting them would allow a state where one is
    /// present and the other is not, which no writer can produce.
    loop_gate_asks: HashMap<NodeId, LoopGateAsk>,
    /// SP-6 s4: the option each loop gate was HONOURED with, from `LoopGateSettled`.
    /// FIRST wins — the executor writes at most one, and the first is the one that
    /// happened.
    ///
    /// The success mirror of [`Fold::failed`], and read for the same reason: a loop gate's
    /// verdict must be settled by the drive that produced it and READ BACK afterwards,
    /// never re-derived. `run_loop` recomputes every iteration's gate on every drive, so
    /// without this map a decision honoured inside its SLA was re-checked against a clock
    /// that had since passed the deadline — and the whole `Loop` died. See the event's own
    /// doc for the two reproductions.
    ///
    /// It carries the option NAME rather than the resolved `bool`, so the replay resolves
    /// it against the journaled menu exactly as the live path did (§5.7: the pure part is
    /// recomputed, never carried). What it deliberately does NOT do is re-read
    /// [`Fold::loop_gate_decisions`], whose LAST-wins rule lets an operator correct a
    /// decision *before the run resumes*: this row is the line after which "before" has
    /// passed.
    loop_gate_settlements: HashMap<NodeId, String>,
    /// AG-2: the human-in-the-loop nodes whose "decided" hook a hooked drive has already
    /// fired (`JournalEvent::DecisionHookFired`), each with the `Seq` of the decision row
    /// it reported (LAST wins; `None` = a marker that covers any decision). Read by
    /// exactly one consumer, [`Executor::claim_decided_hook`], and by nothing that affects
    /// execution.
    decided_hooks_fired: HashMap<NodeId, Option<Seq>>,
    /// AG-2: the `Seq` of each node's CURRENT decision row — the `SignalReceived`,
    /// `GateDecided` or `AgentAnswered` that the LAST-wins fold of
    /// [`Fold::signals`]/[`Fold::gate_decisions`]/[`Fold::agent_answers`] honours. Read
    /// by the awaiting arms, which hand it to [`Executor::claim_decided_hook`] to tell a
    /// replay of the decision already reported from a correction honoured after it.
    decision_seqs: HashMap<NodeId, Seq>,
    /// AG-8 #136: the `Seq` of each KEY's CURRENT decision row — the counterpart of
    /// [`Fold::decision_seqs`] for `SignalReceivedKey`, consulted by the
    /// `AwaitSignal` arm that honoured the keyed payload (the fold cannot resolve
    /// key→node, so the seq is recorded per key and the node reads it back through
    /// the key it declares).
    keyed_decision_seqs: HashMap<String, Seq>,
    /// AG-2 re-review: what every decision row SAID, by its `Seq` — so a marker for one
    /// row can be compared by content with the row the fold honours now. Without it, an
    /// identical redelivery (a retrying webhook, a double-submitted option) is a new `Seq`
    /// and re-fired the decided hook for a decision that changed nothing. Keyed by `Seq`
    /// rather than by node because the reported row need not be the node's current one:
    /// a correction can land between the drive's fold and its marker write. Read only by
    /// [`Fold::decided_hook_fired`].
    #[serde(
        serialize_with = "ser_map_pairs",
        deserialize_with = "de_map_pairs",
        default
    )]
    decision_rows: HashMap<Seq, DecisionContent>,
    /// SP-6 s1 (whole-slice review): each node's journaled `NodeFailed` message, FIRST
    /// wins. Read through exactly ONE consumer — [`gate_precheck`](Executor::gate_precheck),
    /// the shared arm 0 of the WAITING node kinds, for which a failure is TERMINAL (an
    /// expired gate stays expired). SP-6 s2 moved that read out of `run_await_signal` and
    /// into the shared helper, and the CALLER count has grown with the waiting kinds
    /// while the reader count has not. Four call it today:
    /// [`run_await_signal`](Executor::run_await_signal) and
    /// [`run_human_gate`](Executor::run_human_gate) through `gate_precheck`;
    /// [`run_human_agent`](Executor::run_human_agent) (s3) and `drive_agent`'s
    /// human-backed-in-a-nested-position refusal (`agent.rs`, also s3) through
    /// `gate_precheck_by_id`, which is the same body over a bare `NodeId`. s4's
    /// `run_human_loop_gate` is the fifth, through `gate_failure_by_id` (design §5.2
    /// step 0) — which is that same body again, one wrapper further in, because a loop
    /// gate's step type is not a `NodeExec`. Five callers, still ONE reader.
    ///
    /// **There is now a second reader, and it is a different question.**
    /// ([`fail_loop`](Executor::fail_loop) once read THIS map for its idempotence guard.
    /// It reads [`Fold::failure_messages`] instead — see that field for why FIRST-wins is
    /// the wrong question to ask about "is this row already written".)
    ///
    /// The fence is on the READER, not on the caller count — which is why the count growing
    /// is not a loosening: a further
    /// node kind may read this map AS A VERDICT only by being a waiting kind that calls
    /// `gate_precheck`
    /// first. A `NodeFailed` does not make a node terminal in general: a `ModelCall` or
    /// `Agent` node whose provider died journals one and
    /// RE-ATTEMPTS on the next drive, which is the documented resume contract (see
    /// `a_paused_gated_run_reattempts_and_completes_on_resume`, and `resolve_context`'s note
    /// that a failed node "carries no memo and re-runs on resume"). Making this map
    /// authoritative for every kind would silently delete retry-on-resume, so the
    /// generalization is refused: only a node kind whose failure is by definition
    /// irreversible — a deadline that has passed — may read it.
    failed: HashMap<NodeId, String>,
    /// SP-6 s4 (whole-slice review): every DISTINCT `NodeFailed.error` already journaled
    /// for a node, so an append can ask "is THIS row already durable?".
    ///
    /// [`Fold::failed`] cannot answer that question and must not be changed to: it is
    /// FIRST-wins on purpose, so the verdict a resume reads back is the one the run
    /// actually stopped on, and every waiting kind's `gate_precheck` depends on that. But a
    /// node may legitimately fail more than once with DIFFERENT causes — a `ModelCall` or
    /// `Agent` whose provider died re-attempts on resume, and `ready_nodes` works off the
    /// per-drive `DriveState`, which never consults `failed`. Keying an idempotence guard
    /// on the first message therefore did one of two wrong things depending on how it was
    /// written: suppress the new cause forever (presence), or append it on every wake
    /// (equality against the first). Both were measured while fixing the other.
    ///
    /// Read by [`fail_loop`](Executor::fail_loop) alone, and it makes NO terminality claim:
    /// the `Loop` fails on this drive's own verdict either way, and this set decides only
    /// whether a row is written. That is why it is not a loosening of [`Fold::failed`]'s
    /// fence, which is about which kinds may treat a recorded failure as FINAL.
    failure_messages: HashMap<NodeId, std::collections::HashSet<String>>,
    /// SP-OPS-1.3: how many `NodeFailed` ROWS a node has journaled — the attempt count
    /// that bounds the transient-retry loop.
    ///
    /// A third failure map, and the third question. [`Fold::failed`] is first-wins (ONE
    /// verdict); [`Fold::failure_messages`] is a SET of distinct messages ("is this exact
    /// row already written"). Neither can bound a retry: a provider returning the
    /// identical 500 forever collapses to one entry in both, so a bound read from either
    /// would never be reached and the run would wake forever.
    attempts: HashMap<NodeId, u32>,
    /// SP-DATA-5 spend ledger, keyed by effect id — NOT a running total over events.
    /// The two-phase Mutation path can append a second `EffectRecorded` for one id (an
    /// in-doubt `Confirmed` reconcile); keying absorbs that, a sum would double-count
    /// it on every resume.
    usage: HashMap<EffectId, orchestrator_core::TokenUsage>,
    /// The effective cap: `RunStarted.budget`, then the latest `BudgetRaised` (latest
    /// wins). `None` for an unbudgeted run — the gate never fires.
    budget: Option<u64>,
    /// AG-12: the effective MONEY cap in micro-dollars — `RunStarted.money_budget`, then
    /// the latest `MoneyBudgetRaised`. Independent of `budget`: either, both or neither.
    /// The spend it is compared against is NOT a separate ledger — it is the
    /// `cost_micro_usd` riding on each entry of `usage` above, so it is keyed by effect
    /// id and inherits every idempotency property of the token ledger.
    money_budget: Option<u64>,
    /// AG-12: micro-dollars dispatched by THIS drive, not yet visible in `usage` — the
    /// money twin of `live_spend`, for the same reason.
    #[serde(skip, default)]
    live_money: Arc<std::sync::atomic::AtomicU64>,
    /// SP-DATA-5: tokens dispatched by THIS drive, not yet visible in `usage`.
    ///
    /// A `Fold` is built once per drive (from the journal on resume, or empty-but-for-
    /// the-budget on a fresh run) and shared as `&Fold` by every node, so `usage` alone
    /// is a snapshot of the ledger as it stood when the drive STARTED. Without this
    /// counter the gate re-reads that same frozen number before every call — and a
    /// freshly submitted run, whose journaled spend is 0 by definition, would never gate
    /// at all. Interior-mutable (and shared with a `Map`'s concurrent children) because
    /// the fold is handed out immutably; see [`dispatch::Meter`] for the ordering
    /// rationale.
    #[serde(skip, default)]
    live_spend: Arc<std::sync::atomic::AtomicU64>,
    /// SP-DATA-5 (whole-slice review, Critical 1): the 1-permit gate a BUDGETED run
    /// holds across its whole check→dispatch→charge sequence, so at most one model
    /// call per run is ever in flight and `live_spend` is current before the next
    /// gate read. One `Fold` per drive ⇒ one gate per run-drive, shared by every
    /// node including a `Map`'s concurrent children and any nested Subgraph/Loop
    /// (which are handed this same `&Fold`).
    ///
    /// Taken ONLY when `budget.is_some()` — see [`dispatch::Meter`] for the trade
    /// this makes and why an unbudgeted run must never touch it.
    #[serde(skip, default)]
    serial_gate: Arc<tokio::sync::Mutex<()>>,
    /// SP-7b: the journaled context cut per effect id, folded FIRST-wins from
    /// `JournalEvent::ContextBudgeted`. See that variant for why the budget is the durable
    /// value and why a later record must not move it.
    ///
    /// **ONE budget per agent NODE, not one per turn.** The key is an `EffectId` with the
    /// turn coordinate pinned at `0` (`effect_id(node, 0, 0)`, `agent.rs`), because the half
    /// of the prompt a budget shapes — `system` — is assembled ONCE above the ReAct turn loop
    /// and is turn-INVARIANT; only `messages` grows, and the transcript is out of this
    /// slice's scope (spec §2). Re-budgeting per turn would make `system` a function of the
    /// transcript and defeat the invariance the replay argument rests on.
    ///
    /// So what the `EffectId` key buys is not turns: it is that distinct NODES, a `Map`'s
    /// children and a `Loop`'s iterations stay apart, since `effect_id` is taken over
    /// `{parent_path, loop_iteration, local_index}` and a bare `NodeId` would collide across
    /// iterations of the same body.
    ///
    /// Readable strictly before any prompt bytes exist, which is the ordering the whole
    /// design depends on: `effect_id` takes no prompt input, and `agent_turn_output`
    /// (`agent.rs`) computes it on the line before `agent_input_hash` — so the budget that
    /// shapes the prompt can be looked up by a key that does not depend on the prompt.
    context_budgets: HashMap<EffectId, ContextBudget>,
    /// AG-15: each confirm-before-run CALL's recorded deadline, from `ToolConfirmAwaited`,
    /// keyed by the call's effect id. FIRST wins — the never-expires rule every waiting
    /// record follows. Presence answers "has this call begun asking?".
    tool_confirm_asks: HashMap<EffectId, Option<chrono::DateTime<chrono::Utc>>>,
    /// AG-15: each confirm-before-run call's decision (`approved`), from
    /// `ToolConfirmDecided`. LAST wins, like `gate_decisions`, so an operator can correct a
    /// decision before the run resumes.
    tool_confirm_decisions: HashMap<EffectId, bool>,
    /// AG-2 × AG-15: the `Seq` of each call's CURRENT `ToolConfirmDecided` (LAST wins, in
    /// step with [`Fold::tool_confirm_decisions`]); the row's content is in
    /// [`Fold::decision_rows`]. The per-call twin of [`Fold::decision_seqs`], read only by
    /// the hook dispatch.
    tool_confirm_decision_seqs: HashMap<EffectId, Seq>,
    /// AG-2 × AG-15: the calls whose `on_tool_confirm_decided` a hooked drive already
    /// fired (`DecisionHookFired` with an `effect_id`), each with the `Seq` of the decision
    /// it reported (LAST wins). The per-call twin of [`Fold::decided_hooks_fired`], read
    /// only by [`Executor::claim_tool_confirm_hook`].
    tool_confirm_hooks_fired: HashMap<EffectId, Option<Seq>>,
    /// AG-15: each human-backed agent node's escalation chain, from `AgentEscalated`, in
    /// journal order. The FIRST row for a given target wins (a re-appended hop is ignored),
    /// so the chain — and the deadline of its last hop — never moves once recorded.
    agent_escalations: HashMap<NodeId, Vec<AgentEscalation>>,
}

/// AG-15: one folded `AgentEscalated` hop.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct AgentEscalation {
    to: String,
    deadline: Option<chrono::DateTime<chrono::Utc>>,
}

/// SP-7b: a folded `ContextBudgeted` — the two fields a later drive must REPRODUCE a cut
/// from, as opposed to the three it only discloses.
///
/// `dropped_tools` is here because reproducing the cut and DECIDING it are different
/// questions with different inputs. Deciding is `plan_budget`, which folds in
/// `CONTEXT_FLOOR_FRACTION` — a constant the spec says exists to be re-tuned once AC10's warn
/// supplies a measurement — so a resume that re-decided would change the prompt of every
/// in-flight budgeted run the day that constant moved, and land each of them terminally
/// `Failed` on a `DeterminismViolation`. Reading back which schemas DID go keeps the tunable
/// arithmetic out of the replay path entirely; see `prompt::replayed_plan`.
///
/// `source_window`, `retained_bytes` and `dropped_deps` are NOT folded: they are the audit
/// channel (spec §5.5) and no replay reads them, so folding them would invite a reader to
/// treat a disclosure figure as a replay input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ContextBudget {
    budget_bytes: u64,
    /// Tool names in the order the writing drive dropped them (reverse activation order) —
    /// the order `replayed_plan` checks against the tail of the activation list.
    dropped_tools: Vec<String>,
}

/// SP-6 s3: a folded `AgentAnswered`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct AgentAnswer {
    text: String,
    /// Whether this was an authenticated answer or a raw append — see
    /// `JournalEvent::AgentAnswered` (the engine's `answer_*` APIs authenticate;
    /// a raw journal append does not).
    actor: String,
}

/// AG-2 re-review: the content of one decision row — exactly what its decided hook
/// reports. Two rows with equal content are the same decision, delivered twice.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum DecisionContent {
    Signal(serde_json::Value),
    Gate(GateDecision),
    Agent(AgentAnswer),
    ToolConfirm(ToolConfirmDecision),
}

/// AG-2 × AG-15: a folded `ToolConfirmDecided` — what `on_tool_confirm_decided` reports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct ToolConfirmDecision {
    approved: bool,
    /// Whether this was an authenticated answer or a raw append — see
    /// `JournalEvent::ToolConfirmDecided` (the engine's `answer_*` APIs authenticate;
    /// a raw journal append does not).
    actor: String,
    note: Option<String>,
}

/// SP-6 s2: a folded `GateDecided`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct GateDecision {
    option: String,
    /// Whether this was an authenticated answer or a raw append — see
    /// `JournalEvent::GateDecided` (the engine's `answer_*` APIs authenticate;
    /// a raw journal append does not).
    actor: String,
    note: Option<String>,
}

/// SP-6 s4: a folded `LoopGateDecided`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct LoopGateDecision {
    option: String,
    /// Whether this was an authenticated answer or a raw append — see
    /// `JournalEvent::LoopGateDecided` (the engine's `answer_*` APIs authenticate;
    /// a raw journal append does not).
    ///
    /// A required `String`, the SAME shape as [`GateDecision::actor`] and
    /// [`AgentAnswer::actor`], because a loop gate's decision is an approval on exactly
    /// their terms — answering `continue` authorizes another iteration of spend — and an
    /// approval always records who claimed to give it. The fold cannot widen or narrow
    /// this: the event's own field is required, so there is no "nobody said who" state
    /// left for the side-map to represent. Whatever string was appended is what an
    /// operator sees, `""` included; see the event's doc for why an empty one is a writer
    /// bug rather than an anonymous decision.
    actor: String,
}

/// SP-6 s4: a folded `LoopGateAwaited` — what the human was shown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct LoopGateAsk {
    prompt: String,
    menu: Vec<orchestrator_core::LoopGateOption>,
}

impl Fold {
    /// Tokens this run had spent as of the journal this fold was built from.
    ///
    /// Idempotent across any number of resumes because it sums over effect ids
    /// (`usage`'s keys), never over raw events.
    fn journaled_spend(&self) -> u64 {
        // `saturating_add` is deliberate and is the ONE place saturation is right
        // here: overflowing `u64` from summed `u32` token counts needs ~4 billion
        // maximal effects, and saturating HIGH makes the gate MORE conservative (it
        // pauses the run), where a wrapping add could reset the ledger near zero and
        // let a run spend unbounded past its cap.
        self.usage
            .values()
            .map(|u| u64::from(u.total_tokens))
            .fold(0u64, |acc, t| acc.saturating_add(t))
    }

    /// Total tokens this run has spent: journaled + in-flight this drive.
    ///
    /// The in-flight half is zero at the start of every drive and is subsumed into the
    /// journaled half by the next fold, so the two can never double-count one call.
    fn spent(&self) -> u64 {
        self.journaled_spend()
            .saturating_add(self.live_spend.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// The run's effective token cap, or `None` if unbudgeted.
    fn budget(&self) -> Option<u64> {
        self.budget
    }

    /// AG-12: micro-dollars this run had spent as of the journal this fold was built from.
    ///
    /// The same keyed sum as [`journaled_spend`](Self::journaled_spend), over the same
    /// map, reading the other field — so a duplicate record or a re-folded compaction
    /// manifest counts once here for exactly the reason it counts once there. Saturating
    /// HIGH for the same reason too: it pauses the run rather than resetting the ledger.
    fn journaled_money(&self) -> u64 {
        self.usage
            .values()
            .filter_map(|u| u.cost_micro_usd)
            .fold(0u64, |acc, m| acc.saturating_add(m))
    }

    /// AG-12: total micro-dollars this run has spent: journaled + in-flight this drive.
    fn money_spent(&self) -> u64 {
        self.journaled_money()
            .saturating_add(self.live_money.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// AG-12: the run's effective money cap in micro-dollars, or `None`.
    fn money_budget(&self) -> Option<u64> {
        self.money_budget
    }

    /// This fold's ledger as the metered-dispatch chokepoint consumes it. Borrowing the
    /// live counter (rather than copying two scalars out) is what lets spend accumulate
    /// WITHIN a drive — see [`dispatch::Meter`].
    fn meter(&self) -> dispatch::Meter<'_> {
        dispatch::Meter::new(
            self.journaled_spend(),
            self.budget,
            &self.live_spend,
            &self.serial_gate,
        )
        .with_money(self.journaled_money(), self.money_budget, &self.live_money)
    }

    /// AG-12: the usage a producer journals on its `EffectRecorded` — the provider's
    /// token counts, plus the gateway's priced cost in micro-dollars when (and only when)
    /// this run has a money cap in force.
    ///
    /// The ONE conversion every producer uses. It lives on the fold because whether cost
    /// is ledgered is a property of the RUN, and a per-site flag would be five chances to
    /// journal tokens and silently drop the money; there is no other converter left to
    /// call. Gating on the cap rather than recording cost always is what keeps an
    /// unbudgeted or token-only run's journal byte-identical to before AG-12.
    fn recorded_usage(
        &self,
        response: &kernel::types::request::InferenceResponse,
    ) -> Option<orchestrator_core::TokenUsage> {
        content::recorded_usage(response, self.money_budget.is_some())
    }

    /// SP-6 s1: the folded signal for an `AwaitSignal` node, if one has been delivered
    /// (§6.2's three-way read, arm 1). `None` for a node that has never been signalled.
    fn signal_for(&self, node: &NodeId) -> Option<&serde_json::Value> {
        self.signals.get(node)
    }

    /// AG-8 #136: the folded business-level signal for `key`, if any. Read by the
    /// `AwaitSignal` arm through the key the node itself declares — never by the
    /// fold, which cannot resolve key→node without the graph.
    fn keyed_signal_for(&self, key: &str) -> Option<&serde_json::Value> {
        self.keyed_signals.get(key)
    }

    /// AG-8 #136: the `Seq` of `key`'s current keyed decision row — the caller
    /// hands it to [`Executor::claim_decided_hook`] exactly as the per-node
    /// [`Fold::decision_seq`] is handed over.
    fn keyed_decision_seq(&self, key: &str) -> Option<Seq> {
        self.keyed_decision_seqs.get(key).copied()
    }

    /// SP-6 s1: what a waiting node recorded when it began waiting.
    ///
    /// Two layers, and they are not the same question:
    /// - `None` — this node has NEVER begun waiting (no `SignalAwaited`/`GateAwaited`/
    ///   `AgentAwaited`/`LoopGateAwaited` — the four writers of [`Fold::deadlines`], all
    ///   of them).
    /// - `Some(None)` — it began waiting with **no deadline** (the indefinite gate, since
    ///   s3 the indefinite human agent, and since s4 the indefinite human loop gate).
    /// - `Some(Some(t))` — it began waiting with the absolute deadline `t`.
    ///
    /// Read through [`wait_or_expire`](Executor::wait_or_expire) — SP-6 s2's shared arm,
    /// called on EVERY execution by `run_await_signal`, `run_human_gate` and (through
    /// `wait_or_expire_by_id`) `run_human_agent` and s4's `run_human_loop_gate`. It is the
    /// durable half of the never-recompute rule; the caller must not fall back to
    /// `now + timeout` when this returns `Some`, in EITHER of its two inner shapes.
    fn deadline_for(&self, node: &NodeId) -> Option<Option<chrono::DateTime<chrono::Utc>>> {
        self.deadlines.get(node).copied()
    }

    /// SP-6 s1: the failure this node already journaled, if any — see [`Fold::failed`] for
    /// why only [`gate_precheck`](Executor::gate_precheck) and its `_by_id` forms, on
    /// behalf of the four waiting node kinds, may ACT on it.
    ///
    /// [`fail_loop`](Executor::fail_loop) reads it too, since SP-6 s4, and does not act on
    /// it: it asks only whether the `Loop`'s own `NodeFailed` is already durable, so that
    /// the append is idempotent. The fence on `Fold::failed` is about TERMINALITY, and that
    /// read makes no terminality claim — see `fail_loop`'s own doc.
    fn failure_for(&self, node: &NodeId) -> Option<&str> {
        self.failed.get(node).map(String::as_str)
    }

    /// Has this exact `NodeFailed` row already been journaled for `node`? See
    /// [`Fold::failure_messages`] — the idempotence question, never the terminality one.
    fn has_failure_message(&self, node: &NodeId, message: &str) -> bool {
        self.failure_messages
            .get(node)
            .is_some_and(|seen| seen.contains(message))
    }

    /// SP-OPS-1.3: prior failed attempts for `node`. See [`Fold::attempts`] for why
    /// neither sibling map can answer this.
    fn attempts_for(&self, node: &NodeId) -> u32 {
        self.attempts.get(node).copied().unwrap_or(0)
    }

    /// SP-6 s2: the decision folded for this `HumanGate`, if a human has answered.
    ///
    /// Read by [`run_human_gate`](Executor::run_human_gate) only AFTER the ask has been
    /// journaled and only AFTER `gate_precheck`/`wait_or_expire` have had their say — an
    /// answer counts only while the node was still asking.
    fn gate_decision_for(&self, node: &NodeId) -> Option<&GateDecision> {
        self.gate_decisions.get(node)
    }

    /// SP-6 s2: the menu this gate published when it began asking.
    ///
    /// `None` = it has not asked yet — the trigger for `run_human_gate` to journal
    /// `GateAwaited` FIRST, before it reads any decision (§6.2). That ordering is why a
    /// decision-without-a-menu never arises, rather than something to detect: validating
    /// against the GRAPH in that one path would reintroduce exactly the non-durable menu
    /// §4 rejects, so the ask is unconditional and the answer is read against the menu it
    /// just published.
    ///
    /// It is therefore read by [`run_human_gate`](Executor::run_human_gate) only on the
    /// `Waiting` arm — the drive that FIRST asks resolves against the menu it just
    /// journaled, which this snapshot of the journal cannot yet see.
    fn menu_for(&self, node: &NodeId) -> Option<&[orchestrator_core::GateOption]> {
        self.menus.get(node).map(Vec::as_slice)
    }

    /// SP-6 s3: the answer folded for this human-backed agent node.
    ///
    /// Task 3 carried an `expect(dead_code)` here because the fold landed one task ahead
    /// of its only non-test consumer. Task 4 shipped that consumer — `run_human_agent`
    /// (`executor/human.rs`) reads this to complete the node — so the attribute is gone,
    /// exactly as its own doc said it would be: an `expect` that is no longer needed is
    /// itself a `-D warnings` failure, which is what made it delete itself rather than
    /// silently outlive its reason the way a stale `allow` would.
    fn agent_answer_for(&self, node: &NodeId) -> Option<&AgentAnswer> {
        self.agent_answers.get(node)
    }

    /// SP-6 s3: the question THIS node published when it began asking.
    ///
    /// The node-keyed counterpart to [`Fold::deadline_for`], and the distinction is the
    /// whole point: `deadline_for` answers "has SOME waiting kind begun here?" — all four
    /// of `SignalAwaited`/`GateAwaited`/`AgentAwaited`/`LoopGateAwaited` write that map —
    /// whereas this answers "did the HUMAN-BACKED AGENT kind begin here?", because only
    /// `AgentAwaited` carries a prompt. (`LoopGateAwaited` carries one too, but into its
    /// own [`Fold::loop_gate_asks`]: a loop gate is not answerable by `AgentAnswered`, so
    /// the two questions must not share a slot.)
    ///
    /// `run_human_agent` reads it on the already-waiting path for exactly that reason. The
    /// whole-slice review found the accessor unused in non-test builds and carrying an
    /// `expect(dead_code)` — and the defect that predicted: a node whose id already bore a
    /// `SignalAwaited` never took the `NotYetAsking` arm, so it published no question and
    /// paused forever, unanswerable by every `torii` verb. `menu_for` is the same accessor
    /// for `HumanGate`, read on the same arm for the same reason.
    fn prompt_for(&self, node: &NodeId) -> Option<&str> {
        self.agent_prompts.get(node).map(String::as_str)
    }

    /// SP-6 s1: did the `AwaitSignal` kind itself begin waiting at this node?
    ///
    /// The third member of the [`Fold::menu_for`]/[`Fold::prompt_for`] family — s4's
    /// [`Fold::loop_gate_menu_for`] is the fourth — and it exists for the same reason
    /// all of them do: [`Fold::deadline_for`] answers "has SOME waiting kind begun here?"
    /// — all four of `SignalAwaited`/`GateAwaited`/`AgentAwaited`/`LoopGateAwaited` write
    /// that map — and a node kind that acts on that shared answer alone acts on another
    /// kind's record.
    ///
    /// `run_await_signal` reads it on the already-waiting path, exactly where its siblings
    /// read theirs. It was the LAST of the first three to exist, and the gap was a real
    /// defect: a node bearing another kind's awaited record re-paused with
    /// `resume_after: None` on every drive — the never-auto-woken class — while `torii run
    /// signal` refused it (s3 added that refusal) and `torii run agent answer` accepted an
    /// answer nothing would ever read.
    fn has_signal_ask(&self, node: &NodeId) -> bool {
        self.signal_asks.contains(node)
    }

    /// SP-6 s4: the menu a loop gate published, or `None` if it never began asking.
    ///
    /// **It answers BOTH of this family's questions at once, which is why it is the one
    /// the arm reads.** `None` means "the LOOP GATE kind never began asking here" — the
    /// [`Fold::menu_for`]/[`Fold::prompt_for`]/[`Fold::has_signal_ask`] question, narrower
    /// than [`Fold::deadline_for`], which all FOUR waiting kinds write — and `Some` is the
    /// menu the decision must then be validated against. `run_human_loop_gate` needs the
    /// second thing anyway, so a separate "did this kind ask?" probe would be a second
    /// read of the same record for no extra information (`LoopGateAsk` holds the prompt
    /// and the menu together precisely so "one present, the other absent" is
    /// unrepresentable).
    ///
    /// Task 4 carried an `expect(dead_code)` here because the fold landed one task ahead
    /// of its only non-test consumer. Task 6 shipped that consumer — `run_human_loop_gate`
    /// (`executor/human.rs`) reads this on the already-asking path — so the attribute is
    /// gone, exactly as its own doc said it would be: an `expect` that is no longer needed
    /// is itself a `-D warnings` failure, which is what made it delete itself rather than
    /// silently outlive its reason the way a stale `allow` would.
    fn loop_gate_menu_for(&self, node: &NodeId) -> Option<&[orchestrator_core::LoopGateOption]> {
        self.loop_gate_asks.get(node).map(|a| a.menu.as_slice())
    }

    /// SP-6 s4: the question a loop gate published.
    ///
    /// `#[cfg(test)]`, and — unlike its three siblings — it has no production consumer at
    /// all. Task 4 predicted one and was wrong about which accessor the arm would use:
    /// `run_human_loop_gate` reads [`Fold::loop_gate_menu_for`], which answers the same
    /// "did the LOOP GATE kind begin here?" question AND hands back the thing the arm
    /// actually needs, so a prompt read alongside it would be a second read of the same
    /// `LoopGateAsk` for nothing. `torii` does not want it either: every operator surface
    /// folds the raw journal itself (`cmd::gate`'s own `GateAwaited` scrape) rather than
    /// borrowing the executor's `Fold`.
    ///
    /// So it is gated rather than carrying a permanent `expect(dead_code)`, on the
    /// precedent Task 5 set for `HumanQuestion::text`: an `expect` whose stated occasion
    /// never arrives is the stale `allow` in disguise, while `#[cfg(test)]` says plainly
    /// what it is. What it earns its place for is real — `LoopGateAsk.prompt` is folded
    /// FIRST-wins, and
    /// `the_loop_gate_fold_is_first_wins_for_the_menu_and_last_wins_for_the_decision`
    /// asserts that a second ask does not overwrite the question a person was shown. Drop
    /// the attribute, do not re-add an `expect`, if a production reader ever appears.
    #[cfg(test)]
    fn loop_gate_prompt_for(&self, node: &NodeId) -> Option<&str> {
        self.loop_gate_asks.get(node).map(|a| a.prompt.as_str())
    }

    /// SP-6 s4: the decision recorded for a loop gate, if any.
    ///
    /// Read only AFTER the ask has been journaled and only AFTER `gate_precheck`/
    /// `wait_or_expire` have had their say — s4 mirrors s2's ordering rather than s3's
    /// (design §5.2), so an EXPIRED gate fails even if a decision landed late, and an
    /// answer counts only while the node was still asking.
    ///
    /// Task 6's `run_human_loop_gate` is that reader, so Task 4's `expect(dead_code)` is
    /// gone — see [`Fold::loop_gate_menu_for`].
    ///
    /// It is read on the LIVE path only. Once a drive has honoured the answer the replay
    /// reads [`Fold::loop_gate_settled_with`] instead, which is what bounds this map's
    /// LAST-wins rule: a correction wins up to the drive that acts on it, and not after.
    fn loop_gate_decision_for(&self, node: &NodeId) -> Option<&LoopGateDecision> {
        self.loop_gate_decisions.get(node)
    }

    /// SP-6 s4: the option a loop gate was HONOURED with, or `None` if no drive has
    /// honoured it yet.
    ///
    /// Read FIRST by `run_human_loop_gate` — ahead of the clock, and for the same reason
    /// [`gate_precheck`](Executor::gate_precheck) is read ahead of the answer: a verdict
    /// that has already been reached is READ BACK, never re-derived. `Some` means a drive
    /// resolved this gate while it was still live, so its recorded deadline has no further
    /// say; `None` means the gate is still live, and the deadline decides.
    ///
    /// That split is what lets AC8 and §5.7 both hold. Reading the DECISION first instead
    /// would satisfy §5.7 and break AC8 (a "continue" arriving after the SLA would
    /// authorize another iteration of spend); reading the CLOCK first alone satisfies AC8
    /// and breaks §5.7 (a settled gate dies of its own stale deadline). Only "settled, then
    /// clock, then decision" satisfies both.
    fn loop_gate_settled_with(&self, node: &NodeId) -> Option<&str> {
        self.loop_gate_settlements.get(node).map(String::as_str)
    }

    /// AG-15: `None` ⇒ this call has not begun asking; `Some(deadline)` ⇒ it has, with the
    /// deadline it recorded.
    fn tool_confirm_deadline(
        &self,
        eid: &EffectId,
    ) -> Option<Option<chrono::DateTime<chrono::Utc>>> {
        self.tool_confirm_asks.get(eid).copied()
    }

    fn tool_confirm_decision(&self, eid: &EffectId) -> Option<bool> {
        self.tool_confirm_decisions.get(eid).copied()
    }

    /// AG-15: the node's escalation hops so far, oldest first (empty if never escalated).
    fn escalations_for(&self, node: &NodeId) -> &[AgentEscalation] {
        self.agent_escalations
            .get(node)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// AG-2: has an earlier hooked drive already fired this node's "decided" hook for the
    /// decision the fold holds NOW? The marker counts when it names the current decision
    /// row, or a row with IDENTICAL content (an identical redelivery decides nothing new,
    /// so it reports nothing). A marker for a row that said something else does not
    /// count: a correction appended after it is honoured again, and is reported again.
    fn decided_hook_fired(&self, node: &NodeId, current: Option<Seq>) -> bool {
        self.marker_covers(self.decided_hooks_fired.get(node), current.as_ref())
    }

    /// AG-2 × AG-15: the per-CALL twin of [`decided_hook_fired`](Self::decided_hook_fired)
    /// for a confirm-before-run call's `on_tool_confirm_decided` — the same rule, keyed by
    /// the call's effect id, because one agent node can ask about several calls and two of
    /// them may well be decided with identical content.
    fn tool_confirm_hook_fired(&self, eid: &EffectId) -> bool {
        self.marker_covers(
            self.tool_confirm_hooks_fired.get(eid),
            self.tool_confirm_decision_seqs.get(eid),
        )
    }

    /// AG-2: does a folded marker (`None` = none; `Some(None)` = a marker that covers any
    /// decision; `Some(Some(seq))` = the row it reported) cover the decision row the fold
    /// holds NOW (`current`)? Yes when it names that row, or a row with IDENTICAL content.
    fn marker_covers(&self, marker: Option<&Option<Seq>>, current: Option<&Seq>) -> bool {
        match marker {
            None => false,
            Some(None) => true,
            Some(Some(reported)) => match current {
                None => false,
                Some(current) => {
                    current == reported
                        || matches!(
                            (self.decision_rows.get(reported), self.decision_rows.get(current)),
                            (Some(was), Some(now)) if was == now
                        )
                }
            },
        }
    }

    /// AG-2 × AG-15: the `ToolConfirmDecided` row this call currently honours — its `Seq`
    /// and content — if any.
    fn tool_confirm_row(&self, eid: &EffectId) -> Option<(Seq, &ToolConfirmDecision)> {
        let seq = *self.tool_confirm_decision_seqs.get(eid)?;
        match self.decision_rows.get(&seq)? {
            DecisionContent::ToolConfirm(row) => Some((seq, row)),
            _ => None,
        }
    }

    /// AG-2: the `Seq` of the decision row this node currently honours, if any.
    fn decision_seq(&self, node: &NodeId) -> Option<Seq> {
        self.decision_seqs.get(node).copied()
    }
}

/// SP-DATA-5 Task 5: a run's folded `(spent, budget)`, exposed so `torii run status`
/// can display spend without re-deriving it.
///
/// Deliberately routes through the SAME `fold_journal`/`Fold` the metered-dispatch
/// gate (Task 3) itself uses, rather than handing the caller raw events to sum
/// independently. `fold_journal` keys `EffectRecorded.usage` by effect id
/// specifically so a duplicate record — reachable via the two-phase Mutation path's
/// in-doubt `Confirmed` reconcile — counts once, not once per event (see
/// `Fold::spent`'s doc comment, and the Task 2 test that mutation-verifies it). A
/// second, independently-written sum over the raw event stream would inevitably
/// diverge from this one — the exact drift the s2 secret-redactor review warned
/// about when it found a chokepoint bypassed by one of several call sites — and the
/// diverged copy would stay silently wrong on every resume, growing with each one.
pub fn spend_of(events: &[(Seq, JournalEvent)]) -> (u64, Option<u64>) {
    let fold = fold_journal(events);
    (fold.spent(), fold.budget())
}

/// AG-12: a run's folded MONEY `(spent_micro_usd, money_budget_micro_usd)` — the money
/// twin of [`spend_of`], routed through the same `fold_journal` for the same reason, so
/// `torii run status` can display dollars spent without re-deriving them.
///
/// Spend counts only calls made while a money cap was in force (cost is ledgered only
/// then — see `TokenUsage::cost_micro_usd`), so on a run that never had one this is
/// `(0, None)`.
pub fn money_spend_of(events: &[(Seq, JournalEvent)]) -> (u64, Option<u64>) {
    let fold = fold_journal(events);
    (fold.money_spent(), fold.money_budget())
}

/// Run-scoped tallies for the expansion caps (§4.5). Only ever mutated from the
/// sequential top-level drive loop (a `Map`'s concurrency wraps `ModelCall`/`Agent`
/// bodies, never an `Expand`), so `Relaxed` ordering is sufficient — the check is a
/// self-DoS backstop, not a synchronization primitive.
#[derive(Default)]
struct ExpansionCounters {
    expansions: std::sync::atomic::AtomicUsize,
    nodes: std::sync::atomic::AtomicUsize,
}

/// The mutable scheduling state threaded through a `drive` loop: the accumulating
/// [`RunOutcome`] plus the `completed`/`terminal` node sets the ready-set
/// computation reads to decide the next round.
#[derive(Default)]
struct DriveState {
    outcome: RunOutcome,
    completed: std::collections::HashSet<NodeId>,
    terminal: std::collections::HashSet<NodeId>,
}

impl Executor {
    /// Build an executor over a gateway + journal, fencing every run it starts
    /// with `version` (recorded in `RunStarted`, checked on resume in Task 4).
    pub fn new(
        gateway: Arc<Gateway>,
        journal: Arc<dyn ExecutionJournal>,
        version: impl Into<String>,
    ) -> Self {
        Self {
            gateway,
            journal,
            version: version.into(),
            registry: Arc::new(Registry::default()),
            tools: Arc::new(ToolRegistry::default()),
            max_steps: 8,
            max_transient_attempts: 1,
            max_depth: 8,
            concurrency: 8,
            content: None,
            redactor: None,
            credential_broker: None,
            workspace_root_base: None,
            sandbox: None,
            cas_threshold: 4096,
            clock: Arc::new(SystemClock),
            reconcilers: Arc::new(ReconcileRegistry::default()),
            context: None,
            hooks: None,
            streaming: false,
            handle: None,
            planner: None,
            selector: None,
            max_expansions: 32,
            max_nodes: 512,
            expansion_counters: Arc::new(ExpansionCounters::default()),
            resume_chain: None,
            resumed: false,
            issuer: None,
            authorizer: None,
            caller_resolver: None,
        }
    }

    /// Wire the content-addressed store (§7.4) that over-threshold effect outputs
    /// split into. Injected (not defaulted to a concrete impl) so the executor
    /// stays decoupled from any store crate, and so a resume can share the SAME
    /// store as the original run — the crash/resume seam the CAS blobs live in.
    pub fn with_content_store(mut self, content: Arc<dyn ContentStore>) -> Self {
        self.content = Some(content);
        self
    }

    /// Wire a secret [`Redactor`](orchestrator_core::Redactor) (SP-4 s2). Default
    /// none ⇒ effect outputs are journaled/fed-back verbatim (byte-identical).
    /// Recommended for production: `.with_redactor(Arc::new(PatternRedactor::default()))`.
    pub fn with_redactor(mut self, redactor: Arc<dyn orchestrator_core::Redactor>) -> Self {
        self.redactor = Some(redactor);
        self
    }

    /// Wire a [`CredentialBroker`](orchestrator_core::CredentialBroker) (SP-4). Default none.
    /// (Task 3 wires the resolve+inject: a tool that declares a credential ref the broker
    /// can't resolve — or with no broker wired — will fail loud, never a silent missing
    /// credential. In THIS commit the field is inert.)
    pub fn with_credential_broker(
        mut self,
        broker: Arc<dyn orchestrator_core::CredentialBroker>,
    ) -> Self {
        self.credential_broker = Some(broker);
        self
    }

    /// SP-4 s3: root a durable per-run workspace jail at `base/<run_id>/`. Default none ⇒
    /// byte-identical, no fs tools. Confined `fs_write`/`fs_read` tools resolve their targets
    /// within the canonical per-run dir; the executor pre-checks each declared path.
    pub fn with_workspace_root(mut self, base: impl Into<std::path::PathBuf>) -> Self {
        self.workspace_root_base = Some(base.into());
        self
    }

    /// SP-4 s4: wire the subprocess sandbox backend (e.g. `MacosSandbox`) used by the `shell`
    /// tool. Default `None` ⇒ `shell` refuses loud (fail-closed — never an unconfined run).
    pub fn with_sandbox(mut self, sandbox: Arc<dyn crate::agent::sandbox::Sandbox>) -> Self {
        self.sandbox = Some(sandbox);
        self
    }

    /// Override the CAS split threshold (default 4 KiB): an effect output whose
    /// serialized size exceeds this is stored in the `ContentStore` and the
    /// journal carries a [`ContentRef`](orchestrator_core::ContentRef); smaller outputs
    /// stay inline.
    pub fn with_cas_threshold(mut self, bytes: usize) -> Self {
        self.cas_threshold = bytes;
        self
    }

    /// Override the global fan-out concurrency cap (default 8) — the ceiling on
    /// how many `Map` children run at once (bounded by `min(map.concurrency,
    /// executor.concurrency)`).
    pub fn with_concurrency(mut self, n: usize) -> Self {
        self.concurrency = n.max(1);
        self
    }

    /// Attach the agent registry an `Agent` node resolves its definition against.
    pub fn with_registry(mut self, registry: Arc<Registry>) -> Self {
        self.registry = registry;
        self
    }

    /// Wire a hot-reloadable [`RegistryHandle`] (SP-2 slice 5). Each `run`/`start`
    /// pins the handle's current registry + generation; a reload bumps the
    /// generation, folded into the fence version so a run uses one generation.
    /// Supersedes [`with_registry`](Self::with_registry) when both are set — the
    /// handle's current registry is pinned per run, overwriting the fixed one.
    pub fn with_registry_handle(mut self, handle: RegistryHandle) -> Self {
        self.handle = Some(handle);
        self
    }

    /// Attach the executable tool runtime an `Agent` node dispatches Pure calls to.
    pub fn with_tools(mut self, tools: Arc<ToolRegistry>) -> Self {
        self.tools = tools;
        self
    }

    /// Override the ReAct loop's max turns (default 8).
    pub fn with_max_steps(mut self, n: usize) -> Self {
        self.max_steps = n;
        self
    }

    /// Total attempts a node gets before a retryable gateway failure becomes terminal
    /// (default 1 = no retry). `n <= 1` disables retry. See
    /// the `max_transient_attempts` field's own docs for why it is opt-in.
    ///
    /// Retries pause on an exponential backoff (2s, 4s, capped 60s) and re-attempt on
    /// the scheduler's wake, so a retry costs a journal round trip, not a held thread.
    pub fn with_max_transient_attempts(mut self, n: u32) -> Self {
        self.max_transient_attempts = n;
        self
    }

    /// Set the max nesting depth (Subgraph self-DoS cap; default 8).
    pub fn with_max_depth(mut self, n: usize) -> Self {
        self.max_depth = n;
        self
    }

    /// Attach the planner an `Expand` node produces its subgraph from (SP-3 slice 3).
    pub fn with_planner(mut self, planner: Arc<dyn Planner>) -> Self {
        self.planner = Some(planner);
        self
    }

    /// Attach the planner selector a `PlannerRef::Select` node uses (slice 4B).
    pub fn with_planner_selector(mut self, selector: Arc<dyn PlannerSelector>) -> Self {
        self.selector = Some(selector);
        self
    }

    /// Is a `PlannerSelector` wired? A test seam, not public API — gated so it cannot
    /// become one by accident.
    ///
    /// It exists because a selector's absence is otherwise only observable by DRIVING a
    /// `PlannerRef::Select` node to its second refusal (`expand.rs`, "Select planner but
    /// no selector wired"), which needs a real model completion and so cannot run in CI.
    /// That unobservability is exactly how `boot::heavy` came to build a production
    /// executor with no selector at all — every `with_planner_selector` call in the
    /// workspace was in a test — leaving `PlannerRef::Select` dead in the shipped binary
    /// for a reason no test could see.
    #[cfg(any(test, feature = "test-support"))]
    pub fn has_planner_selector(&self) -> bool {
        self.selector.is_some()
    }

    /// SP-OPS-1.5: is a reconciler registered for `tool`? The same test seam as
    /// [`has_planner_selector`](Self::has_planner_selector), for the same reason and the same
    /// class of bug — a missing reconciler is otherwise observable only by CRASHING a run
    /// between a Mutation's intent and its record, which no CI test can stage against the real
    /// binary. That unobservability is how the shipped executable came to register two Mutation
    /// tools and zero reconcilers, parking any interrupted `fs_write` forever.
    #[cfg(any(test, feature = "test-support"))]
    pub fn has_reconciler_for(&self, tool: &str) -> bool {
        self.reconcilers.get(tool).is_some()
    }

    /// Set the max runtime expansions (`PlanDelta`s) per run (self-DoS cap; default 32).
    pub fn with_max_expansions(mut self, n: usize) -> Self {
        self.max_expansions = n;
        self
    }

    /// Set the max cumulative spliced-node count per run (self-DoS cap; default 512).
    pub fn with_max_nodes(mut self, n: usize) -> Self {
        self.max_nodes = n;
        self
    }

    /// Inject the wall-clock (default `SystemClock`) — Observation TTL reads it.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Attach reconcile providers, queried when a Mutation is in-doubt on resume.
    pub fn with_reconcilers(mut self, reconcilers: Arc<ReconcileRegistry>) -> Self {
        self.reconcilers = reconcilers;
        self
    }

    /// Wire the scoped blackboard (§8): completed node outputs publish to it, and
    /// an `Agent` node's prompt is assembled with its `Hard` dependencies' outputs
    /// read from it. The store carries its own CAS (entries are content refs); on
    /// resume it is **rebuilt fresh** from the journaled `ContextWrite`s (via
    /// `insert_ref`), so only its backing CAS must persist across the crash seam —
    /// pass a fresh `ContextStore` over the same CAS on resume, not the original
    /// in-memory instance. No store ⇒ every blackboard step is a no-op, so behavior
    /// stays byte-identical.
    pub fn with_context_store(mut self, context: Arc<dyn ContextStore>) -> Self {
        self.context = Some(context);
        self
    }

    /// Attach best-effort observability hooks (§15): fired at run/node/agent/
    /// context lifecycle points, they never affect execution or determinism, and
    /// do not double-count on resume. No hooks wired ⇒ zero firing (byte-identical).
    pub fn with_hooks(mut self, hooks: Arc<dyn OrchestratorHooks>) -> Self {
        self.hooks = Some(hooks);
        self
    }

    /// Opt the AGENT ReAct turns into streaming mode (#205): each live turn
    /// dispatches over `Gateway::execute_stream` and reports token deltas via
    /// `on_agent_stream_chunk` and the fallover trail via
    /// `on_agent_model_attempt`. Default `false` ⇒ every turn dispatches
    /// unary (`Gateway::execute`) exactly as before; `true` changes only HOW
    /// the turn's content reaches the journal — the journaled turn shape is
    /// identical either way (streaming is observable only). Non-agent
    /// producers (`ModelCall`, `Map`, `Consolidate`, planner selector) never
    /// stream regardless. A chain whose adapters cannot stream surfaces as a
    /// turn failure through the same gateway-error classification as a unary
    /// failure — there is no silent downgrade to unary.
    pub fn with_agent_streaming(mut self, streaming: bool) -> Self {
        self.streaming = streaming;
        self
    }

    /// A per-run clone with the registry + fence version pinned from a
    /// `RegistryHandle` snapshot (handle cleared, so the pinned copy resolves the
    /// fixed registry directly — no double-pin).
    ///
    /// SP-REG-2 (AG-1, gateway#85): the planner discovery tools — `list_agents`,
    /// `list_skills`, `list_tools`, `list_chains`, `validate_plan` — are composed HERE, over
    /// the registry this run is pinned to, never at boot: `with_tools` is set once for the
    /// executor's life, while the registry is re-pinned per run, so a boot snapshot would let a
    /// planner introspect a registry its own run is not pinned to.
    ///
    /// Composing them widens nothing: the s1 gate only lets an agent call a tool it DECLARES,
    /// and all five are `Pure`, so registering them changes no effect class or memo behaviour
    /// for an agent that does not (spec `2026-09-15-sp-reg-programme-design.md` §3).
    ///
    /// Only this, the handle path, composes them. A `with_registry` executor (tests only — boot
    /// uses `with_registry_handle`) does not: an agent there that declares `list_agents` fails
    /// `UnknownTool` — a deliberate trade, because only the pinned path's `#cfg` fence makes a
    /// FRESH discovery call refuse a drifted config instead of silently answering differently.
    fn pinned(mut self, registry: Arc<Registry>, generation: u64) -> Self {
        use crate::agent::tools::{ListAgents, ListChains, ListSkills, ListTools, ValidatePlan};
        self.version = format!("{}#cfg{}", self.version, generation);
        self.tools = Arc::new(
            (*self.tools)
                .clone()
                .with_tool(Arc::new(ListAgents(registry.clone())))
                .with_tool(Arc::new(ListSkills(registry.clone())))
                .with_tool(Arc::new(ListTools(registry.clone())))
                .with_tool(Arc::new(ListChains(registry.clone())))
                .with_tool(Arc::new(ValidatePlan {
                    registry: registry.clone(),
                    max_nodes: self.max_nodes,
                })),
        );
        self.registry = registry;
        self.handle = None;
        self
    }

    /// Wire the fallback chain a resumed coordinator (`Loop` + `Expand`) replans
    /// its fresh iterations at (AG-8 #146): when a journal-continuation drive
    /// produces an iteration's graph, every `ModelCall`-chained node in it
    /// dispatches at this chain instead of its own. Fresh runs never see it.
    /// Default none ⇒ resumed iterations keep their planner chains.
    pub fn with_resume_chain(mut self, chain: impl Into<String>) -> Self {
        self.resume_chain = Some(chain.into());
        self
    }

    /// Name the principal that submits runs started by THIS executor (#193).
    /// Stamped onto `RunStarted.issuer` at submit (both `run` and the fresh
    /// branch of `start` funnel through the same append), so the answer APIs
    /// honor the issuer from the journal — not from whichever executor happens
    /// to answer later. Default none ⇒ runs carry no issuer and the approver
    /// lists stand alone.
    pub fn with_issuer(mut self, issuer: orchestrator_core::Principal) -> Self {
        self.issuer = Some(issuer);
        self
    }

    /// Wire the identity validator the answer APIs (`answer_gate`,
    /// `answer_signal`, `answer_agent`, `answer_loop_gate`,
    /// `answer_loop_once`, `answer_tool_confirm`) consult before journaling a
    /// human answer (#193). Default none ⇒ identity is taken on trust; the
    /// approver-list / issuer match still runs.
    pub fn with_authorizer(mut self, authorizer: Arc<dyn orchestrator_core::Authorizer>) -> Self {
        self.authorizer = Some(authorizer);
        self
    }

    /// Wire the per-run caller resolver (gh#241 S19): at both gateway call
    /// sites, a request carrying no auth is stamped with the
    /// [`CallerResolver`]'s `AuthContext` for the run being driven, so
    /// every call charges that caller. Default none ⇒ byte-identical
    /// dispatch.
    pub fn with_caller_resolver(mut self, resolver: Arc<dyn CallerResolver>) -> Self {
        self.caller_resolver = Some(resolver);
        self
    }

    /// Mark this per-drive clone as a journal continuation (AG-8 #146) — set in
    /// `start_inner` on the non-empty-journal branch only. `run()` never sets it.
    fn with_resumed(mut self) -> Self {
        self.resumed = true;
        self
    }

    /// A per-run clone with FRESH expansion counters seeded to `(expansions, nodes)`
    /// — 0/0 for a fresh `run`, or the journal's expansion tally for a resume — so the
    /// caps span the crash seam and every nested `run_expand` shares one counter.
    fn with_expansion_seed(mut self, expansions: usize, nodes: usize) -> Self {
        use std::sync::atomic::AtomicUsize;
        self.expansion_counters = Arc::new(ExpansionCounters {
            expansions: AtomicUsize::new(expansions),
            nodes: AtomicUsize::new(nodes),
        });
        self
    }

    /// Execute a fresh linear graph end-to-end: journal `RunStarted`, then drive
    /// every node with an empty memo (nothing has run yet). Unbudgeted — delegates
    /// to [`run_budgeted`](Self::run_budgeted) with `None`, so every pre-SP-DATA-5
    /// caller (all of them, until Task 5 wired a CLI flag to reach the budgeted
    /// twin) stays byte-identical.
    pub async fn run(&self, run: RunId, graph: &Graph) -> Result<RunOutcome, OrchestratorError> {
        self.run_budgeted(run, graph, None).await
    }

    /// SP-DATA-5 Task 5: like [`run`](Self::run), but journals `budget` on
    /// `RunStarted` so the metered-dispatch gate (Task 3) can pause the run once
    /// its folded spend meets the cap.
    ///
    /// A NEW method rather than a third parameter on `run` itself, deliberately:
    /// `run(run, &graph)` has on the order of a hundred existing call sites across
    /// this crate's tests plus `Scheduler::submit`'s own production caller, every
    /// one of them unbudgeted. Widening `run`'s signature would force each of those
    /// to thread a `None` through for no behavior change — pure churn — where a
    /// same-behavior delegating twin costs nothing and touches nothing.
    pub async fn run_budgeted(
        &self,
        run: RunId,
        graph: &Graph,
        budget: Option<TokenBudget>,
    ) -> Result<RunOutcome, OrchestratorError> {
        self.run_with_budget(
            run,
            graph,
            RunBudget {
                tokens: budget,
                money: None,
            },
        )
        .await
    }

    /// AG-12: like [`run_budgeted`](Self::run_budgeted), with a token cap, a MONEY cap,
    /// both or neither. The money cap is journaled on `RunStarted.money_budget` and
    /// enforced by the same metered-dispatch chokepoint as the token cap: a call is
    /// refused once the folded money spend reaches the cap, each call's `max_tokens` is
    /// clamped to what the remaining dollars afford at the chain's worst-case price, and
    /// exhaustion is the same durable `RunPaused` an operator lifts with
    /// `MoneyBudgetRaised` + a wake.
    ///
    /// `RunBudget::default()` is exactly [`run`](Self::run), and a token-only budget is
    /// exactly [`run_budgeted`](Self::run_budgeted) — byte-identical journals.
    pub async fn run_with_budget(
        &self,
        run: RunId,
        graph: &Graph,
        budget: RunBudget,
    ) -> Result<RunOutcome, OrchestratorError> {
        if let Some(h) = &self.handle {
            let (registry, generation) = h.snapshot();
            return self
                .clone()
                .pinned(registry, generation)
                .run_inner(run, graph, budget)
                .await;
        }
        self.run_inner(run, graph, budget).await
    }

    async fn run_inner(
        &self,
        run: RunId,
        graph: &Graph,
        budget: RunBudget,
    ) -> Result<RunOutcome, OrchestratorError> {
        graph.validate_dag()?;
        let this = self.clone().with_expansion_seed(0, 0);
        this.append(
            run,
            JournalEvent::RunStarted {
                version: this.version.clone(),
                budget: budget.tokens,
                money_budget: budget.money,
                issuer: this.issuer.clone(),
            },
        )
        .await?;
        // SP-DATA-5: a FRESH run has nothing journaled to fold, so the cap has to be
        // seeded into the fold by hand — `Fold::default()` alone would hand the drive
        // `budget: None` and the gate could never fire on a run's first drive at all,
        // however small the cap. (A resume gets the same value from `fold_journal`
        // reading the `RunStarted` this call just appended, plus any `BudgetRaised`.)
        let fold = Fold {
            budget: budget.tokens.map(|b| b.total_tokens),
            money_budget: budget.money.map(|m| m.total_micro_usd),
            ..Default::default()
        };
        // The RUN's own graph: a human-backed `Agent` node here is at the one
        // position §5.5 permits.
        let outcome = this.drive(run, graph, &fold, false).await?;
        this.finalize_run(run, &outcome).await?;
        Ok(outcome)
    }

    /// Resume (or freshly start) a run from its durable journal — the headline
    /// crash/resume path that never re-spends tokens on already-recorded
    /// effects. Load the journal and:
    ///
    /// - **empty journal** ⇒ nothing to resume, delegate to [`run`](Self::run);
    /// - **version fence** ⇒ if the recorded `RunStarted.version` differs from
    ///   this executor's, refuse with [`VersionFenceMismatch`] (never resume a
    ///   run authored by a different executor version);
    /// - **already terminal** (a `RunCompleted` is present) ⇒ return the folded
    ///   outcome WITHOUT re-driving, so no second `RunCompleted` is appended;
    /// - **partial** ⇒ fold every `EffectRecorded` into the memo and hand off to
    ///   `drive`, which replays the completed prefix (no gateway
    ///   call, no duplicate journal events), runs the tail, and appends
    ///   `RunCompleted` once.
    ///
    /// [`VersionFenceMismatch`]: OrchestratorError::VersionFenceMismatch
    pub async fn start(&self, run: RunId, graph: &Graph) -> Result<RunOutcome, OrchestratorError> {
        if let Some(h) = &self.handle {
            let (registry, generation) = h.snapshot();
            return self
                .clone()
                .pinned(registry, generation)
                .start_inner(run, graph)
                .await;
        }
        self.start_inner(run, graph).await
    }

    async fn start_inner(
        &self,
        run: RunId,
        graph: &Graph,
    ) -> Result<RunOutcome, OrchestratorError> {
        graph.validate_dag()?;
        // AG-8 #148: a snapshot carrying the whole folded state lets the resume
        // fold ONLY the tail. Fall back to the full load whenever none exists
        // (or none carries state — a pre-#148 snapshot or an unsupported
        // backend).
        if let Some((fold, terminal)) = self.snapshot_tail_fold(run).await? {
            return self.resume_with_fold(run, graph, fold, terminal).await;
        }
        let events = self
            .journal
            .load(run)
            .await
            .map_err(OrchestratorError::Journal)?;
        if events.is_empty() {
            // Nothing journaled → a fresh run (appends `RunStarted` itself). Already
            // pinned, so call `run_inner` directly (avoid a redundant handle re-check).
            // Unbudgeted: `start()` resumes an EXISTING submission — a real budget, if
            // any, is already journaled by whatever `submit` call created it. This
            // branch only fires for a run id that was never submitted at all, which is
            // not a product path `Scheduler::tick` reaches (it only re-drives runs its
            // own `submit` already journaled `RunStarted` for).
            return self.run_inner(run, graph, RunBudget::default()).await;
        }

        // Version fence: the first recorded `RunStarted.version` must match ours.
        // Explicit `budget: _` (not `..`) so a FUTURE field added to `RunStarted`
        // forces a compile error here — a conscious decision, not silent absorption.
        // The fence compares the executor version string only; `budget` is
        // deliberately not fenced (a config-only change, not a code-version change).
        let recorded = events.iter().find_map(|(_, e)| match e {
            JournalEvent::RunStarted {
                version,
                budget: _,
                money_budget: _,
                issuer: _,
            } => Some(version.clone()),
            _ => None,
        });

        // Fold the journal into resume state (memo + started/completed sets +
        // each node's last output as a ref, no blob loaded).
        let terminal = events
            .iter()
            .any(|(_, e)| matches!(e, JournalEvent::RunCompleted));
        // AG-8 #163: a mismatch that is ONLY a moved registry generation re-pins
        // (and journals the re-pin) instead of refusing — but only when the run
        // will actually re-execute; a terminal run needs no marker.
        match recorded {
            Some(ref r) if r != &self.version => match Self::repin_bridge(r, &self.version) {
                Some((old_version, new_version)) => {
                    if !terminal {
                        self.journal
                            .append(
                                run,
                                JournalEvent::RunRePinned {
                                    old_version,
                                    new_version,
                                },
                            )
                            .await
                            .map_err(OrchestratorError::Journal)?;
                    }
                }
                None => {
                    return Err(OrchestratorError::VersionFenceMismatch {
                        recorded: r.clone(),
                        current: self.version.clone(),
                    });
                }
            },
            _ => {}
        }
        let fold = fold_journal(&events);
        self.resume_with_fold(run, graph, fold, terminal).await
    }

    /// AG-8 #163: classify a fence mismatch as a pure generation move. Both sides
    /// must carry the `#cfg` pin and share the same non-empty base version with
    /// DIFFERENT numeric generations — exactly the shape a registry reload
    /// between crash and resume leaves behind. Anything else (a base difference,
    /// or a side without a pin) is not a generation move and never bridges.
    pub(crate) fn repin_bridge(recorded: &str, current: &str) -> Option<(String, String)> {
        let (rbase, rgen) = recorded.split_once("#cfg")?;
        let (cbase, cgen) = current.split_once("#cfg")?;
        let pure_move = !rbase.is_empty()
            && rbase == cbase
            && rgen != cgen
            && rgen.parse::<u64>().is_ok()
            && cgen.parse::<u64>().is_ok();
        pure_move.then(|| (recorded.to_string(), current.to_string()))
    }

    /// AG-8 #148: the tail-only resume fold. Parse the latest snapshot's stored
    /// fold and fold the journal tail (events past `snapshot.seq`) onto it.
    /// `Ok(None)` means "no usable snapshot" (none written, or none carrying
    /// state) and the caller runs the full fold. A snapshot whose recorded
    /// version disagrees fences exactly like a wrong-version `RunStarted`; a
    /// state that does not parse, or whose coverage disagrees with its `seq`,
    /// is loud — a tail fold that cannot prove it reproduces the full fold must
    /// refuse, never approximate. The returned `bool` is the `RunCompleted`
    /// scan over the tail (a snapshot always precedes its run's completion row,
    /// so the row is always in the tail when the run finished).
    async fn snapshot_tail_fold(
        &self,
        run: RunId,
    ) -> Result<Option<(Fold, bool)>, OrchestratorError> {
        let Some(snap) = self
            .journal
            .latest_snapshot(run)
            .await
            .map_err(OrchestratorError::Journal)?
        else {
            return Ok(None);
        };
        let Some(state) = snap.state else {
            return Ok(None);
        };
        // AG-8 #163: the snapshot-fence twins the RunStarted fence — a mismatch
        // that is only a moved registry generation re-pins (marked below, once
        // the tail proves the run will actually re-execute) instead of refusing.
        let repin = if snap.version != self.version {
            match Self::repin_bridge(&snap.version, &self.version) {
                Some(pair) => Some(pair),
                None => {
                    return Err(OrchestratorError::VersionFenceMismatch {
                        recorded: snap.version,
                        current: self.version.clone(),
                    });
                }
            }
        } else {
            None
        };
        let mut fold: Fold = serde_json::from_value(state).map_err(|e| {
            OrchestratorError::Journal(orchestrator_core::JournalError::Backend(format!(
                "snapshot state for {run:?} does not parse: {e}"
            )))
        })?;
        if fold.covered_seq != Some(snap.seq) {
            return Err(OrchestratorError::Journal(
                orchestrator_core::JournalError::Backend(format!(
                    "snapshot for {run:?} covers {:?}, not its own seq {}",
                    fold.covered_seq, snap.seq
                )),
            ));
        }
        let tail = self
            .journal
            .load_since(run, snap.seq)
            .await
            .map_err(OrchestratorError::Journal)?;
        let terminal = tail
            .iter()
            .any(|(_, e)| matches!(e, JournalEvent::RunCompleted));
        if let Some((old_version, new_version)) = repin
            && !terminal
        {
            self.journal
                .append(
                    run,
                    JournalEvent::RunRePinned {
                        old_version,
                        new_version,
                    },
                )
                .await
                .map_err(OrchestratorError::Journal)?;
        }
        support::fold_into(&mut fold, &tail);
        Ok(Some((fold, terminal)))
    }

    /// Drive (or terminally re-read) a resume from a folded state — reached
    /// identically by the full fold and the tail fold, so the two paths cannot
    /// diverge past their fold.
    async fn resume_with_fold(
        &self,
        run: RunId,
        graph: &Graph,
        fold: Fold,
        terminal: bool,
    ) -> Result<RunOutcome, OrchestratorError> {
        if terminal {
            // Already done: return the folded outcome WITHOUT re-driving (which
            // would append a second `RunCompleted`). Materialize each node's final
            // output lazily from its folded ref (inline value, or a CAS blob) —
            // the only place the terminal fold touches content, bounded to one
            // read per node — then project each Agent node's raw output down to its
            // canonical `{model, text}` shape, re-attaching SP-7b's `context_budgeted`
            // from the folded budget rows. This branch never re-enters `finish_agent`,
            // which is where the key is synthesized, and it is not in `node_last_output`
            // either (nothing journals it with the output) — so the projection is the only
            // thing on THIS path that can restore it, and without it a completed degraded
            // node reads back as un-degraded (`project_agent_outputs` owns the reasoning).
            let mut outcome = RunOutcome {
                completed: fold.completed_order.clone(),
                ..RunOutcome::default()
            };
            for (node, output) in &fold.node_last_output {
                outcome
                    .outputs
                    .insert(node.clone(), self.materialize(output).await?);
            }
            project_agent_outputs(graph, &fold.context_budgets, &mut outcome.outputs);
            return Ok(outcome);
        }

        // Rehydrate the blackboard from folded `ContextWrite`s (§8) so a resumed
        // Agent node reads its dependencies' context identically to the original
        // run (deterministic prompt → memoized turns replay).
        //
        // Seed the expansion counters from the journaled expansions so the caps span
        // the crash seam, then rehydrate + resume off that per-run clone.
        // AG-8 #146: mark the clone as a journal continuation so fresh iterations
        // planned by a coordinator re-plan at the configured resume tier.
        let seed_nodes: usize = fold.expansions.values().map(|g| g.nodes.len()).sum();
        let this = self
            .clone()
            .with_expansion_seed(fold.expansions.len(), seed_nodes)
            .with_resumed();
        this.rehydrate_context(run, &fold).await?;
        // The RUN's own graph: a human-backed `Agent` node here is at the one
        // position §5.5 permits.
        let outcome = this.drive(run, graph, &fold, false).await?;
        this.finalize_run(run, &outcome).await?;
        Ok(outcome)
    }

    /// Shared node loop for both `run` (an empty [`Fold`]) and `start` (a `Fold`
    /// folded from the journal, Task 4). The `fold: &Fold` carries three sets:
    ///
    /// - `fold.memo` maps each effect's structural [`EffectId`] to its recorded
    ///   `(input_hash, output)`. A hit whose input-hash matches replays the
    ///   recorded output with NO gateway call and NO new `EffectRecorded` (it is
    ///   already journaled); a hit whose input-hash differs is a determinism
    ///   violation (the graph changed under a resume) — halt; a miss executes the
    ///   node against the gateway and journals it.
    /// - `fold.started` / `fold.completed` name the nodes whose `NodeStarted` /
    ///   `NodeCompleted` are already journaled, so an `Agent` node's ReAct loop
    ///   appends each at most once across resumes (a `ModelCall` node runs
    ///   atomically per drive and does not consult them).
    ///
    /// For a fresh `run` the fold is empty, so every node executes; the memo
    /// branches exist for Task 4's resume and are reachable code.
    ///
    /// **Scheduling (slice 3):** instead of iterating nodes in declaration
    /// order, the executor advances the graph in **rounds** of *ready* nodes. A
    /// node is ready when every `Hard` dep has `Completed` and every `Soft` dep
    /// is `terminal` (§3.2). Ready nodes in a round are dispatched in
    /// declaration order (deterministic); after the round the ready set is
    /// recomputed. A **linear** graph has exactly one ready node per round, so
    /// this reproduces the slice-1/2 sequential order byte-for-byte. A `Failed`
    /// node cascade-skips its hard-dependents (§3.3) but does NOT halt the run —
    /// soft-dependent branches still run; the failure suppresses `RunCompleted`,
    /// so the run stays resumable (the slice-1/2 contract on a linear graph,
    /// where the failure has no downstream to skip).
    ///
    /// **`nested` says whether this drive is the RUN's own graph or one nested inside a
    /// node of it**, and it exists for exactly one consumer: SP-6 s3's rule that a
    /// human-backed role is legal only as a top-level `NodeKind::Agent`. `false` at the two
    /// run-level callers (`run_inner`/`start_inner`); `true` at [`drive_nested`], which is
    /// the single tail every `Subgraph`, `Branch` arm, `Loop`-`Subgraph` body and
    /// planner-spliced `Expand` graph goes through.
    ///
    /// It is threaded rather than derived from the node path because the property is about
    /// POSITION and nothing else carries it: `run_node` sees only a `&Node`, whose id is
    /// already namespaced (`"{loop}/0/review"`) but whose SHAPE — a `/`-bearing id — is
    /// also legal for a top-level node an author simply named that way. Deciding legality
    /// on the caller instead was the shipped defect: `run_node`'s `Agent` arm passed a
    /// hardcoded `true`, so wrapping the agent in a one-node `Subgraph` bypassed the rule
    /// entirely and delivered "a human re-answers every `Loop` iteration" — one of the four
    /// unbuilt features the refusal exists to prevent — through a trivial wrapper, and
    /// through any untrusted `Expand` planner that splices such a node.
    async fn drive(
        &self,
        run: RunId,
        graph: &Graph,
        fold: &Fold,
        nested: bool,
    ) -> Result<RunOutcome, OrchestratorError> {
        // The metering scope (see `crate::metering`). Entered HERE, at the one function
        // every model call of a run passes through — including every nested
        // `drive_nested` body, which re-enters with the same id — so no dispatch site has
        // to remember it and a call outside a run (`None`) is the only other case. A
        // store reads it to stamp `InferenceCall::run_id`; without it a run's ledger row
        // has no way to name its run, because the gateway (and so the store) is shared by
        // every run in the process.
        crate::metering::with_run(run, self.drive_inner(run, graph, fold, nested)).await
    }

    async fn drive_inner(
        &self,
        run: RunId,
        graph: &Graph,
        fold: &Fold,
        nested: bool,
    ) -> Result<RunOutcome, OrchestratorError> {
        let mut state = DriveState::default();
        loop {
            let ready = ready_nodes(graph, &state.completed, &state.terminal);
            if ready.is_empty() {
                break;
            }
            for node in ready {
                // The immutable borrow of `state.outcome.outputs` (a Consolidate
                // reads its Map's result from it) ends when the future resolves,
                // before `apply_node_result` mutates `state`.
                let result = self
                    .run_node(run, node, fold, &state.outcome.outputs, nested)
                    .await?;
                self.apply_node_result(run, graph, node, result, fold, &mut state)
                    .await?;
            }
            // Round boundary (§5.2): checkpoint progress to the snapshot store,
            // OUT-OF-BAND (no journal event, so the control-flow log stays
            // byte-identical). Written even on a fresh `run` — harmlessly unused
            // unless the run later crashes and resumes.
            self.write_snapshot(run, &state.outcome, fold).await?;
        }
        // NOTE: `drive` does NOT append `RunCompleted` — that is a RUN-level event,
        // appended once by the run-level callers (`run_inner`/`start_inner`) via
        // [`finalize_run`]. This matters for a `Subgraph` node, which drives its
        // nested DAG through `drive` in the SAME run (SP-3): a completing nested
        // drive must not emit a premature/duplicate `RunCompleted` for the whole
        // run. `drive` just returns the outcome; the finalizer decides completion.
        Ok(state.outcome)
    }

    /// Append `RunCompleted` iff the run's outcome is clean (no failure, no durable
    /// pause) — a RUN-level finalization done once by the top-level `run_inner`/
    /// `start_inner`, NOT inside [`drive`] (so a nested `Subgraph` drive can't emit
    /// a premature/duplicate one). A failed or paused run is left unmarked so it
    /// stays resumable (the slice-1/2 contract).
    async fn finalize_run(
        &self,
        run: RunId,
        outcome: &RunOutcome,
    ) -> Result<(), OrchestratorError> {
        if outcome.failed.is_none() && outcome.paused.is_none() {
            self.append(run, JournalEvent::RunCompleted).await?;
        }
        Ok(())
    }

    /// Fold one scheduled node's run result into the drive `state`. A
    /// **completed** node is recorded terminal (and, after a `Consolidate` over a
    /// `ModelCall` Map, its Map is compacted, §5.3). A **failed** node carries its
    /// output (a Map's manifest, never dropped — §3.4), records the run's first
    /// failure, marks itself terminal, and cascade-skips its hard-dependents; the
    /// run does NOT halt — soft-dependents still run (§3.3).
    async fn apply_node_result(
        &self,
        run: RunId,
        graph: &Graph,
        node: &orchestrator_core::Node,
        result: NodeExec,
        fold: &Fold,
        state: &mut DriveState,
    ) -> Result<(), OrchestratorError> {
        match result {
            NodeExec::Completed(output) => {
                // Publish to the blackboard BEFORE moving `output` into `outputs`
                // (§8); fold-guarded so a memoized replay does not re-publish.
                self.publish_context(run, &node.id, &output, fold).await?;
                state.outcome.outputs.insert(node.id.clone(), output);
                state.outcome.completed.push(node.id.clone());
                state.completed.insert(node.id.clone());
                state.terminal.insert(node.id.clone());
                if let Some(over) = consolidate_compaction_target(graph, node) {
                    self.compact_map(run, over, &state.outcome).await?;
                }
                // AG-8 #149: a completed agent's pure model turns compact at
                // the same completion point (a human-backed agent has none and
                // is a no-op there).
                if matches!(node.kind, NodeKind::Agent { .. }) {
                    self.compact_agent(run, &node.id).await?;
                }
            }
            NodeExec::Failed { message, output } => {
                if let Some(output) = output {
                    state.outcome.outputs.insert(node.id.clone(), output);
                }
                if state.outcome.failed.is_none() {
                    state.outcome.failed = Some((node.id.clone(), message));
                }
                state.terminal.insert(node.id.clone());
                self.cascade_skip_from(
                    run,
                    graph,
                    &node.id,
                    fold,
                    &mut state.terminal,
                    &mut state.outcome,
                )
                .await?;
            }
            NodeExec::Paused { reason } => {
                // Durable pause (§7.3): record it (first pause wins), mark terminal,
                // and do NOT cascade. The run stays resumable — `drive` suppresses
                // `RunCompleted` while `paused` is set.
                if state.outcome.paused.is_none() {
                    state.outcome.paused = Some(PauseInfo {
                        node: node.id.clone(),
                        reason,
                    });
                }
                state.terminal.insert(node.id.clone());
            }
        }
        Ok(())
    }

    /// Cascade-skip: mark every not-yet-terminal node that `Hard`-depends on
    /// `origin` as `Skipped` — journaling `NodeSkipped`, adding it to the
    /// terminal set and to `RunOutcome.skipped` — and recurse into ITS
    /// hard-dependents (§3.3). `Soft` edges never cascade, so a soft-dependent
    /// of a failed/skipped node is left runnable. Deterministic in graph
    /// declaration order; each node is skipped at most once per drive (guarded by
    /// the terminal set) and its `NodeSkipped` is appended at most once EVER
    /// (guarded by [`Fold::skipped`]).
    ///
    /// **The fold guard is the across-drives half, and it was missing.** The terminal
    /// set is per-drive, so a run whose node failed TERMINALLY — a fired human deadline,
    /// which `gate_precheck` reads back forever — re-failed and re-cascaded on every
    /// wake, appending a fresh `NodeSkipped` per hard dependent each time. Such a run
    /// journals no `RunCompleted`, so it stays resumable and the growth is unbounded:
    /// measured at 1 / 2 / 3 rows over three drives by the SP-6 s4 review, which found
    /// the `Loop`'s own `NodeFailed` had just been bounded one edge in while this was
    /// left growing. `RunOutcome.skipped` is deliberately NOT guarded — the in-process
    /// outcome still reports what this drive skipped, which is what a caller asked for;
    /// only the durable append is idempotent.
    async fn cascade_skip_from(
        &self,
        run: RunId,
        graph: &Graph,
        origin: &NodeId,
        fold: &Fold,
        terminal: &mut std::collections::HashSet<NodeId>,
        outcome: &mut RunOutcome,
    ) -> Result<(), OrchestratorError> {
        let mut frontier = vec![origin.clone()];
        while let Some(current) = frontier.pop() {
            for node in &graph.nodes {
                if terminal.contains(&node.id) {
                    continue;
                }
                let hard_on_current = node
                    .deps
                    .iter()
                    .any(|dep| dep.kind == orchestrator_core::EdgeKind::Hard && dep.on == current);
                if hard_on_current {
                    if !fold.skipped.contains(&node.id) {
                        self.append(
                            run,
                            JournalEvent::NodeSkipped {
                                node: node.id.clone(),
                            },
                        )
                        .await?;
                    }
                    terminal.insert(node.id.clone());
                    outcome.skipped.push(node.id.clone());
                    frontier.push(node.id.clone());
                }
            }
        }
        Ok(())
    }

    /// The sorted planner library: registry agents whose `area == PLANNER_AREA`, as
    /// `AgentRef`s — an agent marked `default_planner` first, then the rest by name.
    ///
    /// **SP-REG-3.** `RulePlannerSelector::new(None)` — what `torii boot` wires — takes
    /// `candidates.first()`, so ordering the marked agent first IS the designation: no
    /// trait change, no new constructor argument. Doing it here rather than at boot is
    /// deliberate. `with_planner_selector` is set-once and `pinned` never touches
    /// `self.selector`, so reading the marker into a `RulePlannerSelector` at boot
    /// would freeze a process-scoped snapshot OUTSIDE the config fence; reading it from
    /// `self.registry` — the pinned registry — puts it inside, where a `config push`
    /// reaches it. (Replay is not the argument for either: `PlannerRef::Select` journals
    /// its pick and `expand.rs` reuses `fold.selections` without re-invoking the
    /// selector. The argument is fleet consistency — one pushed config gives every
    /// worker the same first selection, where a flag would have to be set identically
    /// on every process.)
    ///
    /// **Binding for `RulePlannerSelector`, ADVISORY for `LlmPlannerSelector`.** The
    /// latter preserves this order when rendering its candidate menu, but then asks a
    /// model to choose and returns whatever name comes back — the only guard being
    /// `expand.rs`'s `candidates.contains(&a)` membership check. Production wires the
    /// former, which is what makes that acceptable.
    ///
    /// `!default_planner` leads the sort key because `false < true`, so a marked agent
    /// sorts before an unmarked one. The name stays as the tie-break, which keeps the
    /// order TOTAL: `Registry::validate` refuses two marked agents at load, but a
    /// hand-built `Registry` can still hold two, and this must not degrade to
    /// `HashMap` order if it does.
    fn planner_candidates(&self) -> Vec<AgentRef> {
        let mut c: Vec<_> = self
            .registry
            .agents()
            .filter(|a| a.area == PLANNER_AREA)
            .collect();
        c.sort_by(|x, y| {
            (!x.default_planner, x.name.as_str()).cmp(&(!y.default_planner, y.name.as_str()))
        });
        c.into_iter().map(|a| AgentRef(a.name.clone())).collect()
    }

    /// Enforce the expansion caps (§4.5) against the run-scoped counters, then tally
    /// the new expansion. A breach is a hard `Err` (self-DoS backstop); on success the
    /// counters advance by one expansion + `g.nodes.len()` nodes.
    fn check_expansion_budget(&self, g: &Graph) -> Result<(), OrchestratorError> {
        use std::sync::atomic::Ordering::Relaxed;
        if self.expansion_counters.expansions.load(Relaxed) + 1 > self.max_expansions {
            return Err(OrchestratorError::GlobalCapExceeded {
                cap: "max_expansions".into(),
                limit: self.max_expansions,
            });
        }
        if self.expansion_counters.nodes.load(Relaxed) + g.nodes.len() > self.max_nodes {
            return Err(OrchestratorError::GlobalCapExceeded {
                cap: "max_nodes".into(),
                limit: self.max_nodes,
            });
        }
        self.expansion_counters.expansions.fetch_add(1, Relaxed);
        self.expansion_counters
            .nodes
            .fetch_add(g.nodes.len(), Relaxed);
        Ok(())
    }

    /// Execute one node to a terminal result. A `ModelCall`'s structural effect id
    /// is keyed by the node's **id** (`effect_id(&node.id.0, 0, 0)` — node ids are
    /// unique within a graph and namespaced across nesting, e.g. `"{sub}/n1"`), so
    /// a nested `Subgraph`'s inner `ModelCall` can never collide with an outer one
    /// (an empty-prefix, index-based id would, since each fresh `drive`'s ready-set
    /// index restarts at 0). A memoized `ModelCall` replays with no gateway call and
    /// no new journal event; a live one journals `NodeStarted → EffectRecorded →
    /// NodeCompleted`. An `Agent` node delegates to [`drive_agent`](Self::drive_agent),
    /// which owns its own per-turn journaling. A determinism violation propagates as
    /// `Err` (halting the run before any gateway call). `prior_outputs` carries the
    /// outputs of already-completed nodes this round advances past — a `Consolidate`
    /// reads its Map's result from it.
    ///
    /// `nested` is [`drive`](Self::drive)'s position flag, forwarded untouched to the one
    /// arm that cares — see that function's doc for why the human-backed-role rule is
    /// decided on position rather than on the calling function.
    async fn run_node(
        &self,
        run: RunId,
        node: &orchestrator_core::Node,
        fold: &Fold,
        prior_outputs: &HashMap<NodeId, serde_json::Value>,
        nested: bool,
    ) -> Result<NodeExec, OrchestratorError> {
        // The span is created by hand rather than with `#[tracing::instrument]`:
        // this function sits on the subgraph recursion path (`drive` → `run_node` →
        // `run_subgraph` → `drive`), and the attribute's `Instrumented` future
        // wrapper per level overflows the test stack in
        // `subgraph_nesting_beyond_max_depth_halts_loud`. A span + entered guard
        // in the future state adds no per-poll frame, so nesting stays cheap.
        let _span = tracing::span!(
            tracing::Level::INFO,
            "run_node",
            correlation_id = %run.0,
            node = %node.id.0
        );
        let _guard = _span.enter();
        match &node.kind {
            NodeKind::ModelCall { chain, payload } => {
                let eid = effect_id(&node.id.0, 0, 0);
                let ih = input_hash(chain, payload)?;

                if let Some((recorded_ih, output)) = fold.memo.get(&eid) {
                    if recorded_ih != &ih {
                        return Err(OrchestratorError::DeterminismViolation {
                            node: node.id.clone(),
                            effect_id: eid,
                        });
                    }
                    // Memoized: replay the recorded output — no gateway call, no
                    // new `EffectRecorded` (it is already in the journal). The
                    // output is materialized lazily (inline value, or a CAS blob).
                    return Ok(NodeExec::Completed(self.materialize(output).await?));
                }

                self.append(
                    run,
                    JournalEvent::NodeStarted {
                        node: node.id.clone(),
                    },
                )
                .await?;

                let request = build_request(chain, payload);
                // SP-DATA-5: the ModelCall producer routes through the single metered
                // chokepoint — the budget gate cannot be bypassed here.
                match self.dispatch_metered(&request, &fold.meter()).await {
                    Ok(Ok(response)) => {
                        // SP-4 s2: route through the shared redaction chokepoint so a
                        // ModelCall node whose model echoes a secret is scrubbed too.
                        let output = self.model_output(&response);
                        // `EffectRecorded.seq` is advisory: `append` assigns the
                        // authoritative outer `Seq`, and the resume fold orders
                        // events by that outer `(Seq, event)` from `load` — never by
                        // this in-event field — so it is set to 0 rather than the
                        // (circular) value `append` would return.
                        // AG-3 × AG-12: a failure to journal this PAID call is
                        // `SpendUnrecorded`, never a retryable journal fault.
                        self.record_paid_effect(run, &node.id, &output, |recorded| {
                            JournalEvent::EffectRecorded {
                                node: node.id.clone(),
                                effect_id: eid,
                                class: EffectClass::Pure,
                                input_hash: ih,
                                seq: 0,
                                output: recorded,
                                observation: None,
                                // SP-DATA-5: the ModelCall producer — the real usage the
                                // provider reported, converted at the boundary.
                                usage: fold.recorded_usage(&response),
                            }
                        })
                        .await?;
                        self.append(
                            run,
                            JournalEvent::NodeCompleted {
                                node: node.id.clone(),
                            },
                        )
                        .await?;
                        Ok(NodeExec::Completed(output))
                    }
                    // SP-DATA-5: the chokepoint refused before spending (budget
                    // exhausted ⇒ a durable HOTL pause; unmetered ⇒ a node failure).
                    // `record_refusal` already journaled it.
                    Ok(Err(refusal)) => match self.record_refusal(run, &node.id, refusal).await? {
                        dispatch::RefusalKind::Paused(reason) => Ok(NodeExec::Paused { reason }),
                        dispatch::RefusalKind::Failed(message) => Ok(NodeExec::Failed {
                            message,
                            output: None,
                        }),
                    },
                    Err(error) => match classify_gateway_error(
                        &error,
                        fold.attempts_for(&node.id),
                        self.max_transient_attempts,
                        self.clock.now(),
                    ) {
                        // SP-OPS-1.3: a transient fault with budget left. Appends BOTH
                        // the `NodeFailed` (this attempt's record, and what the bound is
                        // counted from — a pause alone would leave the loop unbounded)
                        // and the `RunPaused` the scheduler wakes on. The node re-attempts
                        // on that wake: it journaled no `EffectRecorded`, so it carries no
                        // memo.
                        GatewayDisposition::Retry {
                            resume_after,
                            reason,
                        } => {
                            self.append(
                                run,
                                JournalEvent::NodeFailed {
                                    node: node.id.clone(),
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
                            Ok(NodeExec::Paused { reason })
                        }
                        // A fully-gated chain that something can still clear (§11.2):
                        // durable pause (resumable), never a bare fail. On resume
                        // the node re-attempts (no `EffectRecorded` was journaled).
                        // `resume_after` is passed THROUGH rather than wrapped in
                        // `Some`: a timed gate carries its deadline, and a terminal
                        // gate naming a human action carries `None` — the HOTL class,
                        // woken by an operator's `force_wake` and never by the clock.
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
                            Ok(NodeExec::Paused { reason })
                        }
                        GatewayDisposition::Fail(message) => {
                            self.append(
                                run,
                                JournalEvent::NodeFailed {
                                    node: node.id.clone(),
                                    error: message.clone(),
                                },
                            )
                            .await?;
                            Ok(NodeExec::Failed {
                                message,
                                output: None,
                            })
                        }
                    },
                }
            }
            NodeKind::Agent {
                agent,
                input,
                phase,
                ..
            } => {
                let context = self.resolve_context(run, node).await?;
                match self
                    .drive_agent(
                        run,
                        &node.id,
                        agent,
                        input,
                        &context,
                        fold,
                        phase.as_deref(),
                        // The ONE site where SP-6 s3's human-backed role can be legal —
                        // and only when this drive is the RUN's own graph. `!nested`, not
                        // a hardcoded `true`: `drive_nested` re-enters `drive` → `run_node`
                        // for every `Subgraph`, `Branch` arm, `Loop`-`Subgraph` body and
                        // planner-spliced `Expand` graph, so a literal `true` here declared
                        // every one of those Agent nodes top-level. Review drove
                        // `Loop { body: Subgraph([Agent -> human]) }` against the literal
                        // and got two real journaled questions, at `lp/0/review` and
                        // `lp/1/review`.
                        !nested,
                    )
                    .await?
                {
                    AgentStep::Completed(output) => Ok(NodeExec::Completed(output)),
                    AgentStep::Failed(message) => Ok(NodeExec::Failed {
                        message,
                        output: None,
                    }),
                    AgentStep::Paused(reason) => Ok(NodeExec::Paused { reason }),
                }
            }
            NodeKind::Map { .. } => self.run_map(run, node, fold).await,
            NodeKind::Consolidate { .. } => {
                self.run_consolidate(run, node, prior_outputs, fold).await
            }
            NodeKind::Loop { .. } => self.run_loop(run, node, fold).await,
            NodeKind::Subgraph { .. } => self.run_subgraph(run, node, fold).await,
            NodeKind::Branch { .. } => self.run_branch(run, node, prior_outputs, fold).await,
            NodeKind::Expand { .. } => self.run_expand(run, node, fold).await,
            NodeKind::AwaitSignal { timeout, key, .. } => {
                self.run_await_signal(run, node, *timeout, key.as_deref(), fold)
                    .await
            }
            // SP-6 s2: the typed gate, over the SAME shared waiting machinery as
            // `AwaitSignal` above (`gate_precheck`/`wait_or_expire`/`pause_awaiting`).
            // Like every other arm here it fails the NODE rather than panicking — a panic
            // in this match is not local: it unwinds through `Scheduler::tick`, which has
            // already claimed a batch of runs and taken their leases, leaving
            // `(Waking, next_wake: None)` rows that every later `tick()` reclaims and
            // dies on again.
            NodeKind::HumanGate {
                options, timeout, ..
            } => {
                self.run_human_gate(run, node, options, *timeout, fold)
                    .await
            }
        }
    }

    /// Append one event, mapping a journal-backend error to a fatal
    /// `OrchestratorError::Journal` (strict — a journal write failure aborts the
    /// run; it is never swallowed). Returns the authoritative `Seq`.
    async fn append(&self, run: RunId, event: JournalEvent) -> Result<Seq, OrchestratorError> {
        // Clone for the post-journal hook match ONLY when hooks are wired, so the
        // no-hooks path stays allocation-free and byte-identical.
        let hook_event = self.hooks.as_ref().map(|_| event.clone());
        let seq = self
            .journal
            .append(run, event)
            .await
            .map_err(OrchestratorError::Journal)?;
        // Best-effort observability (§15). Fired AFTER a successful journal write
        // (a failed write surfaces its error and fires nothing). Because these fire
        // at the append site — which a resumed completed prefix does NOT re-hit
        // (fold-guarded) — hooks are replay-suppressed for free.
        if let (Some(h), Some(ev)) = (&self.hooks, &hook_event) {
            match ev {
                JournalEvent::RunStarted { .. } => h.on_run_started(run).await,
                JournalEvent::RunCompleted => h.on_run_completed(run).await,
                JournalEvent::RunPaused { reason, .. } => h.on_run_paused(run, reason).await,
                JournalEvent::NodeStarted { node } => h.on_node_started(run, node).await,
                JournalEvent::NodeCompleted { node } => h.on_node_completed(run, node).await,
                JournalEvent::NodeFailed { node, error } => {
                    h.on_node_failed(run, node, error).await
                }
                JournalEvent::NodeSkipped { node } => h.on_node_skipped(run, node).await,
                JournalEvent::ContextWrite { scope, key, .. } => {
                    h.on_context_write(run, scope, key).await
                }
                JournalEvent::PlanExpanded {
                    node,
                    subgraph,
                    node_plans,
                } => h.on_plan_expanded(run, node, subgraph, node_plans).await,
                JournalEvent::PlannerSelected { node, agent } => {
                    h.on_planner_selected(run, node, agent).await
                }
                // AG-2: the four ASKS. Each waiting kind journals its ask exactly once in
                // the node's life (folded first-wins; a resume re-pauses without
                // re-asking), so firing here is once-per-ask and replay-suppressed for
                // free, like every arm above. The DECISIONS have no executor write to
                // mirror (another process appends them) and are fired at the honouring
                // site instead — see `claim_decided_hook`; `LoopGateSettled` is fired
                // there too, after the decision it settles, so it is deliberately not here.
                JournalEvent::SignalAwaited { node, deadline } => {
                    h.on_signal_awaited(run, node, *deadline).await
                }
                // The one ask whose journaled payload is NOT already redacted: a
                // `HumanGate` journals its graph-authored menu as-is (that row is the menu
                // a decision is validated against, so it is not rewritten here). A
                // planner-emitted graph carries model-derived text, and every string a
                // hook hands an observer goes through the redactor — so the HOOK gets the
                // scrubbed names, the same ones `on_gate_decided`'s `option` carries.
                JournalEvent::GateAwaited {
                    node,
                    deadline,
                    options,
                } => {
                    let shown: Vec<orchestrator_core::GateOption> = options
                        .iter()
                        .map(|o| orchestrator_core::GateOption {
                            name: self.redact_text(o.name.clone()),
                            outcome: o.outcome,
                        })
                        .collect();
                    h.on_gate_awaited(run, node, *deadline, &shown).await
                }
                JournalEvent::AgentAwaited {
                    node,
                    deadline,
                    prompt,
                } => h.on_agent_awaited(run, node, *deadline, prompt).await,
                JournalEvent::LoopGateAwaited {
                    node,
                    deadline,
                    prompt,
                    menu,
                } => {
                    h.on_loop_gate_awaited(run, node, *deadline, prompt, menu)
                        .await
                }
                // AG-2 × AG-15: a confirm-before-run CALL's ask — journaled once per call
                // (first-wins, keyed by its effect id), so once per ask like the four above.
                // `arguments` was redacted before it was journaled; the tool name was not
                // (it is the row an operator matches a decision against), so it is
                // scrubbed here, as `GateAwaited`'s menu is.
                JournalEvent::ToolConfirmAwaited {
                    node,
                    effect_id,
                    tool,
                    arguments,
                    deadline,
                    ..
                } => {
                    let tool = self.redact_text(tool.clone());
                    h.on_tool_confirm_awaited(run, node, effect_id, &tool, arguments, *deadline)
                        .await
                }
                // AG-2 × AG-15: an escalation hop — journaled at most once per target per
                // node (the executor never re-escalates to an agent already in the chain),
                // so once per occurrence. The agent names pass through the same redactor.
                JournalEvent::AgentEscalated {
                    node,
                    from,
                    to,
                    deadline,
                } => {
                    let from = self.redact_text(from.clone());
                    let to = self.redact_text(to.clone());
                    h.on_agent_escalated(run, node, &from, &to, *deadline).await
                }
                _ => {}
            }
        }
        Ok(seq)
    }

    /// AG-2: claim THIS drive's right to fire a human-in-the-loop node's "decided" hook
    /// (`on_signal_received`/`on_gate_decided`/`on_agent_answered`), returning the hooks
    /// to fire it on — or `None`, in which case the caller fires nothing.
    /// `current` is the `Seq` of the decision row this drive is honouring (the
    /// caller's folded per-node seq, or — AG-8 #136 — its folded per-key seq when it
    /// completed through a business-level signal key).
    ///
    /// Called by `run_await_signal`, `run_human_gate` and `run_human_agent` at the moment
    /// they HONOUR an answer. Those kinds journal nothing when they complete, so every
    /// later drive of a still-live run re-completes them from the fold and reaches the same
    /// call; the decision row was appended by another process and cannot say which drive
    /// first acted on it. So the first hooked drive journals `DecisionHookFired { node,
    /// decision }` and every later drive, folding it, gets `None` while the fold still
    /// holds that decision — exactly once across resumes. A correction appended after it
    /// is a different row; the drive that honours it claims again, unless the row repeats
    /// the reported decision's content verbatim (an identical redelivery claims nothing).
    ///
    /// `None` when no hooks are wired, BEFORE any write: an unhooked executor journals
    /// exactly what it did before (`an_unhooked_run_journals_exactly_what_it_did_before`).
    ///
    /// Best-effort, deliberately bypassing [`append`](Self::append)'s strict error mapping:
    /// a hook must never affect execution, so a failed bookkeeping write never fails the
    /// node. It still RETURNS the hooks: the drive fires anyway, because skipping would
    /// LOSE the callback whenever no later drive reaches this claim — the honouring drive
    /// also finished the run, or honoured a `Fail` option that `gate_precheck` reads back
    /// from then on. The cost is a possible duplicate: with no marker, a later drive of a
    /// still-live run reports the same decision again (at-least-once on that edge). The
    /// row is written BEFORE the hook fires, matching every other hook's "after a
    /// successful journal write" — a crash between the two loses the callback rather than
    /// repeating it.
    async fn claim_decided_hook(
        &self,
        run: RunId,
        node: &NodeId,
        current: Option<Seq>,
        fold: &Fold,
    ) -> Option<&Arc<dyn OrchestratorHooks>> {
        let hooks = self.hooks.as_ref()?;
        if fold.decided_hook_fired(node, current) {
            return None;
        }
        self.mark_decided_hook(run, node, current, None).await;
        Some(hooks)
    }

    /// AG-2 × AG-15: [`claim_decided_hook`](Self::claim_decided_hook) for ONE
    /// confirm-before-run call's `on_tool_confirm_decided`, keyed by the call's effect id.
    ///
    /// Called by `confirm_tool_call` at the moment it HONOURS a decision — inside the
    /// deadline, about to run the approved call or refuse the rejected one. A memoized call
    /// never gets there again, but a call honoured and then left unrecorded does (the
    /// approved tool failed and the node re-attempts on resume; a stale Observation
    /// re-read), and it reads the same decision: the `DecisionHookFired { effect_id }` row
    /// written here is what keeps that drive from reporting it twice. Every rule of
    /// `claim_decided_hook` holds as written there — `None` with no hooks and before any
    /// write, an identical redelivery claims nothing, a correction claims again, and a
    /// failed write still fires.
    async fn claim_tool_confirm_hook(
        &self,
        run: RunId,
        node: &NodeId,
        eid: &EffectId,
        fold: &Fold,
    ) -> Option<&Arc<dyn OrchestratorHooks>> {
        let hooks = self.hooks.as_ref()?;
        if fold.tool_confirm_hook_fired(eid) {
            return None;
        }
        let decision = fold.tool_confirm_row(eid).map(|(seq, _)| seq);
        self.mark_decided_hook(run, node, decision, Some(eid.clone()))
            .await;
        Some(hooks)
    }

    /// AG-2: journal the `DecisionHookFired` bookkeeping row, best-effort — deliberately
    /// bypassing [`append`](Self::append)'s strict error mapping (see `claim_decided_hook`
    /// for why a failed write is logged and the hook fired anyway).
    async fn mark_decided_hook(
        &self,
        run: RunId,
        node: &NodeId,
        decision: Option<Seq>,
        effect_id: Option<EffectId>,
    ) {
        if let Err(error) = self
            .journal
            .append(
                run,
                JournalEvent::DecisionHookFired {
                    node: node.clone(),
                    decision,
                    effect_id,
                },
            )
            .await
        {
            tracing::warn!(
                node = %node.0,
                %error,
                "could not journal DecisionHookFired; firing the decided hook anyway \
                 (a later drive of a still-live run may report it again)"
            );
        }
    }

    /// Publish a completed node's output to the blackboard (§8): `put` it under
    /// `Run/node.id` (bytes → CAS, ref kept) and journal a `ContextWrite`.
    /// Fold-guarded — a memoized replay on resume (key already in `fold.context`)
    /// is skipped, so it never re-`put`s (which would collide) or re-journals. No
    /// context store wired ⇒ a no-op (behavior byte-identical).
    async fn publish_context(
        &self,
        run: RunId,
        node_id: &NodeId,
        output: &serde_json::Value,
        fold: &Fold,
    ) -> Result<(), OrchestratorError> {
        let Some(ctx) = &self.context else {
            return Ok(());
        };
        let key = ContextKey(node_id.0.clone());
        if fold.context.contains_key(&(Scope::Run, key.clone())) {
            return Ok(());
        }
        let r = ctx.put(run, Scope::Run, key, output.clone()).await?;
        self.append(
            run,
            JournalEvent::ContextWrite {
                scope: r.scope.clone(),
                key: r.key.clone(),
                content: r.content.clone(),
                summary: r.summary.clone(),
                seq: 0,
            },
        )
        .await?;
        Ok(())
    }

    /// Rehydrate the injected blackboard from folded `ContextWrite`s on resume —
    /// `insert_ref` only, no blob load; the CAS persists across the crash seam, so
    /// a later `load` reads the value back. No context store wired ⇒ a no-op.
    async fn rehydrate_context(&self, run: RunId, fold: &Fold) -> Result<(), OrchestratorError> {
        let Some(ctx) = &self.context else {
            return Ok(());
        };
        for r in fold.context.values() {
            ctx.insert_ref(run, r.clone()).await?;
        }
        Ok(())
    }

    /// Resolve a node's dependency context from the blackboard (§8, D2): the
    /// Run-scoped output of each **`Hard`** dependency, in declared order. Reads
    /// are restricted to `Hard` deps (not all declared deps, and not all-Run) so a
    /// resume is replay-stable: a `Hard` dep must have `Completed` — and therefore
    /// published its `ContextWrite` — before this node runs, so its entry is
    /// present and value-stable across a resume, and the resolved context (hence
    /// the agent prompt and its input-hash) is byte-identical.
    ///
    /// `Soft` deps are deliberately EXCLUDED: a `Soft` dep only needs to be
    /// terminal, which includes `Failed`/`Skipped` (no `ContextWrite`). Since a
    /// failed/skipped node carries no memo and re-runs on resume, its terminal
    /// state — and thus its blackboard presence — can flip across a crash, which
    /// would change a dependent's prompt and trip the determinism fence. Reading
    /// only `Hard` deps keeps the resolved context a pure function of the journal.
    /// No store ⇒ empty.
    async fn resolve_context(
        &self,
        run: RunId,
        node: &orchestrator_core::Node,
    ) -> Result<Vec<(ContextKey, serde_json::Value)>, OrchestratorError> {
        let Some(ctx) = &self.context else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for dep in &node.deps {
            if dep.kind != orchestrator_core::EdgeKind::Hard {
                continue;
            }
            let key = ContextKey(dep.on.0.clone());
            if let Some(r) = ctx.get(run, Scope::Run, key.clone()).await? {
                out.push((key, ctx.load(&r).await?));
            }
        }
        Ok(out)
    }
}

/// The terminal result of one `Agent` node: a completed output, a node-level
/// failure (budget/max-steps/gateway/tool) already journaled as `NodeFailed`, or
/// a durable **pause** — an in-doubt Mutation whose reconcile was `Indeterminate`
/// (§7.3), journaled as `RunPaused`, never blindly applied.
enum AgentStep {
    Completed(serde_json::Value),
    Failed(String),
    Paused(String),
}

/// The terminal result of one scheduled node (any kind): its completed output,
/// or a node-level failure already journaled as `NodeFailed`. A determinism
/// violation is not a `NodeExec` — it propagates as `Err` and halts the run.
///
/// `Failed.output` carries a node's result even on failure — a `Map` that fails
/// its aggregation still attaches its failure manifest so it reaches
/// `RunOutcome`, never dropped (§3.4). `ModelCall`/`Agent` failures carry `None`.
enum NodeExec {
    Completed(serde_json::Value),
    Failed {
        message: String,
        output: Option<serde_json::Value>,
    },
    /// The node halted on a durable pause (§7.3) — the run stops resumable (no
    /// `RunCompleted`), never blindly applying the in-doubt effect.
    Paused {
        reason: String,
    },
}

#[cfg(test)]
mod tests;
