use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::content::{ContentRef, Digest, EffectOutput};
use crate::effect::{EffectClass, EffectId};
use crate::error::JournalError;
use crate::graph::{GateOption, Graph};
use crate::ids::{NodeId, RunId, Seq};
use crate::plan::NodePlan;

/// The durable journal format / effect-id scheme version. A persisted journal stamped with a
/// different value fences loudly on resume (never a silent mis-fold). Bump on any effect-id or
/// journal-serialization break.
pub const FORMAT_VERSION: i32 = 1;

/// The largest human-supplied answer, and the largest AUTHORED half of a journaled
/// question, in bytes.
///
/// **Not the whole journaled question** — that is bounded by
/// `MAX_HUMAN_TEXT_BYTES + MAX_HUMAN_CONTEXT_BYTES`, and the summary line used to say
/// otherwise while the body below said the opposite twenty lines later. The conflation is
/// the exact one this constant's own doc exists to prevent, so it is corrected at the first
/// sentence rather than only in the small print.
///
/// SP-6 s3. It lives in `orchestrator-core` because BOTH the executor and `torii` need
/// it and neither can borrow the other's bound. `torii` already has one —
/// `cmd::run::MAX_PAYLOAD_BYTES`, enforced by `cmd::run::check_payload_size` — but the
/// executor cannot reach it: the `torii` CLI (sensei-hq/torii) depends on `sensei-orchestrator` and
/// `sensei-orchestrator-core`, so a dependency the other way is a CYCLE the crate graph
/// cannot express, not merely a visibility problem. (`check_payload_size` is also
/// `pub(crate)`, and takes a `serde_json::Value` rather than a `&str` — but the cycle is
/// what makes reuse impossible.) One constant here, two call sites, no duplicated
/// number.
///
/// 4 KiB matches `torii`'s `MAX_PAYLOAD_BYTES` and the executor's default
/// `cas_threshold` (`Executor::new`, `executor/mod.rs`). The bound is load-bearing
/// rather than theoretical for the PROMPT: the AUTHORED part of a question is the system
/// prompt plus every activated skill plus the node's input, routinely multi-KB.
///
/// **It bounds the AUTHORED part of a question only — never the whole composed question.**
/// The whole-slice review of s3 found it charged against the rendered `## Context` section
/// too, and that section is RUN DATA: `assemble_prompt` renders every Hard dependency's
/// full materialized output into it verbatim. A human-backed node downstream of any node
/// that produced ~1000 tokens therefore failed TERMINALLY, after the upstream tokens were
/// already spent, with a message naming three config fields that were not the cause. See
/// [`MAX_HUMAN_CONTEXT_BYTES`], which is the bound that half gets, and the reason the two
/// are different numbers with different failure modes.
pub const MAX_HUMAN_TEXT_BYTES: usize = 4096;

/// The largest rendered `## Context` section a journaled question may carry, in bytes.
///
/// SP-6 s3, added by the whole-slice review. It exists because the `## Context` section has
/// a DIFFERENT OWNER from the rest of the question: the agent's `system_prompt`, its skill
/// bodies and the node's input are written by the config author, who can trim them, while
/// `## Context` is whatever the upstream nodes happened to produce. Bounding a value nobody
/// can bound at config time with a bound whose breach is a terminal `NodeFailed` makes an
/// ordinary verbose model answer unrecoverable — and the executor's own default
/// `cas_threshold` is 4096, i.e. this codebase already treats a >4 KiB effect output as
/// normal enough to warrant CAS splitting rather than refusal.
///
/// So the two halves are bounded by two different RULES, not just two numbers: the authored
/// half fails loudly against [`MAX_HUMAN_TEXT_BYTES`] (a config error, actionable), and this
/// half is TRUNCATED per dependency with a visible marker (run data, degraded honestly). The
/// durable row stays bounded either way, which was the cap's real justification: a question
/// is re-decoded by every drive, every `torii run list-paused` and every fold for the life
/// of the run.
///
/// 32 KiB — eight times the answer cap. Generous enough that the ordinary case this was
/// found by (one verbose upstream model answer) is never truncated at all, and small enough
/// that a person can still read the row and a `jsonb` column is not being used as a blob
/// store. A human-backed question is bounded overall by
/// `MAX_HUMAN_TEXT_BYTES + MAX_HUMAN_CONTEXT_BYTES`.
pub const MAX_HUMAN_CONTEXT_BYTES: usize = 32 * 1024;

/// The largest signal payload (AG-8 #138), in JSON bytes — the `payload` of a
/// `SignalReceived` or `SignalReceivedKey`, measured on its serialized form.
///
/// Same argument as the question bounds above: a signal payload is a durable
/// journal row that is re-decoded by every drive, every fold and every
/// `torii run list-paused` for the life of the run, and it becomes the awaiting
/// node's output — so an unbounded payload is both a blob and a context-window
/// risk downstream. And the same RULE as the authored half of a question, not
/// the context half's truncation: an operator's decision is never silently cut
/// — an oversized append fails loudly ([`JournalError::PayloadTooLarge`]) and
/// nothing is written. This is an append-time bound, not a serialization
/// change: [`FORMAT_VERSION`] is untouched and old journals load unchanged;
/// the cap binds new writes only (rows already journaled oversized still fold).
///
/// 4 KiB matches [`MAX_HUMAN_TEXT_BYTES`] and torii's `MAX_PAYLOAD_BYTES` — one
/// number for "a human-supplied answer" everywhere.
pub const MAX_SIGNAL_PAYLOAD_BYTES: usize = 4096;

/// A compacted per-child record (§5.3): after a `Map`'s `Consolidate` completes,
/// each child's full `EffectRecorded` collapses to this small shape and leaves
/// the hot fold path. The child's content stays retrievable from the
/// `ContentStore` by [`digest`](CompactChild::digest) — never dropped. The
/// `input_hash` lets the resume fold rebuild the child's memo entry (as a
/// content ref) so a replay still re-spends nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactChild {
    pub index: usize,
    pub status: ChildStatus,
    /// The content address of the child's output — `Some` for an `Ok` child,
    /// `None` for a `Failed` one (which never journaled an output).
    pub digest: Option<Digest>,
    /// The child effect's determinism key (`Ok` children only) — feeds memo
    /// reconstruction on resume.
    pub input_hash: Option<String>,
    /// SP-DATA-5: the tokens the child's own `EffectRecorded` carried, kept here
    /// because that record is being DELETED.
    ///
    /// Without it a `Consolidate` over a `ModelCall` `Map` erased that Map's spend
    /// from the durable ledger permanently: the next drive folded a base short by the
    /// children's tokens and the run spent past its cap with nothing loud anywhere —
    /// the same "counter restarts at zero" failure the journal-as-ledger design
    /// exists to prevent. Compaction is a representation change; it must be
    /// spend-preserving, exactly as it is already memo-preserving via `digest` +
    /// `input_hash`.
    ///
    /// `None` for a `Failed` child (it journaled no record) and for any pre-fix
    /// `MapCompacted`, which still deserializes and folds as it always did — those
    /// runs' children's spend is already gone and this cannot invent it.
    #[serde(default)]
    pub usage: Option<crate::budget::TokenUsage>,
}

/// A compacted child's terminal status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChildStatus {
    Ok,
    Failed,
}

/// Provenance + freshness of an `Observation` effect (§7.1). `content_hash` (the
/// third provenance element) is derived — the recorded output's digest — not stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservationMeta {
    pub fetched_at: chrono::DateTime<chrono::Utc>,
    pub ttl_secs: u64,
    pub source: String,
}

/// An append-only event in a run's durable journal. Folding a run's events
/// reconstructs its state for deterministic resume.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum JournalEvent {
    RunStarted {
        version: String,
        /// SP-DATA-5: the run's token cap, journaled so a cross-process resume folds
        /// the SAME cap. `None` (and any pre-SP-DATA-5 journal) ⇒ unbudgeted, and the
        /// gate never fires — byte-identical to before.
        #[serde(default)]
        budget: Option<crate::budget::TokenBudget>,
        /// AG-12: the run's MONEY cap, in micro-dollars, alongside (or instead of) the
        /// token cap. `None` (and every pre-AG-12 journal) ⇒ no money cap. Skipped when
        /// `None`, so a run without one serializes byte-identically to before.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        money_budget: Option<crate::budget::MoneyBudget>,
        /// #193: who submitted the run, journaled so the answer APIs can honor
        /// "the issuer may always answer" without trusting the executor's
        /// current configuration. `None` (and every pre-#193 journal) ⇒ no
        /// issuer — the approver-list match then stands alone. Skipped when
        /// `None`, so a run without one serializes byte-identically to before;
        /// additive, like the caps above: [`FORMAT_VERSION`] stays 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        issuer: Option<crate::principal::Principal>,
    },
    NodeStarted {
        node: NodeId,
    },
    EffectRecorded {
        node: NodeId,
        effect_id: EffectId,
        class: EffectClass,
        input_hash: String,
        /// Advisory: `append` assigns the authoritative outer `Seq`, and the
        /// resume fold orders by that `(Seq, event)` from `load` — never by this
        /// field. Producers set it to `0` ("unset"), never a position.
        seq: Seq,
        /// The effect's output, carried **inline** for small payloads or as a
        /// content-addressed [`ContentRef`] for
        /// over-threshold ones (§7.4). The fold reads this without loading blobs.
        output: EffectOutput,
        /// Set only for `Observation` effects (§7.1): freshness + provenance so a
        /// resume can decide replay-vs-re-read. `None` for Pure/Mutation.
        observation: Option<ObservationMeta>,
        /// SP-DATA-5: tokens this effect actually consumed, as reported by the
        /// provider. Rides on THIS event rather than its own so spend and the effect
        /// it belongs to land in ONE atomic append — two appends could be torn by a
        /// crash. `None` for non-model effects and for any pre-SP-DATA-5 journal.
        #[serde(default)]
        usage: Option<crate::budget::TokenUsage>,
    },
    /// The intent phase of a two-phase `Mutation` (§7.3), appended BEFORE the side
    /// effect. On resume an `EffectIntent` with no matching `EffectRecorded` is
    /// IN-DOUBT → reconcile, never blind re-run or blind memoize.
    EffectIntent {
        node: NodeId,
        effect_id: EffectId,
        idempotency_key: String,
        args_hash: String,
        /// Same advisory meaning as `EffectRecorded.seq`: `append` assigns the
        /// authoritative outer `Seq`; producers set this to `0` ("unset").
        seq: Seq,
    },
    NodeCompleted {
        node: NodeId,
    },
    NodeFailed {
        node: NodeId,
        error: String,
    },
    /// A node was skipped without running because a `Hard` dependency ended
    /// `Failed` or `Skipped` — cascade-skip (§3.3). Journaled so a skip is never
    /// silent; surfaced in `RunOutcome.skipped`.
    NodeSkipped {
        node: NodeId,
    },
    /// A `Map` node fanned out over `child_count` items (§3.4). The child
    /// manifest is fixed by the node's `over`, so this is deterministic and
    /// order-independent; each child's own effects follow under the structural
    /// path `"{node}/{i}"`.
    MapExpanded {
        node: NodeId,
        child_count: usize,
    },
    /// A completed `Map`'s per-child `EffectRecorded` records were compacted
    /// (§5.3) once its `Consolidate` finished: the children collapse to a small
    /// `{index, status, digest}` manifest (content stays addressable in the CAS).
    /// The fold rebuilds the children's memo (as content refs) from this, so the
    /// Map replays on resume without re-spending.
    MapCompacted {
        node: NodeId,
        children: Vec<CompactChild>,
    },
    /// A completed `Agent` node's Pure model-turn `EffectRecorded` records were
    /// compacted (AG-8 #149) once the agent completed: the turns collapse to a
    /// small `{index, status, digest}` manifest (turn content stays addressable
    /// in the CAS). Tool effects stay verbatim — their side effects must stay
    /// addressable for reconcile-on-resume. The fold rebuilds the turns' memo
    /// entries (as content refs) from this, so a compacted agent replays its
    /// turns on resume without re-spending.
    AgentCompacted {
        node: NodeId,
        turns: Vec<CompactChild>,
    },
    /// A runtime graph expansion (§7.2/§7.6/§10.3): node `node` produced `subgraph`.
    /// Journaled BEFORE the nested graph is driven, so a crash mid-expansion resumes
    /// with the identical structure. The resume fold reconstructs the spliced graph
    /// from this — the memo, but for graph structure. `subgraph` carries LOCAL ids
    /// (namespaced under `node` at drive time), so the event is position-independent.
    PlanExpanded {
        node: NodeId,
        subgraph: Graph,
        /// Per-node plan metadata (local ids) — the self-describing side-map (§4.1).
        /// Serde-default so a pre-4A `PlanExpanded` (no field) still deserializes.
        #[serde(default)]
        node_plans: HashMap<NodeId, NodePlan>,
    },
    /// The planner-selection decision (SP-3 s4B): node `node` selected planner
    /// `agent`. Journaled BEFORE driving the planner, so a mid-plan resume reuses the
    /// same planner — the memo for the selection (symmetric with `PlanExpanded`).
    PlannerSelected {
        node: NodeId,
        agent: crate::registry::AgentRef,
    },
    /// A shared-scope blackboard publish (§8). Journaled so a resume rebuilds the
    /// `ContextStore` (as refs, no blob load) via
    /// [`ContextStore::insert_ref`](crate::context::ContextStore::insert_ref). The
    /// `content` is a CAS ref — never an inline blob.
    ContextWrite {
        scope: crate::context::Scope,
        key: crate::context::ContextKey,
        content: ContentRef,
        summary: Option<String>,
        seq: Seq,
    },
    RunCompleted,
    RunPaused {
        reason: String,
        resume_after: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// A resume crossed a moved registry generation (AG-8 #163): the pinned
    /// config generation (`#cfg` suffix of the version) differed between the
    /// recorded `RunStarted.version` and the resuming executor's, with the
    /// base version identical — so the resume re-pinned to the current
    /// generation instead of fence-refusing. Journaled (not just logged) so the
    /// generation a run is executing under, and why it changed, stay visible
    /// after the fact. A terminal run never gets one: nothing re-executes.
    RunRePinned {
        old_version: String,
        new_version: String,
    },
    /// SP-DATA-5: an operator raised (or lowered) the run's cap. Required, not
    /// cosmetic: the budget is journaled on `RunStarted`, so without this a woken run
    /// folds the ORIGINAL cap and immediately re-pauses — permanently stuck. Latest
    /// value wins; lowering below current spend is a legitimate way to halt a run.
    BudgetRaised {
        new_total_tokens: u64,
    },
    /// AG-12: an operator (or torii, re-deriving a run's limit from its caps) moved the
    /// run's MONEY cap. The money twin of [`BudgetRaised`](Self::BudgetRaised), with the
    /// same semantics: latest value wins, and lowering below current spend halts the run.
    ///
    /// **It moves a money cap; it never introduces one.** On a run whose
    /// `RunStarted.money_budget` is `None` the fold ignores it. Cost is ledgered only
    /// while a money cap is in force (see `TokenUsage::cost_micro_usd`), and a drive
    /// already in flight when the raise is appended folded "no cap" at its start, so
    /// every call it makes journals no cost — spend no later fold can recover. A cap
    /// introduced that way would be reported over spend it never counted. A run that
    /// needs a money cap must be submitted with one.
    ///
    /// Its own variant rather than an optional field on `BudgetRaised`, because the two
    /// caps are independent: `BudgetRaised.new_total_tokens` is required, so a money-only
    /// raise expressed there would have to restate (or invent) a token cap, and a
    /// money-only run would acquire one.
    MoneyBudgetRaised {
        new_total_micro_usd: u64,
    },
    /// SP-6 s1: an `AwaitSignal` node began waiting, recording its ABSOLUTE deadline.
    ///
    /// This exists as its own node-keyed event rather than relying on
    /// `RunPaused.resume_after` because that field is not node-keyed and a run pauses
    /// for many unrelated reasons over its life. Recording the absolute instant here is
    /// what stops the deadline being recomputed as `now + timeout` on every resume —
    /// which would push it forward forever, so a run force-woken every ten minutes with
    /// a one-hour timeout would NEVER expire.
    SignalAwaited {
        node: NodeId,
        deadline: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// SP-6 s1: an external signal arrived for an `AwaitSignal` node. Folded by node id,
    /// so the node reads its answer and never re-asks — the same shape
    /// `PlannerSelected` uses for a planner choice. Last delivery wins while the node is
    /// still paused; once it has completed, the node is folded complete and never
    /// re-executes, so a later signal changes nothing.
    ///
    /// `actor` is the authenticated decider when the signal came through
    /// `Executor::answer_signal` (#193): the engine authorized the principal
    /// against the node's approver list and the run's issuer BEFORE appending
    /// this row, and recorded the principal's id. `None` means no decider
    /// was recorded — a machine or internal signal (a raw journal append, or
    /// a producer that predates #193). A raw journal append is still free
    /// text — anyone who can reach the journal can write any `actor` — so
    /// the guarantee is scoped to the answer API, not to this field.
    /// `#[serde(default)]`: a stored row without the field deserializes as
    /// `None`.
    SignalReceived {
        node: NodeId,
        payload: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
    },
    /// AG-8 #136: a business-level signal arrived, addressed by the key an
    /// `AwaitSignal` node declares on itself (the `key` field of
    /// `NodeKind::AwaitSignal`) rather than by node id. Folded LAST-wins per key,
    /// exactly like `SignalReceived` is folded per node: an operator can correct a mistaken
    /// delivery before the run resumes. At most one node declares a given key
    /// (`Graph::validate_dag` rejects a shared key), so this resolves to one
    /// node — and answers ONLY an `AwaitSignal`. A `HumanGate` is answerable
    /// ONLY by [`JournalEvent::GateDecided`], so this bypasses no menu
    /// validation, for the same reason `SignalReceived` does not.
    ///
    /// `actor` is the authenticated decider when the signal came through
    /// `Executor::answer_signal_key` (#193): the engine authorized the
    /// principal against the declaring node's approver list and the run's
    /// issuer BEFORE appending this row, and recorded the principal's id.
    /// `None` means no decider was recorded — a machine or internal signal
    /// (a raw journal append, or a producer that predates #193). A raw
    /// journal append is still free text — anyone who can reach the journal
    /// can write any `actor` — so the guarantee is scoped to the answer API,
    /// not to this field. `#[serde(default)]`: a stored row without the
    /// field deserializes as `None`.
    SignalReceivedKey {
        key: String,
        payload: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
    },
    /// SP-6 s2: a `HumanGate` has begun asking, carrying the MENU the human was shown.
    ///
    /// The options are journaled rather than re-read from the graph for the same reason
    /// s1 journals the deadline: a human was shown a menu, and validating their answer
    /// against a *different* menu later is simply wrong. Nothing BINDS the graph handed
    /// to a later `Executor::start` to the one the human was shown: there is no graph
    /// fence (the SP-DATA-2 config-version fence covers the registry, not the graph),
    /// and the executor cannot see `SchedulerStore` at all — so an author who edits the
    /// graph between drives silently rewrites the menu unless the offer is journaled
    /// here. (`scheduled_runs.graph` happens to hold a copy on the `worker serve` path,
    /// but the executor cannot read it — that table is the scheduler's, not the
    /// executor's.)
    ///
    /// The full [`GateOption`]s, not just their names: the OUTCOME the human was shown
    /// ("reject will stop the run") is as much a part of the offer as the name. If only
    /// names were journaled, an author flipping `reject` from `Fail` to `Complete` after
    /// a human rejected would silently change what their recorded answer MEANT.
    ///
    /// FIRST record wins when folded, exactly as `SignalAwaited` does — overwriting the
    /// deadline is the never-expires bug.
    GateAwaited {
        node: NodeId,
        deadline: Option<chrono::DateTime<chrono::Utc>>,
        options: Vec<GateOption>,
    },
    /// SP-6 s2: a human picked one of a `HumanGate`'s options.
    ///
    /// A `HumanGate` is answerable ONLY by this event, never by `SignalReceived` — if a
    /// raw signal could answer one, `torii run signal --payload '{}'` would bypass every
    /// validation the slice adds.
    ///
    /// `actor` is the authenticated decider when the decision came through
    /// `Executor::answer_gate` (#193): the engine authorized the principal
    /// against the node's approver list and the run's issuer BEFORE appending
    /// this row, and recorded the principal's id. A raw journal append is
    /// still free text — anyone who can reach the journal can write any
    /// `actor` — so the guarantee is scoped to the answer API, not to this
    /// field. `note` is `Option` because a `Complete` decision legitimately
    /// has none; the CLI separately requires one for a `Fail` option (a
    /// documentation rule, not a safety rule).
    GateDecided {
        node: NodeId,
        option: String,
        actor: String,
        note: Option<String>,
    },
    /// SP-6 s3: a human-backed `Agent` node has begun asking, carrying the QUESTION.
    ///
    /// The prompt is journaled rather than recomposed, for two of the three reasons s2
    /// journals the menu on [`JournalEvent::GateAwaited`] — but NOT for its third, which
    /// does not transfer and must not be repeated here.
    ///
    /// It DOES transfer that an operator must be able to read the question off the
    /// journal alone. Recomposing it needs `assemble_prompt` (`orchestrator`), which
    /// takes a resolved `Registry` AND the run's already-materialized dependency
    /// outputs for its `## Context` section; `torii`'s read path has neither — the light
    /// boot tier carries a `ConfigStore` (raw config rows, for `config diff`)
    /// and a journal, not a `Registry`, a blackboard, or the executor. And it DOES
    /// transfer that fixing the question at ask time is what lets a late answer be
    /// honoured against the question actually given.
    ///
    /// What does NOT transfer is s2's drift argument. s2 journals the menu because
    /// nothing fences the GRAPH between drives. The REGISTRY is fenced: the SP-DATA-2
    /// config-version fence pins `{version}#cfg{generation}` on `RunStarted`, so a
    /// `config push` that changes an agent's `system_prompt` or skills bumps the
    /// generation and the paused run's next drive is REFUSED with
    /// `VersionFenceMismatch` — it never resumes at all, let alone with a recomposed
    /// question (`Executor::pinned` + the fence in `start_inner`; proven by
    /// `reload_bumps_the_run_version_and_fences_in_flight_resume`, and it is why
    /// SP-DATA-4's review found that a `config push` terminally strands every paused
    /// run). Claiming a silent re-ask here would invert that: the failure mode config
    /// drift actually produces is loud refusal, not a second human seeing a different
    /// question.
    ///
    /// It carries the MODEL-EQUIVALENT question, which is more than `assemble_prompt`'s
    /// output: the agent's `system_prompt`, plus each activated skill's body, plus the
    /// rendered `## Context` section of resolved dependency outputs, plus `\n\n## Task\n`
    /// and the node's INPUT. The input is there because `assemble_prompt` never returns it —
    /// it takes the query only to evaluate `activation.is_active`, and the model path
    /// supplies it separately as the first user message — so a question without it asked a
    /// reviewer about a contract nobody named. Design §5.4's rule is one-directional: never
    /// show the human LESS than the model would have had. (An earlier version of this
    /// paragraph described `assemble_prompt`'s output alone, which stopped being true when
    /// s3's own Task 4 review added the `## Task` section.)
    ///
    /// A writer MUST bound it before appending — an unbounded question is a durable write,
    /// re-decoded by every drive, every `torii run list-paused` and every fold for the life
    /// of the run — but **by two different rules for its two halves**, because they have two
    /// different owners:
    ///
    /// - the AUTHORED bytes (`system_prompt` + skills + the node input) against
    ///   [`MAX_HUMAN_TEXT_BYTES`], loudly, since a config author can trim them;
    /// - the `## Context` bytes against [`MAX_HUMAN_CONTEXT_BYTES`], by TRUNCATION with a
    ///   visible marker, since they are whatever the upstream nodes produced and no operator
    ///   can bound them at config time.
    ///
    /// Charging one cap against both is not a smaller version of this rule; it is a
    /// different behaviour, and it was the s3 whole-slice review's worst finding — an
    /// ordinary verbose upstream killed the node terminally after its tokens were already
    /// spent. See [`MAX_HUMAN_CONTEXT_BYTES`].
    ///
    /// A writer must also REDACT it before appending (design §6), and `run_human_agent`
    /// does: it runs the executor's own redactor over the WHOLE composed question and
    /// appends that value. s3 originally shipped `prompt: prompt.to_string()`, which let a
    /// credential in a `system_prompt` or a skill body into the JOURNAL in the clear —
    /// nothing between the authored config and this append scrubs it (`torii config push`
    /// redacts nothing). s3's own note called this row "the one place" such a credential
    /// reached durable storage; it is not, since the agent's markdown and the
    /// `config_agents` jsonb hold it verbatim already. It is the last door into the copy
    /// that is read BACK. The residue worth knowing: `Executor::with_redactor` is opt-in and
    /// defaults to `None`, so a library embedder that wires no redactor still writes the
    /// question as composed.
    ///
    /// FIRST record wins when folded, exactly as `SignalAwaited`/`GateAwaited` do —
    /// overwriting the deadline is the never-expires bug s1 documents.
    AgentAwaited {
        node: NodeId,
        deadline: Option<chrono::DateTime<chrono::Utc>>,
        prompt: String,
    },
    /// SP-6 s3: a human answered a human-backed `Agent` node.
    ///
    /// `text` becomes the node's output under the `"text"` key — deliberately the same
    /// key a model-backed `Agent` produces (`finish_agent`, `executor/agent.rs`), so
    /// every existing reader of that key consumes a human answer without knowing it was
    /// human: [`BranchCond::TextContains`](crate::graph::BranchCond::TextContains) and
    /// [`LoopGate::TextContains`](crate::graph::LoopGate::TextContains) both read
    /// `output["text"]`, and a dependent's `## Context` section renders the output as-is.
    ///
    /// `actor` is the authenticated answerer when the answer came through
    /// `Executor::answer_agent` (#193): the engine authorized the principal
    /// against the node's approver list and the run's issuer BEFORE appending
    /// this row, and recorded the principal's id. A raw journal append is
    /// still free text — anyone who can reach the journal can write any
    /// `actor` — so the guarantee is scoped to the answer API, not to this
    /// field. It matters more here than on [`JournalEvent::GateDecided`]: a
    /// gate's actor is an audit trail, whereas this one is recorded alongside
    /// text that lands in the node's OUTPUT and so flows on into downstream
    /// model prompts.
    ///
    /// **`actor` is part of the node's OUTPUT, not journal-only attribution.** The
    /// completed node yields `{"text", "actor"}` (design §4 / AC2) — a SECOND canonical
    /// Agent-node shape alongside the model-backed `{"model", "text"}`. That is a
    /// decision the writer of this event cannot make alone, because the executor
    /// re-projects Agent outputs on the terminal-resume path
    /// (`project_agent_outputs`, `orchestrator::executor::support`), and its original
    /// rewrite-everything-to-`{model, text}` rule would have dropped the `actor` and
    /// invented `model: null` — but only on that ONE path, so the same finished run
    /// would report a different output depending on when it was read. That function now
    /// passes an output carrying an `actor` through untouched. A writer changing this
    /// event's field set must keep the two in step.
    AgentAnswered {
        node: NodeId,
        text: String,
        actor: String,
    },
    /// SP-6 s4: a `GateSpec::Human` loop gate has begun asking, carrying the QUESTION and
    /// the MENU it published.
    ///
    /// The menu is journaled for s2's reason, which transfers exactly: an operator's
    /// answer must keep meaning what it meant when they were asked, and nothing BINDS
    /// the graph handed to a later `Executor::start` to the one the human was shown.
    /// There is no graph fence (the SP-DATA-2 config-version fence covers the registry,
    /// not the graph), so reading the graph's menu at decision time would let an author
    /// flip an option's `stops` after a human picked it and silently invert their
    /// decision. The concrete vector on the shipped `worker serve` path is the
    /// `scheduled_runs.graph` row, which `Scheduler::tick` re-drives from and an operator
    /// can edit between drives; a library embedder simply passing a different `Graph` to
    /// the next `start` is the same hazard with no table involved.
    ///
    /// The general form is deliberate. An earlier version of this paragraph enumerated
    /// three vectors and two of them were false, which is worse than saying less: a
    /// resubmitted `run submit` cannot re-drive an existing run at all (`cmd::run::submit`
    /// pre-checks `Scheduler::status`, and `SchedulerStore::enqueue` is the real guard —
    /// `on conflict do nothing` plus a `rows_affected == 0` error), and a runtime `Expand`
    /// subgraph is the ONE path that is bound, since `PlanExpanded` journals the subgraph
    /// before it is driven and `drive_expand_with` reuses `fold.expansions` verbatim
    /// rather than re-invoking the planner. (`Expand` is still a TRUST point — an
    /// untrusted planner can author the menu in the first place, see design §7 — but it
    /// is not a DRIFT point, and conflating the two is what made the list wrong.)
    ///
    /// The prompt is journaled for s3's reason: an operator must be able to read the
    /// question off the journal alone, and `torii`'s read path has no `Registry` and no
    /// blackboard with which to recompose it.
    ///
    /// `prompt` carries the same MODEL-EQUIVALENT question
    /// [`JournalEvent::AgentAwaited`] does, so it inherits that variant's writer
    /// obligations verbatim — they are restated here rather than left to a pointer,
    /// because a writer who adds a second append site reads THIS doc:
    ///
    /// - **Bound it by two rules, not one.** The AUTHORED bytes (the role's
    ///   `system_prompt` + activated skill bodies + the menu-derived `## Task` ask) fail
    ///   LOUDLY over [`MAX_HUMAN_TEXT_BYTES`]; the `## Context` bytes are TRUNCATED with a
    ///   visible marker against [`MAX_HUMAN_CONTEXT_BYTES`]. Charging one cap against both
    ///   is not a smaller version of the rule but a different behaviour, and it was the s3
    ///   whole-slice review's worst finding — an ordinary verbose upstream killed the node
    ///   terminally after its tokens were already spent. It bites harder here than at s3's
    ///   site: a loop gate's `## Context` is a model iteration's output essentially
    ///   always.
    ///
    ///   The third authored term is where this restatement is NOT verbatim, and getting it
    ///   verbatim was a bug in an earlier version of this bullet. At `AgentAwaited`'s site
    ///   the third term is the node INPUT; at a loop gate's it is `gate_ask(menu)`, the ask
    ///   synthesized from the option names, and the iteration output is the whole of the
    ///   `## Context` half. Naming the iteration data as the loudly-capped term inverts the
    ///   rule the bullet exists to state — which is why the executor's own failure message
    ///   says "trim the gate role's system prompt, its skills, or the menu option names".
    /// - **REDACT it before appending** (design §6), through the executor's own
    ///   `Redactor`, then clamp — `[REDACTED]` is longer than the shortest span it
    ///   replaces. Nothing upstream scrubs the authored halves: `torii config push` writes
    ///   an agent's `system_prompt` and a skill's body to `config_agents`/`config_skills`
    ///   as jsonb, verbatim. So this is the last unscrubbed door into the JOURNAL for a
    ///   credential in one of them — not the one place it reaches durable storage at all,
    ///   which is what an earlier version of this bullet claimed and the config tables
    ///   already disprove. The journal's copy is the one read BACK: folded on every drive,
    ///   printed by the operator surfaces, and shown to the person. s3 shipped the
    ///   unredacted form first and its review caught it.
    /// - **Redact the `menu` too, and refuse a menu that redaction makes AMBIGUOUS.** This
    ///   obligation is s4's own — `AgentAwaited` has no menu — and it is the one the first
    ///   shipped append site missed: `prompt` quotes the option names (through `gate_ask`)
    ///   and was scrubbed, while `menu` was appended straight from the graph, so one author
    ///   string was clean in one durable field and plaintext in another on the same write.
    ///   Option names arrive by a DIFFERENT unscrubbed intake from the prompt's: the graph
    ///   file `torii run submit --graph` deserializes. `torii config push` never carries
    ///   one — the menu lives on the graph so `validate_dag` can see it — and
    ///   `Scheduler::submit` has already put that graph in `scheduled_runs.graph`, in the
    ///   clear, before the executor drives. This append governs the journal's copy.
    ///
    ///   The refusal is the non-obvious half. `menu` is not display text: it is the
    ///   vocabulary a decision is resolved against, and redacting it is only safe while the
    ///   names stay DISTINCT. `Graph::validate_dag` rejects a duplicate name, but it runs on
    ///   the authored graph and cannot see a redactor at all (the redactor is an executor
    ///   injection, so the same graph is legal under one executor and not another), and
    ///   redaction can re-create the duplicate: two credential-shaped names both collapse to
    ///   the placeholder, the resolver takes the first match, and an operator picking the
    ///   only name they were offered gets whichever `stops` came first. A silently inverted
    ///   decision is worse than either the leak or a loud failure, so the writer must check
    ///   the redacted names for collision and fail the gate BEFORE appending.
    ///
    /// None of the three is optional (design §6, AC15/AC16). The first two were recorded on
    /// the TYPE ahead of any code that honoured them, because the s4 plan builds the append
    /// site (Task 6) four tasks before the enforcement (Task 10) — the contract had to be
    /// legible to the writer who arrived first; the third was added after review found the
    /// shipped site honouring the prompt rule and not the menu one. All three are now
    /// honoured by `Executor::run_human_loop_gate`, and each is guarded by the test named
    /// for the mutation that undoes it:
    /// `an_oversized_authored_prompt_fails_the_loop_gate` (delete the authored-bytes
    /// check), `a_verbose_iteration_output_truncates_the_question_instead_of_killing_the_gate`
    /// (pass the iteration output as the seam's `input` instead of as a `context` entry —
    /// the reversal the plan's own Task 6 sketch had, which fails the gate on a perfectly
    /// ordinary 37 KiB model answer), `the_journaled_loop_gate_question_is_redacted`
    /// (swap the redactor for the identity),
    /// `a_credential_in_a_menu_option_name_never_reaches_the_journal` (append the graph's
    /// menu instead of the scrubbed one) and
    /// `a_menu_whose_option_names_collide_once_redacted_fails_the_gate_loudly` (delete the
    /// collision refusal). A SECOND append site owes all of them, and inherits none.
    ///
    /// FIRST record wins when folded, exactly as `SignalAwaited`/`GateAwaited`/
    /// `AgentAwaited` do — overwriting the deadline is the never-expires bug.
    LoopGateAwaited {
        node: NodeId,
        deadline: Option<chrono::DateTime<chrono::Utc>>,
        prompt: String,
        menu: Vec<crate::graph::LoopGateOption>,
    },
    /// SP-6 s4: a human picked one of a loop gate's options.
    ///
    /// A loop gate is answerable ONLY by this event, never by `SignalReceived`,
    /// `GateDecided` or `AgentAnswered`. `SignalReceived` and `AgentAnswered` carry no
    /// option name at all, so either would bypass the menu match outright.
    /// [`JournalEvent::GateDecided`] is the near miss worth naming precisely, because it
    /// DOES carry an `option: String` and so looks menu-matchable: the two menus are not
    /// interchangeable vocabularies. A `HumanGate`'s [`GateOption`] carries an
    /// [`GateOutcome`](crate::graph::GateOutcome) of `{Complete, Fail}`; a loop gate's
    /// [`LoopGateOption`](crate::graph::LoopGateOption) carries `stops`, and "continue"
    /// has no representation in the former at all. A decision recorded as `GateDecided`
    /// at a loop-gate node would therefore fold into the wrong side-map
    /// (`Fold::gate_decisions`, `executor/support.rs`) and be validated against the wrong
    /// menu — which is the cross-kind refusal the s4 plan's Tasks 9 and 12 have to
    /// enforce, in the executor and at the CLI respectively.
    ///
    /// (`GateDecided` does not itself carry a `GateOutcome` — it is `{node, option, actor,
    /// note}`, and the outcome lives on the MENU, `GateAwaited.options`. An earlier
    /// version of this doc said it did. The reason to keep the events apart is the menu
    /// vocabulary, not the decision's field set.)
    ///
    /// `actor` is the authenticated decider when the decision came through
    /// `Executor::answer_loop_gate`/`answer_loop_once` (#193): the engine
    /// authorized the principal against the loop's approver list and the
    /// run's issuer BEFORE appending this row, and recorded the principal's
    /// id. A raw journal append is still free text — anyone who can reach the
    /// journal can write any `actor` — so the guarantee is scoped to the
    /// answer APIs, not to this field. A writer must REDACT it before
    /// appending, exactly as it redacts the question — s3's whole-slice review
    /// found an unredacted `--as` to be a real plaintext leak on this exact
    /// field (design §6; see the commentary at `torii/src/cmd/human.rs`).
    /// (The answer APIs redact the principal id through the executor's
    /// redactor at their own chokepoint.)
    ///
    /// **That obligation is the APPENDING writer's alone, and nothing downstream is a
    /// second line of defence.** Recorded here because the opposite is the natural
    /// assumption: the executor scrubs the QUESTION at its own chokepoint
    /// (`fail_loop_gate`, and `redact_and_clamp` on [`JournalEvent::LoopGateAwaited`]), so
    /// a reader may expect the actor to be caught somewhere on the way through too. It is
    /// not, and structurally cannot be. `Executor::run_human_loop_gate` reads only
    /// `option` off this event; it interpolates the actor into no message and puts it in
    /// no node output. Contrast both siblings, which is why the difference is worth
    /// stating: [`JournalEvent::GateDecided`]'s actor IS interpolated by `run_human_gate`
    /// into its rejection `NodeFailed` (so it passes a redacting chokepoint on the way
    /// out), and [`JournalEvent::AgentAnswered`]'s becomes half the node's OUTPUT and is
    /// redacted there. A loop gate's actor is written once and read only by an operator
    /// surface, so whatever reaches this field is what an audit reads forever.
    ///
    /// On the torii side, the redaction therefore belongs at torii's decide path, and
    /// it has to be ADDED there rather than inherited: `cmd::human::answer` redacts
    /// `--as` through `redact_answer`, while `cmd::gate::decide` — the verb that will
    /// write THIS event — deliberately does not, measuring the actor
    /// `Measured::AsGiven` on the ground that `GateDecided.actor` goes through no
    /// redaction. A loop-gate branch bolted onto that path inherits the gap silently,
    /// which is precisely how the s3 leak happened. (The engine-side answer APIs
    /// redact at their own chokepoint, so a decision arriving through them carries
    /// no unredacted actor either way.)
    ///
    /// **Why `actor` is REQUIRED**, a plain `String` exactly like
    /// [`JournalEvent::GateDecided`]'s and [`JournalEvent::AgentAnswered`]'s. A gate
    /// decision is an APPROVAL, and an approval always records who gave it.
    /// That is not an analogy to s2: it is the same argument the s4 design makes for
    /// itself one section earlier (§3, "Expiry vs decision"), where reading expiry before
    /// the decision is justified on the ground that answering `continue` **authorizes
    /// another iteration of spend**. An authorization with no attribution at all is the
    /// row an audit cannot use. So the type refuses to express one.
    ///
    /// The field carried an `Option<String>` from its introduction (s4 Task 3) until it
    /// was narrowed here. The narrowing belongs to no task of the s4 plan: it landed OUT
    /// OF BAND, between that plan's Tasks 4 and 5, because it changes the JOURNAL's shape
    /// and such a change is cheap only while nothing writes the event (Task 6 is the
    /// first writer). The spec that specified the `Option` never argued for it, and no
    /// reading of the slice's own reasoning supports it — a loop gate's decider is
    /// exactly as attributable as a `HumanGate`'s. Since no journal holds a `None` to
    /// migrate, a stored row without the field now fails to deserialize, loudly, which is
    /// the correct treatment of an approval whose attribution was lost. (An earlier doc
    /// justified the `Option` as room for "an automated operator on a schedule". That is
    /// wrong twice over: an automated operator has a name, and naming it is what
    /// `actor_or` exists for.)
    ///
    /// The remaining degenerate value is `""`, and nothing normalises it away — the fold
    /// stores what was appended, so an audit reader sees exactly the string the writer
    /// chose. It is a WRITER BUG rather than a legal encoding of "anonymous": torii's
    /// `cmd::gate::actor_or`/`actor_or_user` never yield an empty actor (an unresolvable
    /// one is named `unknown`, precisely because a blank audit row is indistinguishable
    /// from a bug), and the s4 CLI decide path MUST route through them for that reason.
    /// An embedder appending directly owes the same discipline.
    LoopGateDecided {
        node: NodeId,
        option: String,
        actor: String,
    },
    /// SP-6 s4: a drive HONOURED a loop gate's decision while that gate was still live —
    /// the durable half of "the decision was made in time".
    ///
    /// **It exists because a `Loop` re-derives every iteration's gate on every drive, and
    /// the SLA is per-GATE while the clock is global.** `run_loop` re-enters
    /// `for i in 0..max_iters` from zero on each wake, so iteration 0's gate is
    /// recomputed forever; `wait_or_expire_by_id` answers only from `now >= recorded
    /// deadline`, and knows nothing about a decision an earlier drive already read,
    /// honoured and spent an iteration against. Without this row, the moment wall-clock
    /// passed the FIRST gate's deadline the whole `Loop` died — even though every person
    /// had answered inside their own gate's SLA — taking every earlier iteration's tokens
    /// with it, unrecoverably. Reproduced twice by review: a 3-iteration loop whose
    /// operator answered at +30m and +70m under a 1h SLA, and a loop that had already
    /// CONVERGED and was retroactively killed a day later when a downstream signal woke
    /// the run.
    ///
    /// It is the SUCCESS mirror of the `NodeFailed` the expiry path writes, and it is
    /// written for the same reason: a verdict is settled by the drive that produces it and
    /// READ BACK afterwards, never re-derived against a moving clock. The alternative —
    /// reading the decision before the deadline — is the s3 ordering this slice
    /// deliberately inverts (§3, "Expiry vs decision"), and it reopens the hole AC8 exists
    /// for: a "continue" arriving after the SLA would authorize another iteration of
    /// spend. Ordering the row this way keeps both properties at once, because an
    /// UNSETTLED gate still meets the clock first.
    ///
    /// `option` is the name that was honoured, and the replay resolves THAT against the
    /// journaled menu rather than re-reading `LoopGateDecided`. The difference is
    /// deliberate and narrow: `LoopGateDecided` is folded LAST-wins so an operator can
    /// correct a decision *before the run resumes*, and this row is exactly the line
    /// after which "before" has passed — the loop has already spent an iteration on the
    /// strength of the answer, so a later correction must not retroactively move where
    /// the loop converged.
    ///
    /// FIRST record wins when folded. The executor writes at most one (it reads the row
    /// back ahead of everything that could write another), so a second can only come from
    /// a journal the executor did not write, and the first is the one that describes what
    /// actually happened.
    ///
    /// Additive, like the pair above: `FORMAT_VERSION` stays 1.
    LoopGateSettled {
        node: NodeId,
        option: String,
    },
    /// SP-7b: the byte budget an over-window agent turn's `## Context` half was cut to.
    ///
    /// **`budget_bytes` is the load-bearing field, and it is the BUDGET that is recorded
    /// rather than the CUT.** The cut is produced by `plan_budget` and
    /// `render_context_section_measured` (`orchestrator::agent::prompt`), which are pure over
    /// four inputs: the available bytes, the authored bytes, the activated tool schemas and the
    /// context entries. Three of those four are already replay-stable — the entries come from
    /// CAS by digest, and the authored text and tool activation come from the `Registry` a run
    /// PINS, which SP-DATA-2's `"{base}#cfg{gen}"` fence covers. The available-bytes figure is
    /// the exception: it derives from a model's `context_window`, and `GatewayConfig`
    /// (`kernel::types::config`) carries no version field at all, so nothing fences an operator
    /// who edits a window between two drives of one run. Recording this integer is what makes
    /// the cut a function of journaled values on the FIRST drive as well as on resume.
    ///
    /// Recording the CUT instead would mean carrying prompt-sized text inline in the event,
    /// because replaying a cut means REPRODUCING those bytes, not checking them. The integer
    /// is sufficient precisely because the cutter is pure.
    ///
    /// It is mandatory rather than defensive, and the reason is visible in the drive loop:
    /// `Executor::drive` builds a fresh `DriveState::default()` and asks `ready_nodes` for the
    /// ready set off THAT state — never off the fold — so every node of a resumed run is
    /// re-driven, and `agent_turn_output` recomputes `agent_input_hash` before it consults the
    /// memo, on every partial resume, forever. A mismatch is an
    /// [`OrchestratorError::DeterminismViolation`](crate::error::OrchestratorError), which
    /// `drive` propagates with `?`; `Scheduler::record` maps any drive `Err` to
    /// `record_terminal(RunStatus::Failed)`, and `SchedulerStore::force_wake` is conditional on
    /// `paused`. So a drifted budget would convert a verbose prompt into a run no supported
    /// command can revive.
    ///
    /// FIRST record wins when folded — `entry().or_insert()`, like the `*Awaited` family and
    /// NOT like `PlanExpanded`/`PlannerSelected`, which are both `insert`. A budget a later
    /// record could move is not a fence.
    ///
    /// Of the SEVEN fields, THREE are replay inputs, and `fold_journal`
    /// (`orchestrator::executor::support`) destructures precisely those three: `budget_bytes`
    /// and `dropped_tools` are the replayed VALUES, and `effect_id` is the KEY they are filed
    /// under — FIRST-wins, into `Fold::context_budgets`. So `effect_id` is as load-bearing as
    /// the values beside it: change which turn it names and a journaled budget replays for the
    /// wrong turn, or for none.
    ///
    /// **`dropped_tools` is a replay input and this paragraph said the opposite until the
    /// whole-slice review.** It is fed to `prompt::replayed_plan`, which reproduces the cut
    /// from the journal rather than re-deciding it — deliberately, because re-running
    /// `plan_budget` on a resume would make every in-flight budgeted run's prompt a function of
    /// `CONTEXT_FLOOR_FRACTION`, a constant the spec says exists to be RE-TUNED once the
    /// operator warn produces data. `replayed_plan` is also order-sensitive
    /// (`dropped_tools[i]` must equal `tools[n-1-i]`), so reordering the vector is as breaking
    /// as emptying it. The false version of this sentence was introduced by the fix commit that
    /// added the fold and the read, and it is the more dangerous half of the two: a doc at the
    /// definition site telling a maintainer that a load-bearing field is free to change.
    ///
    /// The other FOUR — `node`, `source_window`, `retained_bytes`, `dropped_deps` — are
    /// DISCLOSURE: what an audit reads to learn that a turn answered on a degraded prompt.
    /// Nothing reconstructs the cut from them. **No `torii` command reads any of them today**
    /// (torii's `crates/cli/src` has no `ContextBudgeted` arm), so the operator
    /// surface for this event is still outstanding — an earlier version of this paragraph
    /// claimed `torii` reads them, which was aspirational rather than true. The only reader is
    /// the exhaustive `label` test helper in `crates/orchestrator/src/executor/tests.rs`.
    ///
    /// (Two of these names — `retained_bytes` and `dropped_tools` — are ALSO fields of
    /// `ContextCut` and `BudgetPlan` in `orchestrator::agent::prompt`, which the pure cutter
    /// both writes and reads. Those are other structs entirely, not this event; a grep for
    /// either bare name hits them, so search by field granularity, not by name.)
    ContextBudgeted {
        node: NodeId,
        effect_id: EffectId,
        budget_bytes: u64,
        source_window: u32,
        retained_bytes: u64,
        dropped_deps: u32,
        dropped_tools: Vec<String>,
    },
    /// AG-15: an agent's call of a CONFIRM-BEFORE-RUN tool
    /// ([`AgentDefinition::confirm_tools`](crate::registry::AgentDefinition::confirm_tools))
    /// has begun waiting for a human decision. Appended BEFORE the tool executes and before
    /// any `EffectIntent`, so the tool has done nothing yet.
    ///
    /// Keyed by the CALL's `effect_id` (`effect_id(node, turn, k+1)`), not by the node — one
    /// agent node can ask about several calls over its life, and the node-keyed waiting
    /// machinery (`SignalAwaited`/`GateAwaited`/`AgentAwaited`) keys "has this begun
    /// asking?" by node. `node` rides along so an operator surface can name the node.
    ///
    /// `arguments` is what the human approves, so it is carried — REDACTED by the
    /// executor's redactor before the append, the obligation every human-facing journal
    /// write in this enum carries. A call whose arguments exceed
    /// [`MAX_HUMAN_TEXT_BYTES`] is refused to the model rather than truncated: approving a
    /// call whose arguments were cut is approving something nobody saw. `args_hash` is the
    /// call's tool input hash, so a decision can be checked against the exact call.
    ///
    /// The deadline is ABSOLUTE and FIRST record wins when folded, exactly as for the
    /// node-keyed waiting events — recomputing `now + timeout` on every resume is the
    /// never-expires bug. `None` waits indefinitely.
    ToolConfirmAwaited {
        node: NodeId,
        effect_id: EffectId,
        tool: String,
        arguments: String,
        args_hash: String,
        deadline: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// AG-15: a human approved or rejected a confirm-before-run tool call.
    ///
    /// LAST record wins when folded (an operator may correct a decision before the run
    /// resumes), as for `GateDecided`. The deadline is checked BEFORE the decision is read,
    /// so an approval landing after the deadline never runs the tool — the `HumanGate`
    /// ordering. A rejection (or an expiry) is fed back to the model as a terse
    /// `not_confirmed` refusal; `note` is journaled for the audit and is NOT shown to the
    /// model.
    ///
    /// `actor` is the authenticated answerer when the decision came through
    /// `Executor::answer_tool_confirm` (#193): the engine authorized the
    /// principal against the agent node's approver list and the run's issuer
    /// BEFORE appending this row, and recorded the principal's id. A raw
    /// journal append is still free text — anyone who can reach the journal
    /// can write any `actor` — so the guarantee is scoped to the answer API,
    /// not to this field.
    ToolConfirmDecided {
        node: NodeId,
        effect_id: EffectId,
        approved: bool,
        actor: String,
        note: Option<String>,
    },
    /// AG-15: a human-backed `Agent` node's question was ESCALATED — the agent currently
    /// holding it (`from`) let its SLA expire unanswered, and the question now waits on
    /// `from`'s [`escalate_to`](crate::registry::AgentDefinition::escalate_to) agent `to`,
    /// until `deadline` (`to`'s own SLA, measured from the escalation; `None` waits
    /// indefinitely).
    ///
    /// The question itself is NOT re-journaled: the escalation target is asked the SAME
    /// question the node's `AgentAwaited` recorded, and the answer arrives as the same
    /// node-keyed `AgentAnswered` — so an operator answering an escalated question uses the
    /// verb they always did, and `actor` records who did. The original `AgentAwaited`
    /// deadline is left untouched (it is first-wins and has passed); the CURRENT deadline
    /// is the last escalation's.
    ///
    /// Appended at most once per target per node: the fold keeps the FIRST row for a given
    /// `to`, and the executor refuses to escalate to an agent already in the node's chain.
    AgentEscalated {
        node: NodeId,
        from: String,
        to: String,
        deadline: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// AG-2: a drive with `OrchestratorHooks` wired fired the "decided" hook for this
    /// human-in-the-loop node — `on_signal_received`, `on_gate_decided` or
    /// `on_agent_answered` — and every later drive must not fire it again.
    ///
    /// **Hooks bookkeeping, not an audit fact.** It is written ONLY when hooks are wired,
    /// so an executor with no hooks journals exactly what it did before, and its absence
    /// does NOT mean the node's answer was never honoured. Nothing but the hook dispatch
    /// reads it: execution, the memo, the outputs and every determinism check are blind
    /// to it.
    ///
    /// It exists because those three node kinds journal nothing when they complete on an
    /// answer (no `NodeCompleted`, no `EffectRecorded` — the fold IS their memo), so every
    /// later drive of a still-live run re-completes them from the fold, and the decision
    /// row itself (`SignalReceived`/`GateDecided`/`AgentAnswered`) was appended by another
    /// process and says nothing about which drive first acted on it. A loop gate needs no
    /// such row: the executor's own [`JournalEvent::LoopGateSettled`] already marks the
    /// honouring drive.
    ///
    /// `decision` is the journal `Seq` of the decision row the hook REPORTED. It is what
    /// makes the marker per-decision rather than per-node: the decision rows fold
    /// LAST-wins and none of the three kinds journals a durable completion, so a
    /// correction appended after a hooked drive honoured the first decision is honoured
    /// AGAIN by the next drive of a still-live run (a `Fail` option then fails a gate that
    /// had completed). That drive sees a marker for a different row and reports the
    /// decision it actually honoured — unless the two rows have IDENTICAL content (a
    /// redelivery), which decides nothing new and reports nothing. LAST wins per node; a
    /// duplicate is harmless.
    /// `#[serde(default)]`: a row without it (`None`) counts as covering whatever
    /// decision the node holds.
    ///
    /// **`effect_id`** (AG-2 × AG-15): `Some` marks the `on_tool_confirm_decided` hook of
    /// ONE confirm-before-run call — `decision` is then the `Seq` of that call's
    /// `ToolConfirmDecided` — and the marker is keyed by the call, not the node, because
    /// one agent node can ask about several calls. A memoized call is never re-judged, but
    /// a call honoured and then left unrecorded (the approved tool failed and the node
    /// re-attempts on resume; a stale Observation re-read) reads the same decision again,
    /// and this row is what keeps that drive from reporting it twice. The same rules as
    /// above apply per call: identical content is a redelivery, a different decision is
    /// reported. `None` (and absent — `skip_serializing_if`, so a node marker's bytes are
    /// exactly what AG-2 shipped) is the node-keyed marker. Reusing the variant rather than
    /// adding one keeps the journal's set of event KINDS unchanged for a backend that
    /// enumerates them; a reader that predates the field reads the row as a node marker
    /// for an agent node that has no decided hook of its own, which is inert.
    ///
    /// Additive: `FORMAT_VERSION` stays 1.
    DecisionHookFired {
        node: NodeId,
        #[serde(default)]
        decision: Option<Seq>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effect_id: Option<EffectId>,
    },
}

impl JournalEvent {
    /// AG-8 #138: the durable-write caps on this event: today's is the signal
    /// payload cap ([`MAX_SIGNAL_PAYLOAD_BYTES`]) on `SignalReceived` and
    /// `SignalReceivedKey`. Returns [`JournalError::PayloadTooLarge`] when the
    /// payload renders to more than the cap in JSON bytes — the append must
    /// then write nothing, never truncate.
    ///
    /// Every [`ExecutionJournal`] implementation calls this before pushing, and
    /// external writers (torii's `PgJournal`) should too: the method is the
    /// enforcement, the caller's `run` is only carried into the error.
    pub fn check_caps(&self, run: RunId) -> Result<(), JournalError> {
        let payload = match self {
            JournalEvent::SignalReceived { payload, .. }
            | JournalEvent::SignalReceivedKey { payload, .. } => payload,
            _ => return Ok(()),
        };
        let bytes = payload.to_string().len();
        if bytes > MAX_SIGNAL_PAYLOAD_BYTES {
            return Err(JournalError::PayloadTooLarge {
                run,
                bytes,
                cap: MAX_SIGNAL_PAYLOAD_BYTES,
            });
        }
        Ok(())
    }
}

/// A round-boundary checkpoint of a run's state (§7.4). Written to the journal's
/// snapshot store (out-of-band — NOT an event in the log, so the control-flow
/// event order stays byte-identical) after each scheduling round; the latest
/// wins. A resume seeds from the latest snapshot and folds only the journal
/// **tail** (events with `Seq >` [`seq`](Snapshot::seq)), bounding fold cost for
/// wide/long runs.
///
/// Carries the completed/skipped node sets and each completed node's output (as
/// a ref-or-inline [`EffectOutput`], so large outputs stay lean). The per-effect
/// memo for a partially-completed tail node is rebuilt by folding the tail, so
/// it is not stored here; the blackboard's `context_refs` are deferred until the
/// executor writes to the `ContextStore`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Snapshot {
    /// The journal `Seq` this snapshot covers up to; a resume folds events with
    /// `Seq >` this.
    pub seq: Seq,
    pub completed: Vec<NodeId>,
    pub skipped: Vec<NodeId>,
    /// Each completed node's output, keyed by node id (ref-or-inline).
    pub outputs: Vec<(NodeId, EffectOutput)>,
    /// Tokens spent at `seq`, and the cap in force there — the SP-DATA-5 ledger
    /// reduced to the two scalars a tail-only fold cannot re-derive.
    ///
    /// Carried because this struct's own contract above ("a resume folds events with
    /// `Seq >` this") is a loaded gun otherwise. Wire that optimisation without these
    /// and a resume drops every `EffectRecorded.usage` at or below `seq` AND
    /// `RunStarted.budget`, which lives at the very first seq — so the run resumes
    /// having apparently spent nothing, with `budget: None` and a gate that can never
    /// fire. Uncapped, silently. `write_snapshot` runs at EVERY round boundary, so
    /// this would be the common path, not an edge case.
    ///
    /// The defect is a third instance of the family SP-DATA-5's review already found
    /// twice (Map compaction erasing children's spend; the fold summing instead of
    /// keying by effect id). It is recorded here rather than left to the future
    /// because a tail-only fold that compiles would pass the entire suite.
    ///
    /// `#[serde(default)]` on both: snapshots written before this field existed
    /// deserialize as `(0, None)`, which is exactly the pre-existing behaviour.
    #[serde(default)]
    pub spent: u64,
    #[serde(default)]
    pub budget: Option<u64>,
    /// AG-12: micro-dollars spent at `seq`, and the money cap in force there — the money
    /// half of the ledger, carried for exactly the reason `spent`/`budget` are. Default
    /// and skipped when zero/`None`, so a snapshot of a run without a money cap is
    /// byte-identical to before.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub spent_micro_usd: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub money_budget_micro_usd: Option<u64>,
    /// AG-8 #148: the executor version that wrote this snapshot — the version
    /// fence for a tail-only resume, which cannot re-read `RunStarted`.
    /// `#[serde(default)]` so pre-#148 snapshots deserialize as `""` (and
    /// therefore refuse a tail resume: an empty version never matches an
    /// executor's, and a same-binary writer always sets it). Skipped when
    /// empty so a snapshot written before this field existed (or by a
    /// backend without it) serializes byte-identically to before.
    #[serde(default, skip_serializing_if = "is_empty_str")]
    pub version: String,
    /// AG-8 #148: the whole folded resume state at `seq`, serialized by the
    /// executor (its own fold shape; an opaque blob to this struct). `None`
    /// (the default) marks a snapshot written before this field existed — or a
    /// backend that cannot carry it — and forces the resume onto the full fold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<serde_json::Value>,
}

/// `skip_serializing_if` predicate for the snapshot's version: an empty version
/// is the pre-#148 shape, so it is omitted rather than written.
fn is_empty_str(v: &str) -> bool {
    v.is_empty()
}

/// `skip_serializing_if` predicate for the snapshot's money spend: zero is the
/// pre-AG-12 shape, so it is omitted rather than written.
fn is_zero(v: &u64) -> bool {
    *v == 0
}

/// The durable-journal seam. This repo ships the in-memory implementation; torii's
/// tenant-scoped `PgJournal` (sensei-hq/torii) implements this same trait.
///
/// `append` is strict: a write error is surfaced (fatal/pause), never swallowed.
#[async_trait::async_trait]
pub trait ExecutionJournal: Send + Sync {
    async fn append(&self, run: RunId, event: JournalEvent) -> Result<Seq, JournalError>;
    async fn load(&self, run: RunId) -> Result<Vec<(Seq, JournalEvent)>, JournalError>;

    /// Load only the journal **tail** — events with `Seq > since`. The default
    /// filters [`load`](Self::load); a persistent backend overrides this with an
    /// indexed range query. Powers snapshot-resume (fold the tail, not the whole
    /// log).
    async fn load_since(
        &self,
        run: RunId,
        since: Seq,
    ) -> Result<Vec<(Seq, JournalEvent)>, JournalError> {
        Ok(self
            .load(run)
            .await?
            .into_iter()
            .filter(|(seq, _)| *seq > since)
            .collect())
    }

    /// Persist the latest round-boundary [`Snapshot`] for `run` (latest wins).
    /// The default is a no-op — a backend without snapshot support simply folds
    /// from the start (the slice-1/2 path); `InMemoryJournal` overrides it.
    async fn snapshot(&self, _run: RunId, _snap: Snapshot) -> Result<(), JournalError> {
        Ok(())
    }

    /// The latest [`Snapshot`] for `run`, or `None` if none was written. The
    /// default returns `None` (fold-from-start).
    async fn latest_snapshot(&self, _run: RunId) -> Result<Option<Snapshot>, JournalError> {
        Ok(None)
    }

    /// Compaction primitive (§5.3): remove the events at `remove_seqs` and append
    /// `add` in one step. Generic — the executor picks the seqs (a completed
    /// Map's per-child `EffectRecorded`) and `add` (a `MapCompacted` manifest);
    /// the journal stays oblivious to Map semantics. The default is a graceful
    /// no-removal append (a backend without compaction keeps the child records but
    /// still records the manifest); `InMemoryJournal` overrides it to remove.
    async fn compact(
        &self,
        run: RunId,
        _remove_seqs: &[Seq],
        add: JournalEvent,
    ) -> Result<(), JournalError> {
        self.append(run, add).await.map(|_| ())
    }
}

/// AG-8 #142: the `SignalAwaited` first-wins fold, exported for consumers that
/// read the journal without driving it. See the test for the semantics; this
/// mirrors the executor's incremental fold arms exactly — keep the two in step.
pub fn signal_deadlines(
    events: &[(Seq, JournalEvent)],
) -> std::collections::HashMap<NodeId, Option<chrono::DateTime<chrono::Utc>>> {
    let mut map = std::collections::HashMap::new();
    for (_, event) in events {
        if let JournalEvent::SignalAwaited { node, deadline } = event {
            map.entry(node.clone()).or_insert(*deadline);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::{FORMAT_VERSION, ObservationMeta};
    use crate::{EffectClass, EffectId, EffectOutput, JournalEvent, NodeId, effect_id};

    /// An OLD journal — serialized before this slice — must still deserialize, with
    /// the new fields absent rather than erroring. If this fails, the change is a
    /// format break and FORMAT_VERSION must be bumped; the whole additivity claim
    /// rests here.
    ///
    /// These literals are NOT hand-written guesses: they are the actual output of
    /// `serde_json::to_string` on `RunStarted`/`EffectRecorded` built against the
    /// pre-SP-DATA-5 code (captured via a throwaway probe test before the `budget`/
    /// `usage` fields existed), i.e. genuine old events.
    #[test]
    fn an_old_journal_event_deserializes_with_the_new_fields_absent() {
        let old_started = r#"{"RunStarted":{"version":"v1"}}"#;
        let e: JournalEvent =
            serde_json::from_str(old_started).expect("old RunStarted still loads");
        match e {
            JournalEvent::RunStarted { budget, .. } => assert!(budget.is_none()),
            other => panic!("wrong variant: {other:?}"),
        }

        let old_recorded = r#"{"EffectRecorded":{"node":"n1","effect_id":"02e75a6544f3138fc1819276dc04aebeffe74eaf2fe8d4be23265db5cc84cfe3","class":"Pure","input_hash":"h","seq":0,"output":{"Inline":null},"observation":null}}"#;
        let e: JournalEvent =
            serde_json::from_str(old_recorded).expect("old EffectRecorded still loads");
        match e {
            JournalEvent::EffectRecorded { usage, .. } => assert!(usage.is_none()),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn a_budget_round_trips_through_the_journal() {
        let e = JournalEvent::RunStarted {
            version: "v1".into(),
            budget: Some(crate::budget::TokenBudget {
                total_tokens: 50_000,
            }),
            money_budget: None,
            issuer: None,
        };
        let s = serde_json::to_string(&e).expect("serializes");
        let back: JournalEvent = serde_json::from_str(&s).expect("round-trips");
        match back {
            JournalEvent::RunStarted {
                budget: Some(b), ..
            } => {
                assert_eq!(b.total_tokens, 50_000)
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// AG-12: a run WITHOUT a money cap must journal byte-identically to before the money
    /// fields existed — not merely deserialize. The literals are what the pre-AG-12 types
    /// serialized to (serde emits fields in declaration order, and these are the field sets
    /// the types had at c121984); a durable journal that hashes or diffs rows, and every
    /// golden file downstream, sees no change unless a money cap is actually set.
    #[test]
    fn a_run_without_a_money_cap_journals_byte_identically() {
        let started = JournalEvent::RunStarted {
            version: "v1".into(),
            budget: Some(crate::budget::TokenBudget {
                total_tokens: 50_000,
            }),
            money_budget: None,
            issuer: None,
        };
        assert_eq!(
            serde_json::to_string(&started).unwrap(),
            r#"{"RunStarted":{"version":"v1","budget":{"total_tokens":50000}}}"#
        );
        let usage = crate::budget::TokenUsage {
            input_tokens: 1,
            output_tokens: 2,
            total_tokens: 3,
            cost_micro_usd: None,
        };
        assert_eq!(
            serde_json::to_string(&usage).unwrap(),
            r#"{"input_tokens":1,"output_tokens":2,"total_tokens":3}"#
        );
        assert_eq!(
            serde_json::to_string(&super::Snapshot::default()).unwrap(),
            r#"{"seq":0,"completed":[],"skipped":[],"outputs":[],"spent":0,"budget":null}"#
        );
    }

    /// #193: an old journal (no issuer anywhere) loads as "no issuer" — the
    /// approver lists then stand alone, exactly the pre-#193 behavior — and
    /// the format stays at 1 because the field is additive.
    #[test]
    fn an_old_journal_loads_with_no_issuer() {
        assert_eq!(FORMAT_VERSION, 1);
        let e: JournalEvent =
            serde_json::from_str(r#"{"RunStarted":{"version":"v1","budget":{"total_tokens":9}}}"#)
                .expect("old RunStarted still loads");
        match e {
            JournalEvent::RunStarted { issuer, .. } => assert!(issuer.is_none()),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// #193: the issuer round-trips through the journal.
    #[test]
    fn the_issuer_round_trips_through_the_journal() {
        assert_eq!(FORMAT_VERSION, 1);
        let started = JournalEvent::RunStarted {
            version: "v1".into(),
            budget: None,
            money_budget: None,
            issuer: Some(crate::principal::Principal::with_role("jerry", "ops")),
        };
        let back: JournalEvent =
            serde_json::from_str(&serde_json::to_string(&started).unwrap()).unwrap();
        match back {
            JournalEvent::RunStarted { issuer, .. } => assert_eq!(
                issuer,
                Some(crate::principal::Principal::with_role("jerry", "ops"))
            ),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// AG-12: an old journal (no money fields anywhere) loads as "no money cap, no cost".
    #[test]
    fn an_old_journal_loads_with_no_money_cap_and_no_cost() {
        let e: JournalEvent =
            serde_json::from_str(r#"{"RunStarted":{"version":"v1","budget":{"total_tokens":9}}}"#)
                .expect("old RunStarted still loads");
        match e {
            JournalEvent::RunStarted { money_budget, .. } => assert!(money_budget.is_none()),
            other => panic!("wrong variant: {other:?}"),
        }
        let u: crate::budget::TokenUsage =
            serde_json::from_str(r#"{"input_tokens":1,"output_tokens":2,"total_tokens":3}"#)
                .expect("old usage still loads");
        assert_eq!(u.cost_micro_usd, None);
        let snap: super::Snapshot = serde_json::from_str(
            r#"{"seq":4,"completed":[],"skipped":[],"outputs":[],"spent":7,"budget":null}"#,
        )
        .expect("old snapshot still loads");
        assert_eq!(
            (snap.spent_micro_usd, snap.money_budget_micro_usd),
            (0, None)
        );
    }

    /// #193-followup: an old journal signal (no `actor`) loads as `None` — a
    /// machine signal or a producer that predates the decider — and the format
    /// stays at 1 because the field is additive. The serialization is also
    /// byte-identical when `actor` is `None`, so old golden files see no change.
    #[test]
    fn an_old_signal_journal_loads_with_no_actor() {
        assert_eq!(FORMAT_VERSION, 1);
        let old_received =
            r#"{"SignalReceived":{"node":"gate","payload":{"decision":"approved"}}}"#;
        let e: JournalEvent =
            serde_json::from_str(old_received).expect("old SignalReceived still loads");
        match e {
            JournalEvent::SignalReceived { actor, .. } => assert!(actor.is_none()),
            other => panic!("wrong variant: {other:?}"),
        }
        let old_keyed =
            r#"{"SignalReceivedKey":{"key":"order-42","payload":{"decision":"approved"}}}"#;
        let e: JournalEvent =
            serde_json::from_str(old_keyed).expect("old SignalReceivedKey still loads");
        match e {
            JournalEvent::SignalReceivedKey { actor, .. } => assert!(actor.is_none()),
            other => panic!("wrong variant: {other:?}"),
        }
        assert_eq!(
            serde_json::to_string(&JournalEvent::SignalReceived {
                node: NodeId("gate".into()),
                payload: serde_json::json!({"decision": "approved"}),
                actor: None,
            })
            .expect("serializes"),
            r#"{"SignalReceived":{"node":"gate","payload":{"decision":"approved"}}}"#,
            "a `None` signal serializes byte-identically to before"
        );
        assert_eq!(
            serde_json::to_string(&JournalEvent::SignalReceivedKey {
                key: "order-42".into(),
                payload: serde_json::json!({"decision": "approved"}),
                actor: None,
            })
            .expect("serializes"),
            r#"{"SignalReceivedKey":{"key":"order-42","payload":{"decision":"approved"}}}"#,
            "a `None` keyed signal serializes byte-identically to before"
        );
    }

    /// #193-followup: the authenticated decider round-trips through the journal.
    #[test]
    fn the_signal_actor_round_trips_through_the_journal() {
        assert_eq!(FORMAT_VERSION, 1);
        let received = JournalEvent::SignalReceived {
            node: NodeId("gate".into()),
            payload: serde_json::json!({"decision": "approved"}),
            actor: Some("alice".into()),
        };
        let back: JournalEvent =
            serde_json::from_str(&serde_json::to_string(&received).expect("serializes"))
                .expect("round-trips");
        match back {
            JournalEvent::SignalReceived { actor, .. } => {
                assert_eq!(actor.as_deref(), Some("alice"))
            }
            other => panic!("wrong variant: {other:?}"),
        }
        let keyed = JournalEvent::SignalReceivedKey {
            key: "order-42".into(),
            payload: serde_json::json!({"decision": "approved"}),
            actor: Some("bob".into()),
        };
        let back: JournalEvent =
            serde_json::from_str(&serde_json::to_string(&keyed).expect("serializes"))
                .expect("round-trips");
        match back {
            JournalEvent::SignalReceivedKey { actor, .. } => {
                assert_eq!(actor.as_deref(), Some("bob"))
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// AG-12: the money cap, a call's cost, the money raise and the snapshot's money half
    /// all round-trip — the fence stays at 1 because every one of them is additive.
    #[test]
    fn the_money_budget_round_trips_through_the_journal() {
        assert_eq!(FORMAT_VERSION, 1);
        let started = JournalEvent::RunStarted {
            version: "v1".into(),
            budget: None,
            money_budget: Some(crate::budget::MoneyBudget {
                total_micro_usd: 2_500_000,
            }),
            issuer: None,
        };
        let back: JournalEvent =
            serde_json::from_str(&serde_json::to_string(&started).unwrap()).unwrap();
        match back {
            JournalEvent::RunStarted {
                budget: None,
                money_budget: Some(m),
                ..
            } => assert_eq!(m.total_micro_usd, 2_500_000),
            other => panic!("wrong variant: {other:?}"),
        }
        let raised = JournalEvent::MoneyBudgetRaised {
            new_total_micro_usd: 7_000_000,
        };
        let back: JournalEvent =
            serde_json::from_str(&serde_json::to_string(&raised).unwrap()).unwrap();
        assert!(matches!(
            back,
            JournalEvent::MoneyBudgetRaised {
                new_total_micro_usd: 7_000_000
            }
        ));
        let usage = crate::budget::TokenUsage {
            input_tokens: 1,
            output_tokens: 2,
            total_tokens: 3,
            cost_micro_usd: Some(42),
        };
        let back: crate::budget::TokenUsage =
            serde_json::from_str(&serde_json::to_string(&usage).unwrap()).unwrap();
        assert_eq!(back, usage);
        let snap = super::Snapshot {
            spent_micro_usd: 11,
            money_budget_micro_usd: Some(99),
            ..Default::default()
        };
        let back: super::Snapshot =
            serde_json::from_str(&serde_json::to_string(&snap).unwrap()).unwrap();
        assert_eq!(
            (back.spent_micro_usd, back.money_budget_micro_usd),
            (11, Some(99))
        );
    }

    /// An over-threshold output is journaled as a `Ref` into the CAS, and a durable journal
    /// (torii's `PgJournal`) stores it as JSON. On resume it must come back as the SAME `Ref`,
    /// or replay hands downstream the raw `{digest, size, summary}` object instead of the
    /// stored value — with zero re-spend, so every replay assertion still passes. In-memory
    /// journals never serialize, so this is the only place the round-trip is held.
    #[test]
    fn an_effect_output_ref_round_trips_as_the_same_ref() {
        use crate::content::{ContentRef, Digest};
        let r = ContentRef {
            digest: Digest("d".into()),
            size: 3,
            summary: Some("s".into()),
        };
        let e = JournalEvent::EffectRecorded {
            node: NodeId("n1".into()),
            effect_id: effect_id("", 0, 0),
            class: EffectClass::Pure,
            input_hash: "abc".into(),
            seq: 1,
            output: EffectOutput::Ref(r.clone()),
            observation: None,
            usage: None,
        };
        let back: JournalEvent = serde_json::from_str(&serde_json::to_string(&e).unwrap()).unwrap();
        let JournalEvent::EffectRecorded { output, .. } = back else {
            panic!("wrong variant")
        };
        assert_eq!(output, EffectOutput::Ref(r));
    }

    #[test]
    fn journal_event_roundtrips() {
        let e = JournalEvent::EffectRecorded {
            node: NodeId("n1".into()),
            effect_id: effect_id("", 0, 0),
            class: EffectClass::Pure,
            input_hash: "abc".into(),
            seq: 1,
            output: EffectOutput::Inline(serde_json::json!({"text":"hi"})),
            observation: None,
            usage: None,
        };
        let s = serde_json::to_string(&e).unwrap();
        let back: JournalEvent = serde_json::from_str(&s).unwrap();
        assert!(matches!(back, JournalEvent::EffectRecorded { .. }));
    }

    #[test]
    fn effect_intent_and_observation_meta_roundtrip() {
        let intent = JournalEvent::EffectIntent {
            node: NodeId("n1".into()),
            effect_id: effect_id("n1", 0, 1),
            idempotency_key: "k".into(),
            args_hash: "h".into(),
            seq: 0,
        };
        let s = serde_json::to_string(&intent).unwrap();
        let back: JournalEvent = serde_json::from_str(&s).unwrap();
        assert!(matches!(back, JournalEvent::EffectIntent { .. }));
        // EVERY field survives, not just the variant: a durable journal (torii's PgJournal)
        // stores this as JSON, and in-doubt reconcile on resume keys on `effect_id` +
        // `idempotency_key` read back from it — a field lost here double-applies a mutation
        // across a process boundary. Compared field by field against the ORIGINALS: comparing
        // two serialized forms would pass a field dropped on serialization, since both sides
        // would drop it.
        let JournalEvent::EffectIntent {
            node,
            effect_id: eid,
            idempotency_key,
            args_hash,
            seq,
        } = back
        else {
            unreachable!()
        };
        assert_eq!(node, NodeId("n1".into()));
        assert_eq!(eid, effect_id("n1", 0, 1));
        assert_eq!(idempotency_key, "k");
        assert_eq!(args_hash, "h");
        assert_eq!(seq, 0);

        let obs = ObservationMeta {
            fetched_at: chrono::Utc::now(),
            ttl_secs: 60,
            source: "search".into(),
        };
        let rec = JournalEvent::EffectRecorded {
            node: NodeId("n1".into()),
            effect_id: effect_id("n1", 0, 1),
            class: EffectClass::Observation,
            input_hash: "h".into(),
            seq: 0,
            output: EffectOutput::Inline(serde_json::json!({"x":1})),
            observation: Some(obs),
            usage: None,
        };
        assert!(matches!(
            serde_json::from_str::<JournalEvent>(&serde_json::to_string(&rec).unwrap()).unwrap(),
            JournalEvent::EffectRecorded {
                observation: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn context_write_event_roundtrips() {
        use crate::content::{ContentRef, Digest};
        use crate::context::{ContextKey, Scope};
        let e = JournalEvent::ContextWrite {
            scope: Scope::Run,
            key: ContextKey("n1".into()),
            content: ContentRef {
                digest: Digest("d".into()),
                size: 3,
                summary: None,
            },
            summary: None,
            seq: 0,
        };
        let s = serde_json::to_string(&e).unwrap();
        assert!(matches!(
            serde_json::from_str::<JournalEvent>(&s).unwrap(),
            JournalEvent::ContextWrite { .. }
        ));
    }

    #[test]
    fn plan_expanded_event_roundtrips() {
        use crate::graph::{Graph, Node, NodeKind};
        let e = JournalEvent::PlanExpanded {
            node: NodeId("e".into()),
            subgraph: Graph {
                nodes: vec![Node {
                    id: NodeId("n1".into()),
                    kind: NodeKind::ModelCall {
                        chain: "c".into(),
                        payload: serde_json::json!({ "prompt": "hi" }),
                    },
                    deps: vec![],
                }],
            },
            node_plans: std::collections::HashMap::new(),
        };
        let s = serde_json::to_string(&e).unwrap();
        let back: JournalEvent = serde_json::from_str(&s).unwrap();
        match back {
            JournalEvent::PlanExpanded { node, subgraph, .. } => {
                assert_eq!(node, NodeId("e".into()));
                assert_eq!(subgraph.nodes.len(), 1);
            }
            other => panic!("expected PlanExpanded, got {other:?}"),
        }
    }

    #[test]
    fn planner_selected_event_roundtrips() {
        let e = JournalEvent::PlannerSelected {
            node: NodeId("e".into()),
            agent: crate::registry::AgentRef("planner".into()),
        };
        let s = serde_json::to_string(&e).unwrap();
        match serde_json::from_str::<JournalEvent>(&s).unwrap() {
            JournalEvent::PlannerSelected { node, agent } => {
                assert_eq!(node, NodeId("e".into()));
                assert_eq!(agent.0, "planner");
            }
            other => panic!("expected PlannerSelected, got {other:?}"),
        }
    }

    /// Additivity: this slice adds two NEW VARIANTS, not new fields. An old reader
    /// cannot know them, but a NEW reader must still load every OLD event unchanged —
    /// that is what keeps FORMAT_VERSION at 1.
    #[test]
    fn adding_the_signal_events_does_not_break_old_event_loading() {
        let old = r#"{"RunStarted":{"version":"v1"}}"#;
        let e: JournalEvent = serde_json::from_str(old).expect("old RunStarted still loads");
        assert!(matches!(e, JournalEvent::RunStarted { .. }));
    }

    #[test]
    fn the_signal_events_round_trip() {
        let awaited = JournalEvent::SignalAwaited {
            node: NodeId("gate".into()),
            deadline: Some(chrono::DateTime::<chrono::Utc>::from_timestamp(3_000_000, 0).unwrap()),
        };
        let s = serde_json::to_string(&awaited).expect("serializes");
        let back: JournalEvent = serde_json::from_str(&s).expect("round-trips");
        match back {
            JournalEvent::SignalAwaited { node, deadline } => {
                assert_eq!(node.0, "gate");
                assert!(deadline.is_some());
            }
            other => panic!("wrong variant: {other:?}"),
        }

        let received = JournalEvent::SignalReceived {
            node: NodeId("gate".into()),
            payload: serde_json::json!({"decision": "approved"}),
            actor: None,
        };
        let s = serde_json::to_string(&received).expect("serializes");
        let back: JournalEvent = serde_json::from_str(&s).expect("round-trips");
        match back {
            JournalEvent::SignalReceived { payload, .. } => {
                assert_eq!(payload["decision"], "approved")
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// SP-6 s2: both new variants round-trip, and — the load-bearing half — they are
    /// new VARIANTS, so an event written by an older binary still loads. That is what
    /// keeps `FORMAT_VERSION` at 1.
    #[test]
    fn the_gate_events_round_trip_without_a_format_bump() {
        use crate::graph::{GateOption, GateOutcome};

        let awaited = JournalEvent::GateAwaited {
            node: NodeId("release".into()),
            deadline: Some(chrono::DateTime::<chrono::Utc>::from_timestamp(3_000_000, 0).unwrap()),
            options: vec![
                GateOption {
                    name: "ship".into(),
                    outcome: GateOutcome::Complete,
                },
                GateOption {
                    name: "hold".into(),
                    outcome: GateOutcome::Fail,
                },
            ],
        };
        let s = serde_json::to_string(&awaited).expect("serializes");
        match serde_json::from_str::<JournalEvent>(&s).expect("round-trips") {
            JournalEvent::GateAwaited {
                node,
                deadline,
                options,
            } => {
                assert_eq!(node.0, "release");
                assert!(deadline.is_some());
                assert_eq!(options.len(), 2);
                assert_eq!(options[0].name, "ship");
                // Both outcomes are durable AND DISTINCT — a menu whose options are all
                // `Complete` passes even if the two variants collapse into one on the wire.
                assert_eq!(options[0].outcome, GateOutcome::Complete);
                assert_eq!(options[1].outcome, GateOutcome::Fail);
            }
            other => panic!("wrong variant: {other:?}"),
        }

        let decided = JournalEvent::GateDecided {
            node: NodeId("release".into()),
            option: "ship".into(),
            actor: "alice".into(),
            note: Some("capped at 5k".into()),
        };
        let s = serde_json::to_string(&decided).expect("serializes");
        match serde_json::from_str::<JournalEvent>(&s).expect("round-trips") {
            JournalEvent::GateDecided {
                node,
                option,
                actor,
                note,
            } => {
                assert_eq!(node.0, "release");
                assert_eq!(option, "ship");
                assert_eq!(actor, "alice");
                assert_eq!(note.as_deref(), Some("capped at 5k"));
            }
            other => panic!("wrong variant: {other:?}"),
        }

        // A `note`-less decision is legal: a Complete option needs no reason.
        let terse = JournalEvent::GateDecided {
            node: NodeId("release".into()),
            option: "ship".into(),
            actor: "ci".into(),
            note: None,
        };
        let s = serde_json::to_string(&terse).expect("serializes");
        assert!(serde_json::from_str::<JournalEvent>(&s).is_ok());
    }

    /// SP-6 s3: both variants round-trip, and — the load-bearing half — they are new
    /// VARIANTS, so an event written by an older binary still loads and
    /// `FORMAT_VERSION` stays 1.
    #[test]
    fn the_human_agent_events_round_trip() {
        let awaited = JournalEvent::AgentAwaited {
            node: NodeId("review".into()),
            deadline: Some(chrono::DateTime::<chrono::Utc>::from_timestamp(3_000_000, 0).unwrap()),
            prompt: "Does this contract permit sub-processing?".into(),
        };
        let s = serde_json::to_string(&awaited).expect("serializes");
        match serde_json::from_str::<JournalEvent>(&s).expect("round-trips") {
            JournalEvent::AgentAwaited {
                node,
                deadline,
                prompt,
            } => {
                assert_eq!(node.0, "review");
                assert!(deadline.is_some());
                assert!(prompt.contains("sub-processing"));
            }
            other => panic!("wrong variant: {other:?}"),
        }

        let answered = JournalEvent::AgentAnswered {
            node: NodeId("review".into()),
            text: "Yes, clause 7.2 permits it.".into(),
            actor: "alice".into(),
        };
        let s = serde_json::to_string(&answered).expect("serializes");
        match serde_json::from_str::<JournalEvent>(&s).expect("round-trips") {
            JournalEvent::AgentAnswered { node, text, actor } => {
                assert_eq!(node.0, "review");
                assert!(text.contains("7.2"));
                assert_eq!(actor, "alice");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// AC20 — the durable format version is PINNED, so it cannot move unannounced.
    ///
    /// Named for what it checks rather than for the slice that added it, because a
    /// constant comparison cannot observe a slice: no change to any variant can fail
    /// this, and a legitimate future bump will. The first version of this test was
    /// called `the_loop_gate_variants_do_not_move_the_format_version`, which promised an
    /// additivity guard it could not deliver — under a genuine wire break
    /// (`#[serde(rename_all = "snake_case")]` on the enum, say) it stays GREEN.
    ///
    /// Additivity is proven elsewhere and deliberately not restated here:
    /// `an_old_journal_event_deserializes_with_the_new_fields_absent` and
    /// `adding_the_signal_events_does_not_break_old_event_loading` decode genuine
    /// pre-slice JSON literals, and those are the two that redden on that mutation.
    /// The only other assertion in the workspace is in
    /// `the_context_budgeted_event_round_trips`, which restates this same pin for SP-7b's
    /// AC12 at the variant that slice added, and is equally blind to a variant being added.
    /// The only non-test readers are a durable journal's resume fence (torii's `PgJournal`) and its
    /// `IncompatibleFormat` error.
    ///
    /// **Nothing in this crate notices that a variant was ADDED.** An earlier version of
    /// this doc claimed "the existing variant-count assertion in this module" did; there
    /// is no such assertion. The `variants.len() > 10` check in
    /// `no_doc_comment_links_a_journal_event_variant_by_its_bare_name` is a LOWER bound
    /// that guards its own scrape against silently finding nothing, and 24 variants
    /// against a bound of 10 cannot detect one more. `fold_journal`
    /// (`orchestrator::executor::support`) carries a `_` catch-all and absorbs an
    /// unknown variant silently. The one real detector is the exhaustive `label` helper
    /// in `crates/orchestrator/src/executor/tests.rs` — and being `#[cfg(test)]`, it is
    /// invisible to `cargo build --workspace`; only `--all-targets` compiles it.
    /// (Verified: with its three loop-gate arms deleted, `cargo build --workspace` exits 0
    /// while `cargo check --workspace --all-targets` exits 101 with one `E0004`. It earned
    /// its keep again when the s4 review added `LoopGateSettled`: that arm was the single
    /// compile error the whole `--all-targets` build produced.)
    #[test]
    fn the_durable_journal_format_version_is_pinned_at_1() {
        assert_eq!(
            FORMAT_VERSION, 1,
            "the durable journal format version moved. Adding a VARIANT must never move \
             it — if this failed alongside a new variant, that variant is not additive \
             and the change is a format break. A DELIBERATE break edits this assertion \
             too, together with the resume fence's migration story \
             (`JournalError::IncompatibleFormat`)."
        );
    }

    /// The THREE variants round-trip, carrying everything an operator needs to see the
    /// question, the menu, the deadline and the decision off the journal alone — plus, for
    /// the executor, which decision a drive already HONOURED.
    ///
    /// Every field is asserted BY VALUE, and that is the point of the test rather than
    /// pedantry. The version this slice first shipped asserted the decided half with
    /// `matches!(.., JournalEvent::LoopGateDecided { .. })` — the variant TAG only — and
    /// built the awaited half with `deadline: None`, which `assert!(deadline.is_none())`
    /// cannot tell apart from a DROPPED field, because `None` is exactly what serde's
    /// default yields. Mutation-proven vacuous: `#[serde(skip)]` on
    /// `LoopGateDecided::option`, on its `actor`, and on `LoopGateAwaited::deadline` each
    /// left it green. Those three are the fields the slice turns on — `option` is the
    /// decision Task 6 matches against the journaled menu (a lost value becomes `""` and
    /// fails the match per AC14b), and `deadline` is the input to the
    /// expiry-before-decision rule — so the guard has to be able to see them. All three
    /// mutations redden this version.
    ///
    /// The `actor` half also pins the field's REQUIREDNESS, not just its value: see the
    /// unattributed-row case below, which is the only thing standing between the
    /// variant's "an approval always records who claimed to give it" contract and a
    /// one-attribute regression back to a silently blank audit row.
    #[test]
    fn the_loop_gate_events_round_trip() {
        let asked_at =
            chrono::DateTime::<chrono::Utc>::from_timestamp(3_000_000, 0).expect("a valid instant");
        let awaited = JournalEvent::LoopGateAwaited {
            node: NodeId("lp/0/__gate__".into()),
            deadline: Some(asked_at),
            prompt: "Continue?".into(),
            menu: vec![crate::graph::LoopGateOption {
                name: "done".into(),
                stops: true,
            }],
        };
        let json = serde_json::to_string(&awaited).expect("serialises");
        let back: JournalEvent = serde_json::from_str(&json).expect("deserialises");
        match back {
            JournalEvent::LoopGateAwaited {
                node,
                prompt,
                menu,
                deadline,
            } => {
                assert_eq!(node.0, "lp/0/__gate__");
                assert_eq!(prompt, "Continue?");
                assert_eq!(menu.len(), 1);
                // The NAME as well as the flag: the name is what `torii run gate decide
                // --option` is matched against, so a menu that survives the wire without
                // its names is a menu no operator can answer.
                assert_eq!(menu[0].name, "done");
                assert!(menu[0].stops);
                // The exact instant, not merely `is_some()` — this is the field whose
                // silent loss is the never-expires bug the variant's own doc names.
                assert_eq!(deadline, Some(asked_at));
            }
            other => panic!("wrong variant: {other:?}"),
        }

        let decided = JournalEvent::LoopGateDecided {
            node: NodeId("lp/0/__gate__".into()),
            option: "done".into(),
            actor: "jerry".into(),
        };
        let json = serde_json::to_string(&decided).expect("serialises");
        let back: JournalEvent = serde_json::from_str(&json).expect("deserialises");
        match back {
            JournalEvent::LoopGateDecided {
                node,
                option,
                actor,
            } => {
                assert_eq!(node.0, "lp/0/__gate__");
                assert_eq!(option, "done");
                assert_eq!(actor, "jerry");
            }
            other => panic!("wrong variant: {other:?}"),
        }

        // A decision whose `actor` field is ABSENT from the row must FAIL to decode, not
        // decode as `""`. This is the guard on the variant's central doc claim — that the
        // type refuses to express an unattributed approval — and it is a real guard, not
        // a restatement of serde's defaults, because one attribute (`#[serde(default)]`
        // on `actor`) turns the refusal back into a silent `""` and there is otherwise
        // nothing to notice. It replaces the `actor: None` case this test carried while
        // the field was an `Option`, whose premise (an anonymous decision is a legal
        // shape) is exactly what the narrowing removed.
        //
        // Hand-written JSON rather than a serialised value: the shape being pinned is one
        // the type can no longer construct, which is the point.
        let unattributed = r#"{"LoopGateDecided":{"node":"lp/0/__gate__","option":"again"}}"#;
        let err = serde_json::from_str::<JournalEvent>(unattributed)
            .expect_err("an approval with no attribution must not decode");
        assert!(
            err.to_string().contains("actor"),
            "the failure must name the missing field so an operator reading a decode \
             error can see WHICH row is unusable; got: {err}"
        );

        // …and the degenerate value that IS still expressible, `""`, round-trips
        // VERBATIM. Nothing in the wire format normalises it to `unknown` or drops it:
        // resolving an unresolvable actor to a name is torii's job at the WRITE side
        // (`cmd::gate::actor_or`), and a reader inventing one here would launder a writer
        // bug into a plausible-looking audit row.
        let claimed_empty = JournalEvent::LoopGateDecided {
            node: NodeId("lp/0/__gate__".into()),
            option: "again".into(),
            actor: String::new(),
        };
        let json = serde_json::to_string(&claimed_empty).expect("serialises");
        match serde_json::from_str::<JournalEvent>(&json).expect("deserialises") {
            JournalEvent::LoopGateDecided { option, actor, .. } => {
                assert_eq!(option, "again");
                assert_eq!(actor, "", "an empty actor is preserved, never re-labelled");
            }
            other => panic!("wrong variant: {other:?}"),
        }

        // The settlement, whose `option` is the field the whole variant exists to carry:
        // it is what the replay resolves against the journaled menu, so a value lost on
        // the wire becomes `""`, matches nothing in any menu, and turns a settled gate
        // into a terminal `NodeFailed` — killing a `Loop` that had already succeeded, on
        // the very resume path the variant was added to protect. Asserted BY VALUE for
        // the reason the two above are, and mutation-proven the same way
        // (`#[serde(skip)]` on `option` reddens this).
        let settled = JournalEvent::LoopGateSettled {
            node: NodeId("lp/0/__gate__".into()),
            option: "again".into(),
        };
        let json = serde_json::to_string(&settled).expect("serialises");
        match serde_json::from_str::<JournalEvent>(&json).expect("deserialises") {
            JournalEvent::LoopGateSettled { node, option } => {
                assert_eq!(node.0, "lp/0/__gate__");
                assert_eq!(option, "again");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// SP-7b AC12 — the `ContextBudgeted` variant round-trips and the fence stays at 1.
    ///
    /// The round-trip is compared as a whole `Debug` rendering rather than field by field,
    /// because only TWO of the seven fields are read back — `budget_bytes`, the value, and
    /// `effect_id`, the key it folds under — while the other five are disclosure, and a
    /// disclosure field silently lost on the wire would leave `fold_journal`, the only
    /// executor code that reads this event at all, entirely unaffected. Comparing the whole
    /// rendering covers all seven, and any field added later, without naming them.
    ///
    /// The `FORMAT_VERSION` assertion here is a deliberate restatement of
    /// `the_durable_journal_format_version_is_pinned_at_1`, not an independent guard: it is
    /// what makes "additive variant ⇒ the fence does not move" checkable at the variant
    /// rather than only in a test three hundred lines away. It CANNOT detect the added
    /// variant, for the reason that test's own doc gives at length. What detects an added
    /// variant is the exhaustive `label` helper in
    /// `crates/orchestrator/src/executor/tests.rs`, and only under `--all-targets`.
    ///
    /// The other half of AC12 — "a journal written before this slice loads and folds
    /// unchanged" — is already proven by the two tests that decode genuine pre-slice JSON
    /// literals and now do so against the grown enum:
    /// `an_old_journal_event_deserializes_with_the_new_fields_absent` and
    /// `adding_the_signal_events_does_not_break_old_event_loading`. Adding a VARIANT cannot
    /// change how an externally-tagged enum decodes a tag it already knew, so this test
    /// deliberately does not restate that.
    #[test]
    fn the_context_budgeted_event_round_trips() {
        let ev = JournalEvent::ContextBudgeted {
            node: NodeId("n1".into()),
            effect_id: EffectId("eid-1".into()),
            budget_bytes: 11_232,
            source_window: 4096,
            retained_bytes: 900,
            dropped_deps: 2,
            dropped_tools: vec!["gamma".into()],
        };
        let json = serde_json::to_string(&ev).expect("serialises");
        assert!(
            json.contains("ContextBudgeted"),
            "externally tagged: {json}"
        );
        let back: JournalEvent = serde_json::from_str(&json).expect("deserialises");
        assert_eq!(format!("{back:?}"), format!("{ev:?}"));
        assert_eq!(
            FORMAT_VERSION, 1,
            "an additive variant must not bump the format fence"
        );
    }

    /// AG-2's node-keyed `DecisionHookFired` serializes exactly as it shipped — the bytes a
    /// hooked journal already holds — and a row written before `decision` existed still
    /// reads back as covering any decision.
    #[test]
    fn the_node_decision_hook_marker_keeps_its_shipped_bytes() {
        let ev = JournalEvent::DecisionHookFired {
            node: NodeId("gate".into()),
            decision: Some(3),
            effect_id: None,
        };
        assert_eq!(
            serde_json::to_string(&ev).expect("serialises"),
            r#"{"DecisionHookFired":{"node":"gate","decision":3}}"#
        );
        let old: JournalEvent =
            serde_json::from_str(r#"{"DecisionHookFired":{"node":"gate"}}"#).expect("reads");
        assert_eq!(
            format!("{old:?}"),
            format!(
                "{:?}",
                JournalEvent::DecisionHookFired {
                    node: NodeId("gate".into()),
                    decision: None,
                    effect_id: None,
                }
            )
        );
    }

    /// AG-2 × AG-15: a confirm-call marker carries its `effect_id` and round-trips whole.
    #[test]
    fn the_tool_confirm_decision_hook_marker_round_trips() {
        let ev = JournalEvent::DecisionHookFired {
            node: NodeId("n1".into()),
            decision: Some(7),
            effect_id: Some(EffectId("eid-2".into())),
        };
        let json = serde_json::to_string(&ev).expect("serialises");
        assert_eq!(
            json,
            r#"{"DecisionHookFired":{"node":"n1","decision":7,"effect_id":"eid-2"}}"#
        );
        let back: JournalEvent = serde_json::from_str(&json).expect("deserialises");
        assert_eq!(format!("{back:?}"), format!("{ev:?}"));
    }

    /// AG-15 — the tool-confirmation and escalation events round-trip whole; the fence stays 1.
    /// Compared as whole `Debug` renderings for the reason `ContextBudgeted`'s test gives.
    #[test]
    fn the_ag15_events_round_trip() {
        let at = chrono::DateTime::from_timestamp(1_000, 0).expect("valid");
        for ev in [
            JournalEvent::ToolConfirmAwaited {
                node: NodeId("n1".into()),
                effect_id: EffectId("eid-1".into()),
                tool: "deploy".into(),
                arguments: "{\"env\":\"prod\"}".into(),
                args_hash: "h".into(),
                deadline: Some(at),
            },
            JournalEvent::ToolConfirmAwaited {
                node: NodeId("n1".into()),
                effect_id: EffectId("eid-2".into()),
                tool: "deploy".into(),
                arguments: String::new(),
                args_hash: "h".into(),
                deadline: None,
            },
            JournalEvent::ToolConfirmDecided {
                node: NodeId("n1".into()),
                effect_id: EffectId("eid-1".into()),
                approved: false,
                actor: "alice".into(),
                note: Some("use staging".into()),
            },
            JournalEvent::AgentEscalated {
                node: NodeId("review".into()),
                from: "reviewer".into(),
                to: "lead".into(),
                deadline: Some(at),
            },
        ] {
            let json = serde_json::to_string(&ev).expect("serialises");
            let back: JournalEvent = serde_json::from_str(&json).expect("deserialises");
            assert_eq!(format!("{back:?}"), format!("{ev:?}"));
        }
        assert_eq!(
            FORMAT_VERSION, 1,
            "an additive variant must not bump the format fence"
        );
    }

    /// No doc comment in this file may link a `JournalEvent` variant by its BARE name.
    ///
    /// An enum variant is not in scope as a bare rustdoc path, so a link whose whole
    /// target is `GateAwaited` does not resolve: rustdoc emits `unresolved link` and
    /// renders the text verbatim, so the reader silently loses the cross-reference.
    /// (This doc deliberately never writes that broken form out — the scan below is
    /// textual and cannot tell a specimen from an offender.) The variants are
    /// this crate's most-linked items — every new event's doc points at the one it was
    /// modelled on — which is exactly why this keeps happening: SP-6 s3 Task 2 added
    /// two (`GateAwaited`, `GateDecided`) and took this crate from 5 rustdoc warnings
    /// to 7 before review caught it. `cargo doc`'s warnings are not part of
    /// `cargo test`, so nothing but a guard like this one fails on them.
    ///
    /// The fix at every site is the qualified form `[`JournalEvent::GateAwaited`]`,
    /// which resolves. This test reads the enum's own source for the variant list
    /// rather than hard-coding it, so a variant added later is covered on arrival.
    #[test]
    fn no_doc_comment_links_a_journal_event_variant_by_its_bare_name() {
        let src = include_str!("journal.rs");

        // Variant names: the 4-space-indented `Name {` / `Name,` lines inside the
        // `pub enum JournalEvent { .. }` block, which ends at the first column-0 `}`.
        let variants: Vec<&str> = src
            .lines()
            .skip_while(|l| !l.starts_with("pub enum JournalEvent {"))
            .skip(1)
            .take_while(|l| !l.starts_with('}'))
            .filter_map(|l| {
                let name = l.strip_prefix("    ")?;
                let name = name.strip_suffix(" {").or_else(|| name.strip_suffix(','))?;
                name.chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_uppercase())
                    .then_some(name)
                    .filter(|n| n.chars().all(|c| c.is_alphanumeric() || c == '_'))
            })
            .collect();
        assert!(
            variants.len() > 10
                && variants.contains(&"GateAwaited")
                && variants.contains(&"LoopGateAwaited"),
            "the scrape found {variants:?}. Either it broke — in which case the guard \
             below would pass vacuously, which is what this check exists to prevent — \
             or one of the two named sentinels was legitimately REMOVED, in which case \
             pick a different one. This is a LOWER bound and two spot-checks, not a \
             variant census: it cannot notice a variant being added, and nothing in \
             this crate can (see \
             `the_durable_journal_format_version_is_pinned_at_1`)."
        );

        // Every ``[`target`]`` NOT followed by `(` — i.e. a link with no explicit
        // path, which must therefore resolve `target` on its own.
        let mut offenders: Vec<(usize, &str)> = Vec::new();
        for (i, line) in src.lines().enumerate() {
            let mut rest = line;
            while let Some(open) = rest.find("[`") {
                let after = &rest[open + 2..];
                let Some(close) = after.find("`]") else { break };
                let target = &after[..close];
                let tail = &after[close + 2..];
                if !tail.starts_with('(') && variants.contains(&target) {
                    offenders.push((i + 1, target));
                }
                rest = tail;
            }
        }
        assert!(
            offenders.is_empty(),
            "bare-name links to JournalEvent variants do not resolve; qualify them as \
             [`JournalEvent::<Variant>`]: {offenders:?}"
        );
    }
    /// AG-8 #142: the `SignalAwaited` first-wins fold — the exported form of the
    /// executor's incremental fold (`orchestrator::executor::support::fold_journal`),
    /// for consumers that read the journal without driving it (torii's
    /// run-signal/status surface kept its own copy; it calls this now).
    ///
    /// Semantics, mirroring the executor's arms exactly: the FIRST
    /// `SignalAwaited` per node wins (`entry().or_insert`) — a later wait must
    /// not push the deadline forward on every resume, or a run force-woken
    /// every ten minutes with a one-hour timeout would never expire. A
    /// deadline-LESS wait is a real value, `Some(node) -> None`, not a dropped
    /// entry: the key answers "has this node begun waiting?", which is a
    /// different question from "by when?". `events` must be in `load` order
    /// (ascending `Seq`); non-signal events are ignored.
    #[test]
    fn signal_deadlines_is_first_wins_and_keeps_deadline_less_waits() {
        let d = |s: i64| chrono::DateTime::<chrono::Utc>::from_timestamp(s, 0).unwrap();
        let ev = |seq: u64, node: &str, deadline: Option<i64>| {
            (
                seq,
                JournalEvent::SignalAwaited {
                    node: NodeId(node.into()),
                    deadline: deadline.map(d),
                },
            )
        };
        let events = vec![
            ev(1, "later", Some(100)),
            (
                2,
                JournalEvent::RunStarted {
                    version: "v1".into(),
                    budget: None,
                    money_budget: None,
                    issuer: None,
                },
            ),
            ev(3, "later", Some(999)),
            ev(4, "forever", None),
            ev(5, "forever", Some(50)),
            (6, JournalEvent::RunCompleted),
        ];
        let got = super::signal_deadlines(&events);
        assert_eq!(
            got.get(&NodeId("later".into())),
            Some(&Some(d(100))),
            "first wait wins; the later one must not move the deadline"
        );
        assert_eq!(
            got.get(&NodeId("forever".into())),
            Some(&None),
            "a deadline-less wait is a real value, folded as None"
        );
        assert_eq!(
            got.get(&NodeId("other".into())),
            None,
            "nodes with no wait are absent"
        );
    }
}
