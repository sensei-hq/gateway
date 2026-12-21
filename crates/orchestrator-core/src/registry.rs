//! In-memory agent/skill/tool registry (zero-I/O). Definitions parse from a
//! controlled md+frontmatter subset; a directory loader is deferred (SP-1 later).

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use crate::effect::EffectClass;
use crate::error::OrchestratorError;

/// A reference to an agent by name (an `Agent` node carries one).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct AgentRef(pub String);

/// What answers an agent: a model, or a person.
///
/// SP-6 s3. `Model` is the serde default, so every existing `AgentDefinition`,
/// every `config_agents` jsonb row and every registry fixture deserializes
/// unchanged — the same additivity discipline s1 and s2 used for their journal
/// events.
///
/// The timeout lives HERE rather than on `NodeKind::Agent` so the role and its SLA
/// travel together ("legal-reviewer always has 48h") and the graph never changes —
/// which is what makes a human-backed role substitutable at the `AgentRef`. The
/// cost, stated: one SLA per role, not per use site.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub enum AgentBacking {
    #[default]
    Model,
    Human {
        timeout: Option<chrono::Duration>,
    },
}

/// An agent: role→chain, its skills/tools (by name), and its system-prompt body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentDefinition {
    pub name: String,
    pub area: String,
    pub kind: String,
    /// An explicit gateway chain-id override. `None` → resolve via the
    /// `(area,kind)` binding table. See [`Registry::resolve_chain`].
    pub chain: Option<String>,
    /// Per-phase chain overrides (phase → chain-id); empty when unused.
    #[serde(default)]
    pub chains: HashMap<String, String>,
    /// Per-tool permission grants (tool name → granted scope, §287) — the
    /// runtime ceiling. NOT checked at load; enforced per-call at runtime against
    /// `Tool::required(args)` (ceiling model, SP-4 s1). Empty when unused.
    #[serde(default)]
    pub grants: HashMap<String, Permissions>,
    pub tools: Vec<String>,
    pub skills: Vec<String>,
    pub system_prompt: String,
    /// SP-6 s3: who answers. `#[serde(default)]` ⇒ absent means `Model`, so no
    /// existing config changes.
    #[serde(default)]
    pub backed_by: AgentBacking,
    /// SP-REG-3: designate THE planner for [`PlannerRef::Select`](crate::graph::PlannerRef).
    /// `Executor::planner_candidates` orders a marked agent FIRST, so
    /// `RulePlannerSelector`'s `candidates.first()` picks it instead of whichever name
    /// sorts lowest. Two marked agents is a loud `RegistryLoad` at load; zero marked
    /// keeps today's name order.
    ///
    /// **Binding for `RulePlannerSelector` (the one production wires), ADVISORY for
    /// `LlmPlannerSelector`** — the latter preserves candidate order when building its
    /// menu, but then asks a model to choose and returns whatever name comes back, so
    /// position is a nudge, not a designation.
    ///
    /// `#[serde(default)]` ⇒ absent means unmarked, so every `config_agents` row
    /// written before this slice still deserializes. Without it ONE pre-slice row
    /// fails `read_all`'s `collect::<Result<_,_>>()` and bricks the whole registry
    /// load.
    #[serde(default)]
    pub default_planner: bool,
    /// AG-15: a per-tool CALL CEILING (tool name → the most calls of that tool one
    /// invocation of this agent may make). The call after the ceiling is refused with a
    /// terse `call_limit_reached` fed back to the model, exactly as an ungranted tool is.
    ///
    /// **Scope: ONE agent invocation** — one ReAct loop, i.e. one `Agent` node, one
    /// `Map`/`Consolidate` child, one `Loop` iteration's body. Not the whole run: the count
    /// is derived from the invocation's own transcript, which the journal replays turn by
    /// turn, so it is replay-safe by construction; a run-wide count would race between
    /// concurrently driven `Map` children and so decide differently on a resume.
    ///
    /// **What counts is every call the model REQUESTED**, in transcript order — including
    /// one denied by its grant, refused at confirmation, or refused by this very ceiling.
    /// A count of calls that actually EXECUTED would need each prior call's outcome, which
    /// a memo replay hands back only as an opaque recorded value.
    ///
    /// Every key must name a tool the agent LISTS and every ceiling must be at least 1,
    /// both checked at load ([`Registry::validate`]). `#[serde(default)]` ⇒ absent means no
    /// ceiling, and `skip_serializing_if` keeps an unused field off the serialized form, so
    /// existing `config_agents` rows and registries are byte-identical.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub tool_limits: HashMap<String, u32>,
    /// AG-15: CONFIRM-BEFORE-RUN. Every call of a tool named here pauses the run on a human
    /// decision BEFORE the tool executes (`ToolConfirmAwaited` → `ToolConfirmDecided`), and
    /// runs only if approved. A rejection — or a deadline that passes first — feeds a terse
    /// `not_confirmed` refusal back to the model, exactly as an ungranted tool is.
    ///
    /// Each entry must name a tool the agent LISTS (checked at load). Who may answer is the
    /// operator surface's concern (`torii`); the decision records an `actor`, as a gate does.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub confirm_tools: Vec<String>,
    /// AG-15: how long a tool confirmation waits before it counts as refused. `None` waits
    /// indefinitely. Meaningful only with a non-empty `confirm_tools`, positive, and no
    /// longer than `MAX_AWAIT_SIGNAL_TIMEOUT` — all checked at load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm_timeout: Option<chrono::Duration>,
    /// AG-15: the agent a human-backed agent's question is handed to when its SLA
    /// (`AgentBacking::Human { timeout }`) expires unanswered, instead of failing the node.
    ///
    /// The escalation target is asked the SAME journaled question (not one recomposed from
    /// its own prompt), on its OWN SLA starting at the escalation instant, and it may itself
    /// escalate — a chain, which load rejects if it cycles. Only the last agent in the chain
    /// expiring fails the node. Legal only on a human-backed agent with a timeout, and the
    /// target must exist, be human-backed and not be the agent itself — all checked at load.
    /// Applies to a top-level human-backed `Agent` node; a `GateSpec::Human` loop gate does
    /// not escalate, and its expiry failure says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalate_to: Option<String>,
    /// AG-8 #154: a floor on what one of this agent's model calls may produce. The
    /// agent's turn requests carry `max_tokens` AT LEAST this value, so a writer
    /// agent is never silently capped at a model's small default — the request
    /// asks for room and the chain must be able to serve it.
    ///
    /// A FLOOR on the cap, not on the generation: `max_tokens` stays a cap (the
    /// model may stop earlier), and the budget clamp can still lower it — so on
    /// a budgeted run the floor is the caller's term in the clamp's `min`, and
    /// the run's remaining budget remains the binding limit. `None` (and every
    /// pre-slice definition) sends no cap, exactly as before.
    ///
    /// Must be positive, and legal only on a model-backed agent (a human-backed
    /// agent never calls a provider) — both checked at load
    /// ([`Registry::validate`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_output_tokens: Option<u32>,
}

/// A skill: an injectable instruction module composed into a prompt by name.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillDef {
    pub name: String,
    pub description: Option<String>,
    pub body: String,
    /// When this skill is composed into the prompt (§129); default `Always`.
    #[serde(default)]
    pub activation: Activation,
}

/// A tool's schema + effect class (the model-facing metadata + replay class).
/// The executable side lives in the orchestrator's tool runtime.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: serde_json::Value,
    pub effect_class: EffectClass,
    /// TTL (seconds) for an `Observation` tool's memoized read; `None` = never
    /// memoize (always re-read on resume). Ignored for Pure/Mutation.
    pub ttl_secs: Option<u64>,
    /// Provenance `source` label recorded with an Observation. Defaults to the tool name.
    pub source: Option<String>,
    /// The tool's declared **maximum surface** (§132) — for disclosure. The
    /// agent's grant is the runtime ceiling, and each call is authorized against
    /// `Tool::required(args)` at runtime (SP-4 s1); `validate` no longer checks
    /// that a grant covers this.
    #[serde(default)]
    pub permissions: Permissions,
    /// When this tool's schema is exposed to the model (§129); default `Always`.
    #[serde(default)]
    pub activation: Activation,
    /// Credential refs this tool needs (SP-4 broker); resolved by the injected
    /// `CredentialBroker` and injected into the call's `ToolContext.credentials`
    /// (ephemeral). Empty ⇒ the tool needs no credentials.
    #[serde(default)]
    pub credentials: Vec<String>,
    /// When `true`, an argument-validation failure is fed back to the model
    /// as a tool result so it can correct itself and retry (gh#100/#101),
    /// instead of ending the node. Default `false` (fail loud).
    #[serde(default)]
    pub llm_retry_on_failure: bool,
}

impl ToolSpec {
    /// Validate call `args` against `input_schema` (gh#100): `args` must be
    /// an object, every `required` field must be present, and every present
    /// property with a declared `type` must have it (plus `enum` membership).
    /// A minimal JSON-Schema subset — deliberately small so it never
    /// rejects a call the tool itself would accept. Returns `Err(detail)`
    /// naming the exact fields, for the caller's correction loop.
    pub fn validate_args(&self, args: &serde_json::Value) -> Result<(), String> {
        validate_args_against_schema(self.name(), &self.input_schema, args)
    }

    fn name(&self) -> &str {
        &self.name
    }
}

/// Shared validator (see [`ToolSpec::validate_args`]).
pub fn validate_args_against_schema(
    tool: &str,
    schema: &serde_json::Value,
    args: &serde_json::Value,
) -> Result<(), String> {
    let obj = args.as_object().ok_or_else(|| {
        format!(
            "{tool}: arguments must be a JSON object, got {}",
            json_type_name(args)
        )
    })?;
    let schema_obj = schema.as_object();
    let properties = schema_obj
        .and_then(|s| s.get("properties"))
        .and_then(|p| p.as_object());
    let required: Vec<&str> = schema_obj
        .and_then(|s| s.get("required"))
        .and_then(|r| r.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
        .unwrap_or_default();
    let mut problems: Vec<String> = Vec::new();
    for field in &required {
        if !obj.contains_key(*field) {
            problems.push(format!("missing required field '{field}'"));
        }
    }
    if let Some(props) = properties {
        for (field, value) in obj {
            let Some(prop_schema) = props.get(field) else {
                continue;
            };
            if let Some(err) = check_value(field, value, prop_schema) {
                problems.push(err);
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

fn json_type_name(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

fn check_value(
    field: &str,
    value: &serde_json::Value,
    schema: &serde_json::Value,
) -> Option<String> {
    let schema_obj = schema.as_object()?;
    if let Some(allowed) = schema_obj.get("enum").and_then(|e| e.as_array())
        && !allowed.contains(value)
    {
        return Some(format!(
            "field '{field}' must be one of {}, got {value}",
            allowed
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let expected = schema_obj.get("type").and_then(|t| t.as_str())?;
    let ok = match expected {
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.is_number() && value.as_i64().is_some(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => true, // unknown type name: do not reject (never stricter than the tool)
    };
    if ok {
        None
    } else {
        Some(format!(
            "field '{field}' must be a {expected}, got {}",
            json_type_name(value)
        ))
    }
}

/// A capability declaration — used BOTH as a tool's required needs
/// (`ToolSpec.permissions`) and an agent's per-tool grant
/// (`AgentDefinition.grants[tool]`). Secure default: deny/empty everything.
/// Declarations only this slice — runtime enforcement is SP-4.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Permissions {
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub network: NetworkPolicy,
    #[serde(default)]
    pub caps: ResourceCaps,
}

/// Network egress policy. Default `Deny` (secure) — pinned via `#[default]` on
/// the variant so it survives reordering.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub enum NetworkPolicy {
    #[default]
    Deny,
    Hosts(Vec<String>),
    Any,
}

/// Resource ceilings; `None` = unbounded (on a grant) / no requirement (on a need).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ResourceCaps {
    #[serde(default)]
    pub cpu_ms: Option<u64>,
    #[serde(default)]
    pub mem_bytes: Option<u64>,
    #[serde(default)]
    pub wall_ms: Option<u64>,
    /// Ceiling on captured stdout/stderr bytes per stream (gh#157). Past
    /// the cap the reader keeps draining (discarding) so the child never
    /// deadlocks on a full pipe; the outcome flags the truncation.
    /// `None` = unbounded capture (the pre-cap behavior).
    #[serde(default)]
    pub output_bytes: Option<u64>,
}

impl Permissions {
    /// Does `self` (an agent's grant) cover `need` (a tool's declared needs)?
    /// paths: each need is prefixed by some grant path. commands: needed ⊆ granted.
    /// network/caps: see `NetworkPolicy::covers`/`ResourceCaps::covers`.
    pub fn covers(&self, need: &Permissions) -> bool {
        need.paths
            .iter()
            .all(|p| self.paths.iter().any(|g| path_covers(g, p)))
            && need.commands.iter().all(|c| self.commands.contains(c))
            && self.network.covers(&need.network)
            && self.caps.covers(&need.caps)
    }
}

impl NetworkPolicy {
    /// `Any` covers all; `Hosts(G)` covers `Hosts(N)` iff N⊆G and covers `Deny`;
    /// `Deny` covers only `Deny`.
    fn covers(&self, need: &NetworkPolicy) -> bool {
        match (self, need) {
            (NetworkPolicy::Any, _) => true,
            (_, NetworkPolicy::Deny) => true,
            (NetworkPolicy::Hosts(g), NetworkPolicy::Hosts(n)) => {
                n.iter().all(|h| g.iter().any(|gh| host_covers(gh, h)))
            }
            _ => false,
        }
    }
}

impl ResourceCaps {
    fn covers(&self, need: &ResourceCaps) -> bool {
        cap_covers(self.cpu_ms, need.cpu_ms)
            && cap_covers(self.mem_bytes, need.mem_bytes)
            && cap_covers(self.wall_ms, need.wall_ms)
            && cap_covers(self.output_bytes, need.output_bytes)
    }
}

/// A single cap dimension: no requirement → covered; grant `None` = unlimited →
/// covers any need; else the grant ceiling must be ≥ the need.
fn cap_covers(grant: Option<u64>, need: Option<u64>) -> bool {
    match (grant, need) {
        (_, None) => true,
        (None, Some(_)) => true,
        (Some(g), Some(n)) => g >= n,
    }
}

/// Does the grant path `g` cover the need path `n`? Component-aware: `g`'s path
/// segments must be a prefix of `n`'s. `/workspace` covers `/workspace/sub` but not
/// `/workspace-secret`. An empty grant covers nothing; a need containing `..` is
/// rejected (no traversal). Lexical only — symlink/realpath confinement is the
/// sandbox's job (SP-4 slice 4).
/// Paths are assumed absolute and normalized (canonicalization is the sandbox's
/// job); a grant of `/` covers the whole tree.
fn path_covers(g: &str, n: &str) -> bool {
    if g.is_empty() {
        return false;
    }
    if n.split('/').any(|s| s == "..") {
        return false;
    }
    let gs: Vec<&str> = g
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    let ns: Vec<&str> = n
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    gs.len() <= ns.len() && gs.iter().zip(&ns).all(|(a, b)| a == b)
}

/// Does the grant host `g` cover the need host `n`? Exact match, or a `*.suffix`
/// wildcard grant matching any subdomain of `suffix` (not the bare domain).
/// Case-insensitive.
fn host_covers(g: &str, n: &str) -> bool {
    let (g, n) = (g.to_lowercase(), n.to_lowercase());
    match g.strip_prefix("*.") {
        Some(suffix) => n
            .strip_suffix(&suffix)
            .is_some_and(|prefix| prefix.ends_with('.')),
        None => g == n,
    }
}

/// Scores the similarity between an agent's query and a skill/tool's candidate text.
///
/// The similarity source behind [`Activation::OnSemantic`]. Only the mechanism is
/// defined here; which embeddings (or any other model of similarity) back an
/// implementation is data the config author chooses — see the docs on
/// [`Activation::is_active_with`] for the determinism rule implementations are bound by.
pub trait SemanticScorer {
    /// Score `query` against `candidate`; higher means more similar.
    ///
    /// Returns `None` when the scorer cannot score the pair (e.g. no embeddings
    /// available) — the candidate is then simply inactive, never an error.
    fn score(&self, query: &str, candidate: &str) -> Option<f32>;
}

/// When a skill/tool is composed into the prompt (definition-level, §129).
/// `Always` (default) = unconditional inclusion (today's behavior). `OnKeywords`
/// = progressive disclosure: include only when the agent's input matches.
/// `OnSemantic` = the same, but driven by a [`SemanticScorer`]'s similarity
/// between the input and the candidate's text instead of a literal keyword hit.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub enum Activation {
    #[default]
    Always,
    OnKeywords(Vec<String>),
    /// Active when a [`SemanticScorer`] scores the query against the candidate's
    /// text at or above `threshold`. `threshold` must be finite and within
    /// `[0.0, 1.0]` — anything else never matches (fail closed, never a match).
    /// With no scorer available the candidate stays inactive; production passes
    /// none until a similarity source is wired, so this is inert by default.
    OnSemantic {
        threshold: f32,
    },
}

impl Activation {
    /// Is this active for `query` (the agent's rendered input text)?
    /// `Always` → true. `OnKeywords` → true iff `query` contains ANY keyword,
    /// case-insensitively (an empty keyword list matches nothing; an empty
    /// keyword `""` never matches, so it can't accidentally match everything).
    /// `OnSemantic` → false: without a scorer and a candidate there is nothing to
    /// score, and [`Self::is_active_with`] is the entry point that carries them.
    pub fn is_active(&self, query: &str) -> bool {
        self.is_active_with(query, "", None)
    }

    /// [`Self::is_active`] plus `OnSemantic`'s inputs: `candidate` is the text the
    /// scorer compares the query against (a skill's body, a tool's description)
    /// and `scorer` the similarity source, when one is available.
    ///
    /// `OnSemantic` fires iff the threshold is a finite number in `[0.0, 1.0]`, a
    /// scorer is present, it returns a finite score, and the score is at or above
    /// the threshold. Every other combination of those four is inactive — a
    /// missing scorer, an unscorable pair, or a degenerate number degrades to
    /// "hidden", never to an error or an accidental match.
    ///
    /// Implementations of [`SemanticScorer`] must be deterministic: the verdict
    /// decides whether a skill body / tool schema enters the system prompt, which
    /// is hashed into `agent_input_hash` and journaled, so a scorer that answers
    /// differently on re-drive would make the same turn hash differently.
    pub fn is_active_with(
        &self,
        query: &str,
        candidate: &str,
        scorer: Option<&dyn SemanticScorer>,
    ) -> bool {
        match self {
            Activation::Always => true,
            Activation::OnKeywords(kw) => {
                let q = query.to_lowercase();
                kw.iter()
                    .any(|k| !k.is_empty() && q.contains(&k.to_lowercase()))
            }
            Activation::OnSemantic { threshold } => {
                if !threshold.is_finite() || !(0.0..=1.0).contains(threshold) {
                    return false;
                }
                scorer
                    .and_then(|s| s.score(query, candidate))
                    .is_some_and(|v| v.is_finite() && v >= *threshold)
            }
        }
    }
}

/// A registry role binding: `(area, kind)` → a gateway chain-id. The policy
/// table that lets one edit re-point every agent of that role (§122).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChainBinding {
    pub area: String,
    pub kind: String,
    pub chain: String,
}

/// The registry's config as domain objects — the backend-agnostic payload a
/// [`ConfigSource`] yields (no serialization format in the contract, so a DB /
/// HTTP backend maps its own representation → these directly).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RegistryConfig {
    pub agents: Vec<AgentDefinition>,
    pub skills: Vec<SkillDef>,
    pub tools: Vec<ToolSpec>,
    pub chain_bindings: Vec<ChainBinding>,
}

/// A pluggable source of registry config (SP-2). **This is the extension seam**
/// backends implement — a filesystem source and an in-memory store here, torii's
/// tenant-scoped `PgConfigStore` (sensei-hq/torii) — while [`Registry`] itself is the uniform,
/// backend-agnostic *assembled result* (built + validated by
/// [`Registry::from_config`]), NOT an extension point.
#[async_trait::async_trait]
pub trait ConfigSource: Send + Sync {
    /// Load the whole registry config (a one-shot snapshot; hot-reload re-calls it).
    async fn load(&self) -> Result<RegistryConfig, OrchestratorError>;

    /// The durable config generation, if this source is versioned. Default `None`
    /// ⇒ [`RegistryHandle`] keeps its local monotonic counter (filesystem / in-memory
    /// are unversioned). A versioned backend (torii's `PgConfigStore`) returns
    /// `Some(n)` so the generation is globally meaningful across processes.
    async fn version(&self) -> Result<Option<u64>, OrchestratorError> {
        Ok(None)
    }

    /// Load the config AND its generation as ONE consistent pair.
    ///
    /// The default performs the two reads separately — correct for unversioned
    /// sources (`version()` is `None`, so there is no generation for the content
    /// to be inconsistent with). A **versioned** backend MUST override this with
    /// a single-snapshot read: otherwise a concurrent writer can hand back a torn
    /// (stale config, fresh generation) pair, a run stamps a fresh-generation
    /// fence over stale config, and a later resume matches the fence and silently
    /// continues under different config (SP-DATA-2 carry-forward).
    /// A tripwire guards the footgun: reaching this default WITH a `Some(_)`
    /// version means a versioned backend forgot to override it, which otherwise
    /// fails silently (no compile error, no runtime signal) and reopens the
    /// hazard above. It is a hard error, not a `debug_assert!` — the latter
    /// compiles out in release, which is precisely where a torn pair would do
    /// its damage unobserved. Reaching it is always a programming error, and
    /// this codebase fails loud on those (`IncompatibleFormat`,
    /// `VersionFenceMismatch`, `ContentDigestMiss`).
    async fn load_versioned(&self) -> Result<(RegistryConfig, Option<u64>), OrchestratorError> {
        // `load()` first, so a source whose load fails propagates ITS error rather
        // than being masked by the tripwire.
        let cfg = self.load().await?;
        let ver = self.version().await?;
        if ver.is_some() {
            return Err(OrchestratorError::RegistryLoad(
                "ConfigSource::version() returned Some(_) through the DEFAULT load_versioned() — a \
                 versioned source MUST override load_versioned with a single atomic snapshot, or it \
                 reopens the torn (stale config, fresh generation) read hazard"
                    .into(),
            ));
        }
        Ok((cfg, ver))
    }
}

/// The WRITE side of a versioned config source (torii move, TM-2, gateway#78): replace the
/// whole registry AND advance its generation in one atomic step. The read side is
/// [`ConfigSource`]; a `ConfigStore` is always versioned, so its `version()` returns `Some(_)`
/// (`Some(0)` before the first write) and it MUST override
/// [`ConfigSource::load_versioned`] with a single consistent snapshot.
///
/// This is the seam the operator CLI's `config push` writes through, so it can run against any
/// backend — the gateway's in-memory store, or torii's tenant-scoped Postgres store — instead
/// of one concrete type.
#[async_trait::async_trait]
pub trait ConfigStore: ConfigSource {
    /// Replace the whole registry and advance the generation, atomically. Returns the new
    /// generation. Concurrent writers serialize: each lands wholly before or after another,
    /// never merged.
    async fn store_and_bump(&self, cfg: &RegistryConfig) -> Result<u64, OrchestratorError>;

    /// Compare-and-swap form of [`store_and_bump`](Self::store_and_bump): write ONLY if the
    /// current generation is still `expected`. `Ok(None)` ⇒ it moved and NOTHING was written;
    /// `Ok(Some(v))` ⇒ written, `v` is the new generation. A first push is `expected = 0`
    /// against a store that has never been written.
    async fn store_and_bump_if(
        &self,
        cfg: &RegistryConfig,
        expected: u64,
    ) -> Result<Option<u64>, OrchestratorError>;
}

/// In-memory registry of agents/skills/tool-specs, built by a demo/preset
/// builder or from parsed frontmatter. Pure config: no I/O, no persistence.
#[derive(Debug, Clone, Default)]
pub struct Registry {
    agents: HashMap<String, AgentDefinition>,
    skills: HashMap<String, SkillDef>,
    tools: HashMap<String, ToolSpec>,
    chain_bindings: HashMap<(String, String), String>,
}

impl Registry {
    pub fn with_agent(mut self, a: AgentDefinition) -> Self {
        self.agents.insert(a.name.clone(), a);
        self
    }
    pub fn with_skill(mut self, s: SkillDef) -> Self {
        self.skills.insert(s.name.clone(), s);
        self
    }
    pub fn with_tool(mut self, t: ToolSpec) -> Self {
        self.tools.insert(t.name.clone(), t);
        self
    }
    pub fn agent(&self, name: &str) -> Option<&AgentDefinition> {
        self.agents.get(name)
    }
    pub fn skill(&self, name: &str) -> Option<&SkillDef> {
        self.skills.get(name)
    }
    pub fn tool(&self, name: &str) -> Option<&ToolSpec> {
        self.tools.get(name)
    }
    /// Enumerate all agent definitions (for planner discovery + feasibility).
    pub fn agents(&self) -> impl Iterator<Item = &AgentDefinition> {
        self.agents.values()
    }
    /// Enumerate all skill definitions.
    pub fn skills(&self) -> impl Iterator<Item = &SkillDef> {
        self.skills.values()
    }
    /// Enumerate all tool specs.
    pub fn tools(&self) -> impl Iterator<Item = &ToolSpec> {
        self.tools.values()
    }
    /// Distinct chain ids the registry references (agent `chain`, per-phase
    /// `chains`, and `(area,kind)` bindings), sorted. Best-effort menu — the full
    /// gateway catalog is not registry-visible.
    pub fn chain_names(&self) -> Vec<String> {
        let mut set = std::collections::BTreeSet::new();
        for a in self.agents.values() {
            if let Some(c) = &a.chain {
                set.insert(c.clone());
            }
            for c in a.chains.values() {
                set.insert(c.clone());
            }
        }
        for c in self.chain_bindings.values() {
            set.insert(c.clone());
        }
        set.into_iter().collect()
    }
    /// Every `(area, kind) → chain` binding, as `(area, kind, chain)`. Lets a caller that must
    /// say WHICH binding references a missing chain attribute it (`chain_names` is a set).
    pub fn chain_bindings(&self) -> impl Iterator<Item = (&str, &str, &str)> {
        self.chain_bindings
            .iter()
            .map(|((area, kind), chain)| (area.as_str(), kind.as_str(), chain.as_str()))
    }
    pub fn with_chain_binding(mut self, b: ChainBinding) -> Self {
        self.chain_bindings.insert((b.area, b.kind), b.chain);
        self
    }
    pub fn chain_binding(&self, area: &str, kind: &str) -> Option<&str> {
        self.chain_bindings
            .get(&(area.to_string(), kind.to_string()))
            .map(String::as_str)
    }

    /// Resolve an agent's concrete gateway chain-id for an optional phase.
    /// Order: per-phase override → explicit `chain` → `(area,kind)` binding →
    /// loud `UnknownChainRef`. A phase key the agent does not define is NOT an
    /// error — it falls through.
    /// Per-phase `chains` are overrides *layered on* the base route (the explicit
    /// `chain` or the `(area,kind)` binding), so [`validate`](Self::validate)
    /// requires a base route even when per-phase overrides are present.
    pub fn resolve_chain<'a>(
        &'a self,
        agent: &'a AgentDefinition,
        phase: Option<&str>,
    ) -> Result<&'a str, OrchestratorError> {
        if let Some(p) = phase
            && let Some(c) = agent.chains.get(p)
        {
            return Ok(c);
        }
        if let Some(c) = agent.chain.as_deref() {
            return Ok(c);
        }
        if let Some(c) = self.chain_binding(&agent.area, &agent.kind) {
            return Ok(c);
        }
        Err(OrchestratorError::UnknownChainRef {
            agent: agent.name.clone(),
        })
    }

    /// Assemble + validate a `Registry` from already-parsed [`RegistryConfig`].
    /// Rejects a duplicate agent/skill/tool `name` loudly — `with_*` alone would
    /// silently last-wins, and `validate` can't see dupes once the HashMap has
    /// collapsed them — then runs the dangling-ref [`validate`](Self::validate).
    /// The single, format-agnostic assembly point every `ConfigSource` reuses.
    pub fn from_config(cfg: RegistryConfig) -> Result<Registry, OrchestratorError> {
        let mut reg = Registry::default();
        for a in cfg.agents {
            if reg.agent(&a.name).is_some() {
                return Err(OrchestratorError::RegistryLoad(format!(
                    "duplicate agent: {}",
                    a.name
                )));
            }
            reg = reg.with_agent(a);
        }
        for s in cfg.skills {
            if reg.skill(&s.name).is_some() {
                return Err(OrchestratorError::RegistryLoad(format!(
                    "duplicate skill: {}",
                    s.name
                )));
            }
            reg = reg.with_skill(s);
        }
        for t in cfg.tools {
            if reg.tool(&t.name).is_some() {
                return Err(OrchestratorError::RegistryLoad(format!(
                    "duplicate tool: {}",
                    t.name
                )));
            }
            reg = reg.with_tool(t);
        }
        for b in cfg.chain_bindings {
            if reg.chain_binding(&b.area, &b.kind).is_some() {
                return Err(OrchestratorError::RegistryLoad(format!(
                    "duplicate chain binding: {}/{}",
                    b.area, b.kind
                )));
            }
            reg = reg.with_chain_binding(b);
        }
        reg.validate()?;
        Ok(reg)
    }

    /// Fail loud at config-LOAD time on two classes of bad config.
    ///
    /// **Structural unresolvability** — an agent references a skill or tool the
    /// registry doesn't hold, or (model-backed only) has no routable chain.
    ///
    /// **Human-backing coherence (SP-6 s3)** — a `backed_by: Human` agent may not
    /// declare tools or grants (it answers once; the ReAct loop that would use them
    /// never runs), must have a non-empty `system_prompt` (the prompt IS the question
    /// put to the person), and its timeout must be positive and no longer than
    /// `MAX_AWAIT_SIGNAL_TIMEOUT`. These are semantic, not resolvability: they reject
    /// a config that states something untrue about the agent rather than one that
    /// cannot be wired up.
    ///
    /// **The deliberate skip, which is the load-bearing behaviour here:** the
    /// chain-resolvability rule does NOT apply to a human-backed agent. It resolves no
    /// chain by construction, and this runs independently of the executor's runtime
    /// short-circuit, so an unconditional rule would reject essentially every
    /// human-backed agent before any node ever ran.
    ///
    /// Grants are otherwise NOT checked — a grant narrower than a tool's declared
    /// permission surface is legal and is enforced per-call at runtime (ceiling model,
    /// SP-4 s1). The human-backing rule above rejects grants only because a
    /// human-backed agent can have no tool for them to apply to.
    pub fn validate(&self) -> Result<(), OrchestratorError> {
        for agent in self.agents.values() {
            // SP-REG-3: the marker only designates among `PLANNER_AREA` agents —
            // `Executor::planner_candidates` filters on the area BEFORE it reads the
            // marker — so marking an agent outside that area designates nothing and
            // leaves selection on the name-order accident this slice removes. Same
            // class as the human-backing rules below: a config that states something
            // untrue about the agent, silently.
            if agent.default_planner && agent.area != crate::planner::PLANNER_AREA {
                return Err(OrchestratorError::RegistryLoad(format!(
                    "agent {:?} is marked default_planner but its area is {:?}, not {:?}; \
                     only a planner-area agent is ever a candidate, so the marker \
                     designates nothing here",
                    agent.name,
                    agent.area,
                    crate::planner::PLANNER_AREA
                )));
            }
            for skill in &agent.skills {
                if !self.skills.contains_key(skill) {
                    return Err(OrchestratorError::UnknownSkillRef {
                        agent: agent.name.clone(),
                        skill: skill.clone(),
                    });
                }
            }
            for tool in &agent.tools {
                if !self.tools.contains_key(tool) {
                    return Err(OrchestratorError::UnknownToolRef {
                        agent: agent.name.clone(),
                        tool: tool.clone(),
                    });
                }
            }
            // AG-15: the tool policy must say something TRUE about a tool the agent can
            // call. A ceiling or a confirmation on an unlisted tool is inert — the s1 gate
            // refuses every call of it first — so an author reading the config would
            // believe a guard exists that never fires. (A human-backed agent lists no
            // tools at all, so this also rejects a policy on one.)
            validate_tool_policy(agent)?;
            // AG-8 #154: a floor must say something (`Some(0)` means nothing) and
            // must be satisfiable by a model call — a human-backed agent never
            // calls a provider, so a floor on one is inert. Same rule, same
            // reason as the human chain rule below: the binding named here is
            // never resolved, and nothing else would say so.
            if let Some(floor) = agent.min_output_tokens {
                if floor == 0 {
                    return Err(OrchestratorError::RegistryLoad(format!(
                        "agent {:?} sets min_output_tokens to 0; a floor must be \
                         positive — \"at least 0\" permits everything and reads \
                         as a floor that does not exist",
                        agent.name
                    )));
                }
                if matches!(agent.backed_by, AgentBacking::Human { .. }) {
                    return Err(OrchestratorError::RegistryLoad(format!(
                        "agent {:?} is human-backed and may not set \
                         min_output_tokens; a human-backed agent never calls a \
                         provider, so the floor is never applied and the chain \
                         is never resolved",
                        agent.name
                    )));
                }
            }
            // A bool, not a binding: the chain rule below needs only "is this human?",
            // and its condition reads better negated than as a match arm. The rules
            // that follow bind the timeout instead (see below).
            let human = matches!(agent.backed_by, AgentBacking::Human { .. });

            // SP-6 s3: a human-backed role resolves NO chain by construction, so the
            // chain-resolvability rule must not apply to it. This check runs at config
            // LOAD time, independent of `drive_agent`'s runtime short-circuit, so leaving
            // it unconditional would reject essentially every human-backed agent before
            // any node ever executed. Forcing an author to supply a dummy binding that is
            // never used would be a lie in the config.
            if !human
                && agent.chain.is_none()
                && self.chain_binding(&agent.area, &agent.kind).is_none()
            {
                return Err(OrchestratorError::UnknownChainRef {
                    agent: agent.name.clone(),
                });
            }

            // Binds `timeout` in the same step that selects the human arm. This used to
            // be `if human { … if let AgentBacking::Human { timeout: Some(t) } = … }`,
            // an inner match that could never fail — two matches on one value, where
            // the second only looked conditional.
            if let AgentBacking::Human { timeout } = &agent.backed_by {
                // The counterpart to the SKIP above, and the reason the skip is safe to
                // state so broadly. Having exempted a human agent from HAVING to resolve a
                // chain, this rejects one that declares a chain anyway: `drive_agent`
                // short-circuits into `run_human_agent` before `resolve_chain` is ever
                // reached, so the binding named here is not merely unused — it is never
                // resolved, may not exist, and nothing would ever say so.
                //
                // Same rule, same reason, as the tools and grants rules below, and the exact
                // shape `parse_backing` is already loud about in the mirror direction ("a
                // model-backed agent's timeout is inert"). Silence here was the odd one out.
                //
                // `chains` is checked with `chain`: the per-phase map is the identical
                // declaration keyed by phase, and catching only the singular form would move
                // the footgun one line down the md.
                if agent.chain.is_some() || !agent.chains.is_empty() {
                    return Err(OrchestratorError::RegistryLoad(format!(
                        "agent {:?} is human-backed and may not declare a chain; a \
                         human-backed agent is answered by a person and never calls a \
                         provider, so the chain is never resolved and the binding named \
                         here is not checked to exist",
                        agent.name
                    )));
                }
                // The ReAct loop that would use these never runs, so a tool here is
                // never reachable — the confused-deputy shape SP-4 s1 argues against.
                // Reject the config rather than silently ignore the declaration.
                if !agent.tools.is_empty() {
                    return Err(OrchestratorError::RegistryLoad(format!(
                        "agent {:?} is human-backed and may not declare tools ({:?}); a \
                         human-backed agent answers once and never runs the tool loop",
                        agent.name, agent.tools
                    )));
                }
                // Grants are checked SEPARATELY from tools, not folded into the check
                // above: `grants.json` is its own authoring surface (an operator can add
                // a grant without ever touching the agent's `tools:` line), so a
                // tools-only check would accept "this human may read files" and silently
                // ignore it — exactly what the rule above refuses to do. There is no
                // privilege hole either way (SP-4 s1 authorizes on `tool ∈ agent.tools`
                // AND the grant, so a grant alone can never widen anything); this rejects
                // the config because it states something untrue about the agent.
                if !agent.grants.is_empty() {
                    let mut named: Vec<&str> = agent.grants.keys().map(String::as_str).collect();
                    named.sort_unstable(); // HashMap order varies; the message must not.
                    return Err(OrchestratorError::RegistryLoad(format!(
                        "agent {:?} is human-backed and may not declare tool grants ({}); a \
                         human-backed agent answers once and never runs the tool loop, so a \
                         grant here grants nothing",
                        agent.name,
                        named.join(", ")
                    )));
                }
                // The prompt IS the question put to the human.
                if agent.system_prompt.trim().is_empty() {
                    return Err(OrchestratorError::RegistryLoad(format!(
                        "agent {:?} is human-backed and has an empty system_prompt; the \
                         prompt is the question, so an empty one asks the human nothing",
                        agent.name
                    )));
                }
                // `MAX_AWAIT_SIGNAL_TIMEOUT` bounds the sibling waiting kinds in
                // `Graph::validate_dag`, which is pure over the graph and never sees the
                // registry — so the same bound is applied here. Without it the overflow is
                // caught only at runtime by `wait_or_expire`'s `checked_add_signed` (which
                // fails the node rather than panicking, so it degrades safely), but both
                // sibling slices treated the up-front bound as worth naming.
                if let Some(t) = timeout {
                    if *t <= chrono::Duration::zero() {
                        return Err(OrchestratorError::RegistryLoad(format!(
                            "agent {:?} has a non-positive timeout ({t}); use `None` to \
                             wait indefinitely",
                            agent.name
                        )));
                    }
                    if *t > crate::graph::MAX_AWAIT_SIGNAL_TIMEOUT {
                        return Err(OrchestratorError::RegistryLoad(format!(
                            "agent {:?} has a timeout ({t}) that is too long; the maximum \
                             is {}; use `None` to wait indefinitely",
                            agent.name,
                            crate::graph::MAX_AWAIT_SIGNAL_TIMEOUT
                        )));
                    }
                }
            }
        }

        // SP-REG-3: at most one agent may be THE default planner.
        //
        // This is a CROSS-agent rule, which is why it sits in `validate` rather than in
        // `from_config` beside the duplicate-name checks. Those have to be there: two
        // agents with the same name collapse to one `HashMap` key under `with_agent`,
        // so `validate` cannot see them. Two DIFFERENT agents both marked are two
        // distinct keys and are plainly visible here — and putting the rule here also
        // covers the `Registry::default().with_agent(…)` builder path, which bypasses
        // `from_config` entirely. `from_config` ends in `validate`, so config load still
        // refuses it exactly as it refuses a duplicate name.
        //
        // Silently keeping one would be the worst outcome available: the survivor is
        // picked by the alphabetical accident this slice exists to remove, while the
        // config asserts that two different agents are the designated planner.
        let mut marked: Vec<&str> = self
            .agents
            .values()
            .filter(|a| a.default_planner)
            .map(|a| a.name.as_str())
            .collect();
        if marked.len() > 1 {
            marked.sort_unstable(); // HashMap order varies; the message must not.
            return Err(OrchestratorError::RegistryLoad(format!(
                "agents {} are all marked default_planner; at most one agent may be the \
                 default planner, or the designation is decided by name order anyway",
                marked.join(", ")
            )));
        }

        self.validate_escalations()?;

        Ok(())
    }

    /// AG-15: every `escalate_to` must describe an escalation that can actually happen.
    ///
    /// A cross-agent rule, so — like the default-planner rule above — it runs here rather
    /// than in `from_config`, which keeps the `with_agent` builder path covered too. Walked
    /// in NAME order, not `HashMap` order, so the error a broken config produces (and in
    /// particular the cycle path it prints) is the same on every load.
    fn validate_escalations(&self) -> Result<(), OrchestratorError> {
        let mut names: Vec<&String> = self.agents.keys().collect();
        names.sort_unstable();
        for name in names {
            let agent = &self.agents[name];
            let Some(target) = &agent.escalate_to else {
                continue;
            };
            // Escalation is the answer to a human SLA running out. A model-backed agent has
            // no SLA, and a human one without a timeout waits forever — either way the
            // declaration can never fire.
            match &agent.backed_by {
                AgentBacking::Model => {
                    return Err(OrchestratorError::RegistryLoad(format!(
                        "agent {name:?} declares escalate_to {target:?} but is model-backed; \
                         escalation hands an unanswered human question on, so only a \
                         human-backed agent can escalate"
                    )));
                }
                AgentBacking::Human { timeout: None } => {
                    return Err(OrchestratorError::RegistryLoad(format!(
                        "agent {name:?} declares escalate_to {target:?} but has no timeout; \
                         its SLA never expires, so it never escalates — set `timeout:` or \
                         drop `escalate_to:`"
                    )));
                }
                AgentBacking::Human { timeout: Some(_) } => {}
            }
            if target == name {
                return Err(OrchestratorError::RegistryLoad(format!(
                    "agent {name:?} escalates to itself; an escalation must hand the \
                     question to a different agent"
                )));
            }
            let Some(next) = self.agents.get(target) else {
                return Err(OrchestratorError::RegistryLoad(format!(
                    "agent {name:?} escalates to {target:?}, which does not exist"
                )));
            };
            if !matches!(next.backed_by, AgentBacking::Human { .. }) {
                return Err(OrchestratorError::RegistryLoad(format!(
                    "agent {name:?} escalates to {target:?}, which is not human-backed; the \
                     escalated question is the journaled human question, put to a person"
                )));
            }
            // Follow the chain from here. Each hop is to an existing agent (checked as each
            // agent's own turn comes round, or reported below as the dangling name), so a
            // walk longer than the agent count must have revisited one.
            let mut path = vec![name.as_str()];
            let mut cur = target.as_str();
            loop {
                if path.contains(&cur) {
                    path.push(cur);
                    return Err(OrchestratorError::RegistryLoad(format!(
                        "escalation cycle: {}; each expiry would hand the question round \
                         forever, so the chain must end at an agent with no escalate_to",
                        path.join(" -> ")
                    )));
                }
                path.push(cur);
                match self.agents.get(cur).and_then(|a| a.escalate_to.as_deref()) {
                    Some(n) => cur = n,
                    None => break,
                }
            }
        }
        Ok(())
    }
}

/// AG-15: the per-agent half of the tool-policy rules (see [`AgentDefinition::tool_limits`],
/// [`AgentDefinition::confirm_tools`] and [`AgentDefinition::confirm_timeout`]). Keys are
/// checked in sorted order so a config with several mistakes reports the same one each load.
fn validate_tool_policy(agent: &AgentDefinition) -> Result<(), OrchestratorError> {
    let listed = |tool: &str| agent.tools.iter().any(|t| t == tool);
    let mut limited: Vec<(&String, &u32)> = agent.tool_limits.iter().collect();
    limited.sort_unstable();
    for (tool, ceiling) in limited {
        if !listed(tool) {
            return Err(OrchestratorError::RegistryLoad(format!(
                "agent {:?} sets tool_limits for {tool:?}, which it does not list in its \
                 tools; the agent can never call it, so the ceiling would never apply",
                agent.name
            )));
        }
        if *ceiling == 0 {
            return Err(OrchestratorError::RegistryLoad(format!(
                "agent {:?} sets a tool_limits ceiling of 0 for {tool:?}; a ceiling must be \
                 at least 1 — to forbid the tool, remove it from the agent's tools",
                agent.name
            )));
        }
    }
    for tool in &agent.confirm_tools {
        if !listed(tool) {
            return Err(OrchestratorError::RegistryLoad(format!(
                "agent {:?} lists {tool:?} in confirm_tools, but it does not list that tool \
                 in its tools; the agent can never call it, so nothing would be confirmed",
                agent.name
            )));
        }
    }
    if let Some(t) = agent.confirm_timeout {
        if agent.confirm_tools.is_empty() {
            return Err(OrchestratorError::RegistryLoad(format!(
                "agent {:?} sets confirm_timeout but confirms no tool; the timeout is inert \
                 without confirm_tools",
                agent.name
            )));
        }
        if t <= chrono::Duration::zero() {
            return Err(OrchestratorError::RegistryLoad(format!(
                "agent {:?} has a non-positive confirm_timeout ({t}); omit it to wait \
                 indefinitely",
                agent.name
            )));
        }
        if t > crate::graph::MAX_AWAIT_SIGNAL_TIMEOUT {
            return Err(OrchestratorError::RegistryLoad(format!(
                "agent {:?} has a confirm_timeout ({t}) that is too long; the maximum is {}; \
                 omit it to wait indefinitely",
                agent.name,
                crate::graph::MAX_AWAIT_SIGNAL_TIMEOUT
            )));
        }
    }
    Ok(())
}

/// A cheaply-clonable handle to a live, swappable [`Registry`] + a monotonic
/// config generation. Clones share one `Arc<RwLock<…>>`, so an operator's clone
/// and the executor's clone observe the same swaps (SP-2 hot-reload).
#[derive(Clone)]
pub struct RegistryHandle {
    inner: Arc<RwLock<(Arc<Registry>, u64)>>,
}

impl RegistryHandle {
    /// A handle over `registry` at generation 0.
    pub fn new(registry: Registry) -> Self {
        Self {
            inner: Arc::new(RwLock::new((Arc::new(registry), 0))),
        }
    }

    /// The current registry (clones the `Arc`).
    pub fn current(&self) -> Arc<Registry> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .clone()
    }

    /// The current config generation.
    pub fn generation(&self) -> u64 {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).1
    }

    /// The atomic `(registry, generation)` pair — read together so a run pins a
    /// consistent snapshot.
    pub fn snapshot(&self) -> (Arc<Registry>, u64) {
        let g = self.inner.read().unwrap_or_else(|e| e.into_inner());
        (g.0.clone(), g.1)
    }

    /// Reload from `source`, atomically swapping in the new registry and setting
    /// the generation (returns the new generation). Validated + last-good: the
    /// load + `Registry::from_config` (which validates) run BEFORE the swap, so a
    /// failed load/validate returns `Err` with the old registry still live. The
    /// `.await` is OUTSIDE the lock. Config and generation are read as ONE atomic
    /// pair via `ConfigSource::load_versioned` — never as two separate reads —
    /// so a concurrent writer can never hand back a torn (stale config, fresh
    /// generation) snapshot. A versioned source (`Some(v)`) pins its durable
    /// generation; an unversioned source (`None` — filesystem/in-memory) keeps
    /// bumping the local monotonic counter.
    pub async fn reload(&self, source: &dyn ConfigSource) -> Result<u64, OrchestratorError> {
        let (cfg, ver) = source.load_versioned().await?;
        let next = Registry::from_config(cfg)?;
        let mut w = self.inner.write().unwrap_or_else(|e| e.into_inner());
        w.0 = Arc::new(next);
        // A versioned source pins its durable generation; an unversioned one increments locally.
        w.1 = match ver {
            Some(v) => v,
            None => w.1 + 1,
        };
        Ok(w.1)
    }

    /// Boot a handle at a source's durable generation. A versioned source pins its
    /// version; an unversioned source (filesystem/in-memory) boots at 0 — identical
    /// to [`new`](Self::new). Config and generation are read as ONE atomic pair via
    /// `ConfigSource::load_versioned` (see [`reload`](Self::reload) for why). The
    /// `load_versioned`/`from_config` run before the handle exists, so a failed
    /// load/validate returns `Err` (no half-built handle).
    pub async fn from_source(source: &dyn ConfigSource) -> Result<Self, OrchestratorError> {
        let (cfg, ver) = source.load_versioned().await?;
        let ver = ver.unwrap_or(0);
        let registry = Registry::from_config(cfg)?;
        Ok(Self {
            inner: Arc::new(RwLock::new((Arc::new(registry), ver))),
        })
    }
}

/// A parsed frontmatter value: a scalar or an inline `[a, b]` list.
enum FmValue {
    Scalar(String),
    List(Vec<String>),
}

/// Split `---\n<frontmatter>\n---\n<body>` into (frontmatter, body).
///
/// Zero-field frontmatter (`---\n---\n<body>`) is valid: `rest` then starts
/// with the closing delimiter itself, rather than containing `"\n---"`, so
/// that case is checked separately before falling back to `find`.
fn split_frontmatter(input: &str) -> Result<(&str, &str), OrchestratorError> {
    let rest = input
        .strip_prefix("---\n")
        .ok_or_else(|| OrchestratorError::FrontmatterParse("missing opening '---'".into()))?;
    if let Some(body) = rest.strip_prefix("---") {
        return Ok(("", body.trim_start_matches('\n')));
    }
    let end = rest
        .find("\n---")
        .ok_or_else(|| OrchestratorError::FrontmatterParse("missing closing '---'".into()))?;
    let body = rest[end + "\n---".len()..].trim_start_matches('\n');
    Ok((&rest[..end], body))
}

/// Parse `key: scalar` and `key: [a, b]` lines into a map (the controlled subset;
/// not general YAML — no nesting, quotes, or block scalars).
fn parse_fields(fm: &str) -> Result<HashMap<String, FmValue>, OrchestratorError> {
    let mut map = HashMap::new();
    for line in fm.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let (key, val) = line.split_once(':').ok_or_else(|| {
            OrchestratorError::FrontmatterParse(format!("line missing ':': {line}"))
        })?;
        let val = val.trim();
        let value = match val.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
            Some(inner) => FmValue::List(
                inner
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect(),
            ),
            None => FmValue::Scalar(val.to_string()),
        };
        map.insert(key.trim().to_string(), value);
    }
    Ok(map)
}

fn required_scalar(map: &HashMap<String, FmValue>, key: &str) -> Result<String, OrchestratorError> {
    match map.get(key) {
        Some(FmValue::Scalar(s)) if !s.is_empty() => Ok(s.clone()),
        _ => Err(OrchestratorError::FrontmatterParse(format!(
            "missing required key: {key}"
        ))),
    }
}

fn optional_list(map: &HashMap<String, FmValue>, key: &str) -> Vec<String> {
    match map.get(key) {
        Some(FmValue::List(v)) => v.clone(),
        _ => Vec::new(),
    }
}

fn optional_scalar(map: &HashMap<String, FmValue>, key: &str) -> Option<String> {
    match map.get(key) {
        Some(FmValue::Scalar(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

/// Parse an inline `[k=v, k=v]` list into a map (the flat controlled subset —
/// no nesting). A member without '=', or with an empty key/value, is loud.
fn optional_pairs(
    map: &HashMap<String, FmValue>,
    key: &str,
) -> Result<HashMap<String, String>, OrchestratorError> {
    let mut out = HashMap::new();
    if let Some(FmValue::List(items)) = map.get(key) {
        for item in items {
            let (k, v) = item.split_once('=').ok_or_else(|| {
                OrchestratorError::FrontmatterParse(format!("{key} entry missing '=': {item}"))
            })?;
            let (k, v) = (k.trim(), v.trim());
            if k.is_empty() || v.is_empty() {
                return Err(OrchestratorError::FrontmatterParse(format!(
                    "{key} entry has empty key/value: {item}"
                )));
            }
            out.insert(k.to_string(), v.to_string());
        }
    }
    Ok(out)
}

/// Parse `<positive integer><unit>` (`30s`, `90m`, `48h`, `7d`) — the frontmatter
/// spelling of a human-backed agent's SLA.
///
/// Deliberately narrow. A bare number is ambiguous (48 what?) and an unknown unit is
/// a typo, so both are loud rather than guessed; a compound (`1h30m`) and a fraction
/// (`1.5h`) are rejected too, because accepting them invites a whole duration grammar
/// into a loader whose entire premise is a *controlled* subset.
///
/// Purely SYNTACTIC: it does not judge whether the duration is sane. The semantic
/// bounds — positive, and no longer than `MAX_AWAIT_SIGNAL_TIMEOUT` — belong to
/// [`Registry::validate`], which is the one place they can also catch a definition
/// that arrived as a jsonb row from Postgres rather than from an md file. Duplicating
/// them here would let the two copies drift.
///
/// **"Loud" has to mean `Err` on EVERY input, including the ones that never reach this
/// function's own checks.** Two classes used to panic instead, and both are reachable from
/// an operator's `agents/*.md` through `FilesystemConfigSource::load` — i.e. from
/// `torii config diff` / `torii config push`, where a panic aborts the CLI with a raw
/// backtrace (exit 101) rather than the guided message below:
///
/// - The unit was split off with `text.split_at(text.len() - 1)`, a BYTE index.
///   `str::split_at` requires a char boundary, so `timeout: 48ℏ` panicked inside
///   `core::str` before the digit check ran. Split on CHARACTERS instead — `char_indices`
///   gives the byte offset of the last char, which is a boundary by construction.
/// - `chrono::Duration::{seconds,minutes,hours,days}` PANIC past `TimeDelta`'s range, and
///   the digit check does not bound magnitude: `999999999999999d` is ASCII, parses as an
///   `i64`, and then blew up in `chrono`. The `try_*` constructors return `None` there, so
///   the overflow becomes the same loud error as a typo. `validate`'s century bound cannot
///   substitute — it runs long after this function has already unwound — and a `u64`/`u128`
///   digit type would not help either, since the panic is about the SCALED total.
///
/// Guarded by `agent_from_frontmatter_rejects_an_unparsable_timeout`, whose table carries
/// a case for each class.
fn parse_fm_duration(text: &str) -> Result<chrono::Duration, OrchestratorError> {
    let loud = || {
        OrchestratorError::FrontmatterParse(format!(
            "timeout {text:?} is not a duration; use <number><unit> with unit s|m|h|d, \
             e.g. `timeout: 48h`, or omit the key to wait indefinitely"
        ))
    };
    // The byte offset of the LAST character, which `char_indices` guarantees is a char
    // boundary — so neither of these two slices can panic, whatever the input's encoding.
    let Some((split, _)) = text.char_indices().next_back() else {
        return Err(loud());
    };
    let (digits, unit) = (&text[..split], &text[split..]);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(loud());
    }
    let n: i64 = digits.parse().map_err(|_| loud())?;
    // `try_*`, never the infallible constructors: an in-range `i64` count of days is still
    // an out-of-range `TimeDelta`, and the infallible form's answer to that is a panic.
    match unit {
        "s" => chrono::Duration::try_seconds(n),
        "m" => chrono::Duration::try_minutes(n),
        "h" => chrono::Duration::try_hours(n),
        "d" => chrono::Duration::try_days(n),
        _ => None,
    }
    .ok_or_else(loud)
}

/// Parse the `backed_by` + `timeout` pair (SP-6 s3).
///
/// Absent `backed_by` ⇒ `Model`, so every agent md written before s3 parses
/// byte-identically. An unrecognised value is LOUD rather than defaulting to `Model`:
/// silently reading `backed_by: huamn` as a model would produce a config that looks
/// like a person is in the loop while the run quietly spends tokens on a model — the
/// same failure shape `SkillDef`'s scalar-`activate_on` rejection guards against.
///
/// A `timeout` without `backed_by: human` is loud for the same reason: it is inert on
/// a model agent, and accepting it would let an author believe they had set an SLA.
fn parse_backing(map: &HashMap<String, FmValue>) -> Result<AgentBacking, OrchestratorError> {
    // `optional_scalar` maps an empty or list-valued key to `None`, which here would
    // silently drop `timeout: []` or `timeout:` on the floor — an SLA the author
    // believes they set. Match the raw entry so every present-but-unusable spelling
    // is loud instead.
    let timeout = match map.get("timeout") {
        None => None,
        Some(FmValue::Scalar(t)) if !t.is_empty() => Some(parse_fm_duration(t)?),
        Some(_) => {
            return Err(OrchestratorError::FrontmatterParse(
                "timeout must be a scalar <number><unit>, e.g. `timeout: 48h`; omit the \
                 key to wait indefinitely"
                    .into(),
            ));
        }
    };
    match map.get("backed_by") {
        None => match timeout {
            None => Ok(AgentBacking::Model),
            Some(_) => Err(OrchestratorError::FrontmatterParse(
                "timeout is only meaningful with `backed_by: human`; a model-backed \
                 agent has no SLA to wait on"
                    .into(),
            )),
        },
        Some(FmValue::Scalar(v)) if v == "model" => match timeout {
            None => Ok(AgentBacking::Model),
            Some(_) => Err(OrchestratorError::FrontmatterParse(
                "timeout is only meaningful with `backed_by: human`; a model-backed \
                 agent has no SLA to wait on"
                    .into(),
            )),
        },
        Some(FmValue::Scalar(v)) if v == "human" => Ok(AgentBacking::Human { timeout }),
        Some(FmValue::Scalar(v)) => Err(OrchestratorError::FrontmatterParse(format!(
            "backed_by must be `model` or `human`, got {v:?}"
        ))),
        Some(FmValue::List(_)) => Err(OrchestratorError::FrontmatterParse(
            "backed_by must be a scalar `model` or `human`, not a list".into(),
        )),
    }
}

/// Parse the `default_planner` marker (SP-REG-3): which `area: planning` agent
/// `PlannerRef::Select` prefers over the name sort.
///
/// Absent ⇒ `false`, so every agent md written before this slice parses
/// byte-identically and zero marked agents keeps today's alphabetical behaviour.
/// Absent is the ONLY silent path: a present-but-unrecognised value is loud, exactly
/// as `parse_backing` is loud about `backed_by: huamn`. Reading `default_planner: yes`
/// as unmarked would leave a config that looks like it designates a planner while
/// selection quietly falls back to the alphabetical accident this slice exists to
/// remove — and nothing would ever say so, because the wrong planner still plans.
///
/// `FmValue` has no `Bool` variant and there is no `optional_bool` helper, so this is
/// a new path rather than a reused one. It matches the RAW map entry for the same
/// reason `parse_backing` does: `optional_scalar` maps BOTH `default_planner:` and
/// `default_planner: [true]` to `None`, which would silently drop a marker the author
/// believes they set. A list gets its own arm so the two spellings are not blurred by
/// one catch-all.
fn parse_default_planner(map: &HashMap<String, FmValue>) -> Result<bool, OrchestratorError> {
    match map.get("default_planner") {
        None => Ok(false),
        Some(FmValue::Scalar(v)) if v == "true" => Ok(true),
        Some(FmValue::Scalar(v)) if v == "false" => Ok(false),
        Some(FmValue::Scalar(v)) => Err(OrchestratorError::FrontmatterParse(format!(
            "default_planner must be `true` or `false`, got {v:?}; omit the key to \
             leave the agent unmarked"
        ))),
        Some(FmValue::List(_)) => Err(OrchestratorError::FrontmatterParse(
            "default_planner must be a scalar `true` or `false`, not a list".into(),
        )),
    }
}

/// AG-15: a list-valued key where absent is the ONLY silent path. `optional_list` maps a
/// scalar to an empty list, which for `confirm_tools: deploy` would silently drop the very
/// confirmation the author meant to require — the `activate_on` footgun.
fn strict_list(
    map: &HashMap<String, FmValue>,
    key: &str,
) -> Result<Vec<String>, OrchestratorError> {
    match map.get(key) {
        None => Ok(Vec::new()),
        Some(FmValue::List(v)) => Ok(v.clone()),
        Some(FmValue::Scalar(_)) => Err(OrchestratorError::FrontmatterParse(format!(
            "{key} must be a list, e.g. `{key}: [deploy]`; omit the key to leave it unset"
        ))),
    }
}

/// AG-15: a scalar-valued key where absent is the ONLY silent path. `optional_scalar` maps
/// both `escalate_to:` and `escalate_to: [a]` to `None`, which would drop an escalation the
/// author believes they configured.
fn strict_scalar(
    map: &HashMap<String, FmValue>,
    key: &str,
) -> Result<Option<String>, OrchestratorError> {
    match map.get(key) {
        None => Ok(None),
        Some(FmValue::Scalar(s)) if !s.is_empty() => Ok(Some(s.clone())),
        Some(_) => Err(OrchestratorError::FrontmatterParse(format!(
            "{key} must be a single non-empty name; omit the key to leave it unset"
        ))),
    }
}

/// AG-15: `tool_limits: [shell=3, deploy=1]` → per-tool call ceilings. Every malformed
/// spelling is loud — a scalar, an entry without `=`, a ceiling that is not a non-negative
/// integer. Whether a ceiling is POSITIVE and names a listed tool is semantic and belongs to
/// [`Registry::validate`], which also sees a definition that arrived as a jsonb row.
fn parse_tool_limits(
    map: &HashMap<String, FmValue>,
) -> Result<HashMap<String, u32>, OrchestratorError> {
    if let Some(FmValue::Scalar(_)) = map.get("tool_limits") {
        return Err(OrchestratorError::FrontmatterParse(
            "tool_limits must be a list, e.g. `tool_limits: [shell=3]`".into(),
        ));
    }
    optional_pairs(map, "tool_limits")?
        .into_iter()
        .map(|(tool, n)| match n.parse::<u32>() {
            Ok(n) => Ok((tool, n)),
            Err(_) => Err(OrchestratorError::FrontmatterParse(format!(
                "tool_limits entry {tool}={n:?} is not a whole number of calls"
            ))),
        })
        .collect()
}

/// AG-15: `confirm_timeout: 2h`, in the same `<number><unit>` grammar as `timeout`.
fn parse_confirm_timeout(
    map: &HashMap<String, FmValue>,
) -> Result<Option<chrono::Duration>, OrchestratorError> {
    match map.get("confirm_timeout") {
        None => Ok(None),
        Some(FmValue::Scalar(t)) if !t.is_empty() => parse_fm_duration(t).map(Some),
        Some(_) => Err(OrchestratorError::FrontmatterParse(
            "confirm_timeout must be a scalar <number><unit>, e.g. `confirm_timeout: 2h`; \
             omit the key to wait indefinitely"
                .into(),
        )),
    }
}

/// AG-8 #154: `min_output_tokens: 600`, a scalar whole number. `0` is a parse
/// error here, not a validate-time one: a zero floor says nothing the author
/// did not mean to say, and the loader is the only place the spelling can be
/// called out by name. Positivity for a definition that arrived as a jsonb row
/// (never through this loader) is [`Registry::validate`]'s rule, so the two
/// rules agree on the outcome and the loader just fails earlier.
fn parse_min_output_tokens(
    map: &HashMap<String, FmValue>,
) -> Result<Option<u32>, OrchestratorError> {
    match map.get("min_output_tokens") {
        None => Ok(None),
        Some(FmValue::Scalar(t)) if !t.is_empty() => match t.parse::<u32>() {
            Ok(n) if n > 0 => Ok(Some(n)),
            _ => Err(OrchestratorError::FrontmatterParse(format!(
                "min_output_tokens must be a positive whole number, e.g. `min_output_tokens: 600`; got {t:?}"
            ))),
        },
        Some(_) => Err(OrchestratorError::FrontmatterParse(
            "min_output_tokens must be a scalar whole number, e.g. `min_output_tokens: 600`; \
             omit the key for no floor"
                .into(),
        )),
    }
}

impl AgentDefinition {
    /// Parse an agent from the md+frontmatter subset.
    ///
    /// This loader is the only producer of an `incoming` config for `torii config
    /// push`, and push is replace-all — so `backed_by`/`timeout` have to be
    /// expressible HERE or a human-backed agent could not be authored at all, and a
    /// human-backed row already in Postgres would be silently rewritten to `Model` by
    /// the next push (the diff is over `AgentDefinition`, so the operator would see
    /// only `changed: agent <name>`).
    pub fn from_frontmatter(input: &str) -> Result<Self, OrchestratorError> {
        let (fm, body) = split_frontmatter(input)?;
        let f = parse_fields(fm)?;
        Ok(AgentDefinition {
            name: required_scalar(&f, "name")?,
            area: required_scalar(&f, "area")?,
            kind: required_scalar(&f, "kind")?,
            chain: optional_scalar(&f, "chain"),
            chains: optional_pairs(&f, "chains")?,
            grants: HashMap::new(),
            tools: optional_list(&f, "tools"),
            skills: optional_list(&f, "skills"),
            system_prompt: body.to_string(),
            backed_by: parse_backing(&f)?,
            default_planner: parse_default_planner(&f)?,
            tool_limits: parse_tool_limits(&f)?,
            confirm_tools: strict_list(&f, "confirm_tools")?,
            confirm_timeout: parse_confirm_timeout(&f)?,
            escalate_to: strict_scalar(&f, "escalate_to")?,
            min_output_tokens: parse_min_output_tokens(&f)?,
        })
    }
}

/// Parse an `activate_semantic` scalar into a threshold (gh#238): a finite
/// number in `[0.0, 1.0]`. Anything else — a list, prose, NaN/infinity
/// (which `f32::from_str` happily accepts), or an out-of-range value — is a
/// loud parse error naming the key, never a silently-wrong gate.
fn parse_semantic_threshold(v: &FmValue) -> Result<f32, OrchestratorError> {
    let err = |got: &str| {
        OrchestratorError::FrontmatterParse(format!(
            "activate_semantic must be a number in [0.0, 1.0], got {got:?}"
        ))
    };
    match v {
        FmValue::Scalar(s) => {
            let t: f32 = s.trim().parse().map_err(|_| err(s))?;
            if !t.is_finite() || !(0.0..=1.0).contains(&t) {
                return Err(err(s));
            }
            Ok(t)
        }
        FmValue::List(_) => Err(err("a list")),
    }
}

impl SkillDef {
    /// Parse a skill from the md+frontmatter subset.
    pub fn from_frontmatter(input: &str) -> Result<Self, OrchestratorError> {
        let (fm, body) = split_frontmatter(input)?;
        let f = parse_fields(fm)?;
        let description = match f.get("description") {
            Some(FmValue::Scalar(s)) => Some(s.clone()),
            _ => None,
        };
        // gh#238: `activate_semantic: 0.7` selects semantic activation. The
        // two activation keys are mutually exclusive — a silent precedence
        // would defeat whichever gate the author meant.
        if f.contains_key("activate_on") && f.contains_key("activate_semantic") {
            return Err(OrchestratorError::FrontmatterParse(
                "activate_on and activate_semantic are mutually exclusive; set only one".into(),
            ));
        }
        let activation = if let Some(v) = f.get("activate_semantic") {
            Activation::OnSemantic {
                threshold: parse_semantic_threshold(v)?,
            }
        } else {
            // A scalar `activate_on` is a loud parse error: forgetting the brackets
            // (`activate_on: summarize`) must NOT silently become `Always` and defeat
            // the gate. Absent → Always; empty list → Always (no gating); non-empty
            // list → OnKeywords.
            match f.get("activate_on") {
                None => Activation::Always,
                Some(FmValue::List(kw)) if !kw.is_empty() => Activation::OnKeywords(kw.clone()),
                Some(FmValue::List(_)) => Activation::Always,
                Some(FmValue::Scalar(_)) => {
                    return Err(OrchestratorError::FrontmatterParse(
                        "activate_on must be a list, e.g. [summarize, tldr]".into(),
                    ));
                }
            }
        };
        Ok(SkillDef {
            name: required_scalar(&f, "name")?,
            description,
            body: body.to_string(),
            activation,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AGENT_MD: &str = "---\nname: researcher\narea: research\nkind: reasoning\nchain: research.bulk\ntools: [calc]\nskills: [concise]\n---\nYou are a careful researcher.\nCite sources.\n";

    #[test]
    fn agent_from_frontmatter_parses_fields_and_body() {
        let a = AgentDefinition::from_frontmatter(AGENT_MD).expect("parses");
        assert_eq!(a.name, "researcher");
        assert_eq!(a.area, "research");
        assert_eq!(a.kind, "reasoning");
        assert_eq!(a.chain.as_deref(), Some("research.bulk"));
        assert_eq!(a.tools, vec!["calc".to_string()]);
        assert_eq!(a.skills, vec!["concise".to_string()]);
        assert_eq!(
            a.system_prompt,
            "You are a careful researcher.\nCite sources.\n"
        );
    }

    #[test]
    fn agent_from_frontmatter_defaults_optional_lists_to_empty() {
        let md = "---\nname: n\narea: a\nkind: k\nchain: c\n---\nbody\n";
        let a = AgentDefinition::from_frontmatter(md).expect("parses");
        assert!(a.tools.is_empty());
        assert!(a.skills.is_empty());
    }

    /// AG-8 #154: `min_output_tokens` parses as a scalar whole number; absent
    /// means no floor, so every existing agent md is byte-identical.
    #[test]
    fn agent_from_frontmatter_parses_min_output_tokens() {
        let md = "---\nname: n\narea: a\nkind: k\nchain: c\nmin_output_tokens: 600\n---\nb\n";
        let a = AgentDefinition::from_frontmatter(md).expect("parses");
        assert_eq!(a.min_output_tokens, Some(600));
        assert_eq!(
            AgentDefinition::from_frontmatter(AGENT_MD)
                .expect("parses")
                .min_output_tokens,
            None,
            "absent ⇒ no floor"
        );
    }

    /// A floor the loader cannot read is loud, never a silent default: `0` would
    /// say nothing and a non-number would be misread, both defeating a floor the
    /// author believes exists.
    #[test]
    fn agent_from_frontmatter_rejects_a_non_numeric_min_output_tokens() {
        for bad in ["0", "lots", "-5", ""] {
            let md = format!(
                "---\nname: n\narea: a\nkind: k\nchain: c\nmin_output_tokens: {bad}\n---\nb\n"
            );
            let e = AgentDefinition::from_frontmatter(&md)
                .expect_err(&format!("min_output_tokens: {bad:?} must be loud"));
            let m = format!("{e}");
            assert!(m.contains("min_output_tokens"), "must name the key: {m}");
        }
    }

    fn floored_agent(min_output_tokens: Option<u32>) -> AgentDefinition {
        AgentDefinition {
            name: "a".into(),
            area: "research".into(),
            kind: "reasoning".into(),
            chain: Some("research.bulk".into()),
            chains: Default::default(),
            grants: Default::default(),
            tools: vec![],
            skills: vec![],
            system_prompt: "S".into(),
            backed_by: AgentBacking::Model,
            default_planner: false,
            tool_limits: Default::default(),
            confirm_tools: vec![],
            confirm_timeout: None,
            escalate_to: None,
            min_output_tokens,
        }
    }

    /// AG-8 #154: a zero floor is rejected at load — "at least 0" permits
    /// everything and silently means no floor while reading as one.
    #[test]
    fn validate_rejects_a_zero_min_output_tokens() {
        let reg = Registry::default().with_agent(floored_agent(Some(0)));
        let e = reg.validate().expect_err("0 floor is loud");
        assert!(
            format!("{e}").contains("min_output_tokens"),
            "names the field: {e}"
        );
    }

    /// AG-8 #154: a floor on a human-backed agent is inert — it never calls a
    /// provider — so it is the same lie the human chain rule rejects.
    #[test]
    fn validate_rejects_a_floor_on_a_human_backed_agent() {
        let mut a = floored_agent(Some(600));
        a.area = "review".into();
        a.kind = "human".into();
        a.chain = None;
        a.backed_by = AgentBacking::Human { timeout: None };
        let reg = Registry::default().with_agent(a);
        let e = reg.validate().expect_err("floor on human-backed is loud");
        assert!(format!("{e}").contains("human"), "names the backing: {e}");
    }

    /// SP-6 s3. The md+frontmatter loader is the ONLY producer of an `incoming`
    /// config for `torii config push`, and push is replace-all, so without a
    /// `backed_by` key two things were true: the spec's headline claim (swap a model
    /// reviewer for a person *by editing config*) was unreachable, and a human-backed
    /// row already in Postgres was silently downgraded to `Model` by the next push —
    /// the operator seeing only `changed: agent <name>`, never that the backing
    /// flipped and the run would now spend tokens instead of asking a person.
    #[test]
    fn agent_from_frontmatter_parses_human_backing_with_a_timeout() {
        let md = "---\nname: reviewer\narea: review\nkind: human\nbacked_by: human\ntimeout: 48h\n---\nDoes this contract permit sub-processing?\n";
        let a = AgentDefinition::from_frontmatter(md).expect("parses");
        assert_eq!(
            a.backed_by,
            AgentBacking::Human {
                timeout: Some(chrono::Duration::hours(48))
            }
        );
        // A human-backed agent needs no `chain:` — `validate` skips that rule for it.
        assert_eq!(a.chain, None);
    }

    /// No timeout means "wait indefinitely" (the `None` arm), not "no SLA field".
    #[test]
    fn agent_from_frontmatter_human_backing_without_a_timeout_waits_indefinitely() {
        let md = "---\nname: reviewer\narea: review\nkind: human\nbacked_by: human\n---\nAsk.\n";
        let a = AgentDefinition::from_frontmatter(md).expect("parses");
        assert_eq!(a.backed_by, AgentBacking::Human { timeout: None });
    }

    /// Absent, or an explicit `model`, is `Model` — every existing agent md is
    /// byte-identical through this loader.
    #[test]
    fn agent_from_frontmatter_defaults_to_model_backing() {
        let a = AgentDefinition::from_frontmatter(AGENT_MD).expect("parses");
        assert_eq!(a.backed_by, AgentBacking::Model);
        let md = "---\nname: n\narea: a\nkind: k\nchain: c\nbacked_by: model\n---\nb\n";
        let a = AgentDefinition::from_frontmatter(md).expect("parses");
        assert_eq!(a.backed_by, AgentBacking::Model);
    }

    /// A typo must NOT silently mean `Model`. That is the same failure shape
    /// `activate_on` guards against: a config that reads as if a person answers,
    /// which quietly spends tokens on a model instead.
    #[test]
    fn agent_from_frontmatter_rejects_an_unknown_backed_by() {
        for bad in ["huamn", "Human ", "person", ""] {
            let md =
                format!("---\nname: n\narea: a\nkind: k\nchain: c\nbacked_by: {bad}\n---\nb\n");
            let e = AgentDefinition::from_frontmatter(&md)
                .expect_err(&format!("backed_by: {bad:?} must be loud"));
            let m = format!("{e}");
            assert!(m.contains("backed_by"), "must name the key: {m}");
        }
    }

    /// SP-REG-3: `default_planner` designates which `area: planning` agent
    /// `PlannerRef::Select` prefers, instead of letting an alphabetical accident
    /// decide. Absent ⇒ `false`, so every agent md written before this slice parses
    /// byte-identically.
    #[test]
    fn agent_from_frontmatter_parses_default_planner() {
        let md = "---\nname: n\narea: planning\nkind: k\nchain: c\ndefault_planner: true\n---\nb\n";
        assert!(
            AgentDefinition::from_frontmatter(md)
                .expect("parses")
                .default_planner,
            "`default_planner: true` must mark the agent"
        );
        let md =
            "---\nname: n\narea: planning\nkind: k\nchain: c\ndefault_planner: false\n---\nb\n";
        assert!(
            !AgentDefinition::from_frontmatter(md)
                .expect("parses")
                .default_planner,
            "`default_planner: false` must not mark the agent"
        );
        assert!(
            !AgentDefinition::from_frontmatter(AGENT_MD)
                .expect("parses")
                .default_planner,
            "absent ⇒ false; a pre-slice agent md is unchanged through this loader"
        );
    }

    /// SP-REG-3, the `backed_by` precedent applied: a value the author believes marks
    /// the agent must NOT silently mean `false`. `default_planner: yes` collapsing to
    /// unmarked yields a config that reads as if a planner is designated while
    /// selection quietly falls back to alphabetical accident — the very failure this
    /// slice exists to remove, and invisible because it produces no error and the
    /// wrong planner still plans.
    ///
    /// The table carries a truthy synonym, two case variants, a numeric spelling, a
    /// plain typo, AND the two present-but-unusable shapes. The last two are the
    /// reason this parser matches the RAW `FmValue` entry: `optional_scalar` maps both
    /// `default_planner:` and `default_planner: [true]` to `None`, so a parser built
    /// on it would drop them on the floor.
    #[test]
    fn agent_from_frontmatter_rejects_a_malformed_default_planner() {
        for bad in [
            "yes", "TRUE", "True", "1", "", "maybe", "no", "0", "[true]", "[]",
        ] {
            let md = format!(
                "---\nname: n\narea: planning\nkind: k\nchain: c\ndefault_planner: {bad}\n---\nb\n"
            );
            let e = AgentDefinition::from_frontmatter(&md)
                .expect_err(&format!("default_planner: {bad:?} must be loud"));
            let m = format!("{e}");
            assert!(m.contains("default_planner"), "must name the key: {m}");
            assert!(
                matches!(e, OrchestratorError::FrontmatterParse(_)),
                "must be a FrontmatterParse, not a silent false: {e:?}"
            );
        }
    }

    /// A timeout on a model-backed agent is inert. Accepting it would let an author
    /// write `timeout: 48h` and believe a human is in the loop when none is.
    #[test]
    fn agent_from_frontmatter_rejects_a_timeout_without_human_backing() {
        let md = "---\nname: n\narea: a\nkind: k\nchain: c\ntimeout: 48h\n---\nb\n";
        let e = AgentDefinition::from_frontmatter(md).expect_err("timeout without human backing");
        let m = format!("{e}");
        assert!(m.contains("timeout"), "must name the key: {m}");
        assert!(m.contains("backed_by"), "must name the fix: {m}");
    }

    /// A bare number is ambiguous (48 what?) and an unknown unit is a typo; both are
    /// loud rather than guessed. Bounds (positive, <= the century cap) belong to
    /// `validate`, so this parser is purely syntactic.
    ///
    /// **"Loud" means `Err`, and it has to be asserted against a PANIC, not only against
    /// a wrong `Ok`.** The whole-slice review found `parse_fm_duration` panicking on two
    /// classes of input while this table — every case of which was ASCII, short and
    /// well-formed apart from its unit — stayed green, so the property the test names was
    /// not the property it tested:
    ///
    /// - `48ℏ` / `48é` / `48ч`: the parser split the unit off with
    ///   `text.split_at(text.len() - 1)`, a BYTE index. `str::split_at` requires a char
    ///   boundary, so any multi-byte final character panicked inside `core::str` before a
    ///   single one of this function's own checks ran. (A trailing NON-BREAKING SPACE does
    ///   NOT reach it — `parse_fields` trims Unicode whitespace first — so the trigger is
    ///   specifically a multi-byte, non-whitespace final char.)
    /// - `999999999999999d` / `99999999999999999s`: the digits are ASCII and parse as an
    ///   `i64` just fine, and then `chrono::Duration::days`/`seconds` PANIC on a magnitude
    ///   past `TimeDelta`'s range. `Registry::validate`'s century bound cannot help; it
    ///   runs long after this function has already unwound.
    ///
    /// It is not a theoretical reachability argument: both classes arrive through
    /// `FilesystemConfigSource::load`, i.e. `torii config diff` / `torii config push`
    /// reading an operator's `agents/*.md`, and a panic there aborts the CLI with a raw
    /// backtrace (exit 101) instead of the guided parse error this function exists to
    /// produce.
    ///
    /// The empty and list-valued cases below guard `parse_backing`'s own `timeout` arm
    /// rather than `parse_fm_duration`: `optional_scalar` maps both to `None`, so an arm
    /// that used it would read `timeout:` (blank) as "no SLA" and silently drop an SLA the
    /// author believes they set — after which the node pauses with `resume_after: None`, a
    /// NULL `next_wake`, and the SP-DATA-3 scheduler never auto-wakes it. Review mutated
    /// that arm to do exactly that and the whole workspace stayed green.
    #[test]
    fn agent_from_frontmatter_rejects_an_unparsable_timeout() {
        for bad in [
            "48",
            "48x",
            "h",
            "-1h",
            "1.5h",
            "48 h",
            "1h30m",
            // Multi-byte final character — a byte-index split panics here.
            "48\u{210F}",
            "48é",
            "48ч",
            // Past `chrono::TimeDelta`'s range — the infallible constructors panic here.
            "999999999999999d",
            "99999999999999999s",
            "9999999999999999999999h",
            // `parse_backing`'s arm: present but unusable spellings of the key.
            "",
            "[]",
            "[48h]",
        ] {
            let md = format!(
                "---\nname: n\narea: a\nkind: k\nbacked_by: human\ntimeout: {bad}\n---\nb\n"
            );
            let e = AgentDefinition::from_frontmatter(&md)
                .expect_err(&format!("timeout: {bad:?} must be loud"));
            assert!(format!("{e}").contains("timeout"), "{e}");
        }
    }

    /// Every unit the parser accepts, so a change to the unit table is caught.
    #[test]
    fn agent_from_frontmatter_timeout_units() {
        let cases = [
            ("30s", chrono::Duration::seconds(30)),
            ("90m", chrono::Duration::minutes(90)),
            ("48h", chrono::Duration::hours(48)),
            ("7d", chrono::Duration::days(7)),
        ];
        for (text, want) in cases {
            let md = format!(
                "---\nname: n\narea: a\nkind: k\nbacked_by: human\ntimeout: {text}\n---\nb\n"
            );
            let a = AgentDefinition::from_frontmatter(&md).expect("parses");
            assert_eq!(
                a.backed_by,
                AgentBacking::Human {
                    timeout: Some(want)
                },
                "{text}"
            );
        }
    }

    /// The OTHER surface a definition arrives on: a `config_agents` jsonb row.
    /// `AgentBacking`'s doc claims two things that nothing exercised — that an
    /// existing row with no `backed_by` key still deserializes (to `Model`), and that
    /// a human backing is durable. The second matters for `torii config push`: push
    /// stores what it loaded, so a backing that did not survive serde would be
    /// downgraded on the round trip exactly as the missing frontmatter key used to
    /// downgrade it.
    #[test]
    fn agent_backing_is_serde_defaulted_and_round_trips() {
        // A pre-s3 row: no `backed_by` key at all.
        let row = serde_json::json!({
            "name": "researcher", "area": "research", "kind": "reasoning",
            "chain": "c", "tools": [], "skills": [], "system_prompt": "b"
        });
        let a: AgentDefinition = serde_json::from_value(row).expect("a pre-s3 row still loads");
        assert_eq!(a.backed_by, AgentBacking::Model);

        for backing in [
            AgentBacking::Model,
            AgentBacking::Human { timeout: None },
            AgentBacking::Human {
                timeout: Some(chrono::Duration::hours(48)),
            },
        ] {
            let json = serde_json::to_string(&backing).expect("serializes");
            let back: AgentBacking = serde_json::from_str(&json).expect("deserializes");
            assert_eq!(backing, back, "round trip via {json}");
        }
    }

    /// SP-REG-3 done gate 2: two designated planners is not a designation.
    ///
    /// Loud at load, in the same place and with the same error shape as the duplicate
    /// agent/skill/tool name and duplicate `(area, kind)` binding rules. Silently
    /// keeping one would pick it by the very name-order accident this slice removes,
    /// while the config claims two agents are THE planner.
    ///
    /// `validate` walks `self.agents` — a `HashMap` — so the message is asserted to be
    /// byte-identical across repeats AND sorted. Each `from_config` builds a fresh
    /// `HashMap` with a fresh `RandomState`, so the repeats really do vary the
    /// iteration order; a message built from "whichever came second" would differ
    /// between them.
    ///
    /// **EXACTLY TWO is the first case, and it is the point.** The rule is
    /// `marked.len() > 1`, so two is where it starts firing — and a three-marked
    /// fixture says nothing about where the threshold sits, because a predicate that
    /// only fired at three or more would refuse it just the same. The first version of
    /// this test built three agents and called itself `two_default_planners_…`:
    /// mutating the guard to `marked.len() > 2` kept the ENTIRE workspace suite green
    /// (1828 passed, 0 failed), while an operator config with exactly two agents
    /// marked `default_planner: true` loaded silently and the alphabetical accident
    /// this slice removes decided which of the two "designated" planners won. Three is
    /// kept alongside it so the message is still proven to name EVERY offender rather
    /// than just the pair.
    #[test]
    fn two_default_planners_is_a_loud_registry_load_naming_both() {
        let mk = |name: &str| AgentDefinition {
            name: name.into(),
            default_planner: true,
            tool_limits: Default::default(),
            confirm_tools: Vec::new(),
            confirm_timeout: None,
            escalate_to: None,
            min_output_tokens: None,
            ..role_agent(crate::planner::PLANNER_AREA, "reasoning", Some("c"))
        };
        for names in [vec!["beta", "alpha"], vec!["zeta", "alpha", "beta"]] {
            let mut sorted = names.clone();
            sorted.sort_unstable();
            let mut seen: Option<String> = None;
            for _ in 0..32 {
                let cfg = RegistryConfig {
                    agents: names.iter().map(|n| mk(n)).collect(),
                    skills: vec![],
                    tools: vec![],
                    chain_bindings: vec![],
                };
                let e = match Registry::from_config(cfg) {
                    Err(e) => e,
                    Ok(_) => panic!(
                        "{} agents marked default_planner LOADED; the guard fires at \
                         `marked.len() > 1`, so two is where it must start",
                        names.len()
                    ),
                };
                assert!(
                    matches!(e, OrchestratorError::RegistryLoad(_)),
                    "same shape as the duplicate-name rules: {e:?}"
                );
                let m = format!("{e}");
                assert!(m.contains("default_planner"), "names the key: {m}");
                let at: Vec<usize> = sorted
                    .iter()
                    .map(|n| m.find(n).unwrap_or_else(|| panic!("names {n}: {m}")))
                    .collect();
                assert!(
                    at.windows(2).all(|w| w[0] < w[1]),
                    "every offender, in sorted order: {m}"
                );
                match &seen {
                    None => seen = Some(m),
                    Some(first) => {
                        assert_eq!(first, &m, "HashMap order varies; the message must not")
                    }
                }
            }
        }
    }

    /// The mirror of the malformed-value rule, one level up: a RIGHT value on the
    /// WRONG agent.
    ///
    /// `planner_candidates` filters on `area == PLANNER_AREA` BEFORE it looks at the
    /// marker, so `default_planner: true` on a `research` agent designates nothing and
    /// selection falls straight back to the name-order accident — with no error, and
    /// with a plausible planner still planning, so nothing ever says so. That is the
    /// identical failure shape `agent_from_frontmatter_rejects_a_malformed_default_planner`
    /// refuses, and the same class `validate` already refuses for human-backed agents
    /// that declare tools: a config that states something untrue about the agent.
    ///
    /// Beyond the four done-gate items, and safe to add precisely because the field is
    /// new: no config in existence sets it, so nothing that loads today stops loading.
    #[test]
    fn a_default_planner_outside_the_planning_area_is_loud() {
        let cfg = RegistryConfig {
            agents: vec![AgentDefinition {
                name: "researcher".into(),
                default_planner: true,
                tool_limits: Default::default(),
                confirm_tools: Vec::new(),
                confirm_timeout: None,
                escalate_to: None,
                min_output_tokens: None,
                ..role_agent("research", "reasoning", Some("c"))
            }],
            skills: vec![],
            tools: vec![],
            chain_bindings: vec![],
        };
        let e = Registry::from_config(cfg).expect_err("an inert marker must be loud");
        assert!(
            matches!(e, OrchestratorError::RegistryLoad(_)),
            "same shape as the other semantic rules: {e:?}"
        );
        let m = format!("{e}");
        assert!(m.contains("default_planner"), "names the key: {m}");
        assert!(m.contains("researcher"), "names the agent: {m}");
        assert!(
            m.contains(crate::planner::PLANNER_AREA),
            "names the fix — the area it must be in: {m}"
        );
    }

    /// The companion: exactly one marked planner is the whole point, and must load.
    #[test]
    fn one_default_planner_loads() {
        let cfg = RegistryConfig {
            agents: vec![
                AgentDefinition {
                    name: "alpha".into(),
                    min_output_tokens: None,
                    ..role_agent(crate::planner::PLANNER_AREA, "reasoning", Some("c"))
                },
                AgentDefinition {
                    name: "beta".into(),
                    default_planner: true,
                    tool_limits: Default::default(),
                    confirm_tools: Vec::new(),
                    confirm_timeout: None,
                    escalate_to: None,
                    min_output_tokens: None,
                    ..role_agent(crate::planner::PLANNER_AREA, "reasoning", Some("c"))
                },
            ],
            skills: vec![],
            tools: vec![],
            chain_bindings: vec![],
        };
        let reg = Registry::from_config(cfg).expect("one marked planner is valid");
        assert!(reg.agent("beta").expect("present").default_planner);
    }

    /// SP-REG-3's serde fence, and the reason the field carries `#[serde(default)]`.
    ///
    /// A durable store's load (torii's `PgConfigStore`) deserializes every agent row and
    /// `collect::<Result<_,_>>()?`s them, so ONE un-deserializable row returns `Err`
    /// for the WHOLE `RegistryConfig` — bricking torii boot and every scheduler wake
    /// that re-resolves config. The row below is the exact key set of a live
    /// pre-SP-REG-3 row (10 keys, no `default_planner`).
    #[test]
    fn a_pre_sp_reg_3_agent_row_without_default_planner_still_deserializes() {
        let row = serde_json::json!({
            "area": "test", "kind": "test", "name": "torii-boot-probe-agent",
            "chain": "torii-boot-probe-chain", "tools": [], "chains": {},
            "grants": {}, "skills": [], "backed_by": "Model", "system_prompt": "probe"
        });
        let a: AgentDefinition =
            serde_json::from_value(row).expect("a pre-SP-REG-3 config_agents row still loads");
        assert!(!a.default_planner, "absent ⇒ unmarked");
        // And the marker is DURABLE: `torii config push` stores what it loaded, so a
        // marker that did not survive serde would be silently dropped on the round
        // trip exactly as a missing frontmatter key would drop it.
        let marked = AgentDefinition {
            default_planner: true,
            tool_limits: Default::default(),
            confirm_tools: Vec::new(),
            confirm_timeout: None,
            escalate_to: None,
            min_output_tokens: None,
            ..serde_json::from_value::<AgentDefinition>(serde_json::to_value(&a).unwrap()).unwrap()
        };
        let back: AgentDefinition =
            serde_json::from_str(&serde_json::to_string(&marked).expect("serializes"))
                .expect("deserializes");
        assert!(
            back.default_planner,
            "the marker survives a jsonb round trip"
        );
    }

    /// The loader and `validate` compose: an authored human agent assembles into a
    /// registry with no chain binding, which is the whole point of the skip.
    #[test]
    fn an_authored_human_agent_assembles_into_a_valid_registry() {
        let md = "---\nname: reviewer\narea: review\nkind: human\nbacked_by: human\ntimeout: 48h\n---\nDoes this contract permit sub-processing?\n";
        let cfg = RegistryConfig {
            agents: vec![AgentDefinition::from_frontmatter(md).expect("parses")],
            skills: vec![],
            tools: vec![],
            chain_bindings: vec![],
        };
        let reg = Registry::from_config(cfg).expect("a human-backed agent needs no chain");
        assert!(matches!(
            reg.agent("reviewer").map(|a| &a.backed_by),
            Some(AgentBacking::Human { timeout: Some(_) })
        ));
    }

    #[test]
    fn agent_from_frontmatter_missing_required_key_errors() {
        let md = "---\nname: n\nkind: k\nchain: c\n---\nbody\n"; // no area (still required)
        assert!(matches!(
            AgentDefinition::from_frontmatter(md),
            Err(OrchestratorError::FrontmatterParse(_))
        ));
    }

    #[test]
    fn skill_from_frontmatter_parses_description_and_body() {
        let md = "---\nname: concise\ndescription: Be terse\n---\nUse short sentences.\n";
        let s = SkillDef::from_frontmatter(md).expect("parses");
        assert_eq!(s.name, "concise");
        assert_eq!(s.description.as_deref(), Some("Be terse"));
        assert_eq!(s.body, "Use short sentences.\n");
    }

    #[test]
    fn skill_from_frontmatter_defaults_description_to_none() {
        let md = "---\nname: concise\n---\nUse short sentences.\n";
        let s = SkillDef::from_frontmatter(md).expect("parses");
        assert_eq!(s.description, None);
    }

    #[test]
    fn from_frontmatter_missing_opening_delimiter_errors() {
        let md = "name: n\n---\nbody";
        assert!(matches!(
            AgentDefinition::from_frontmatter(md),
            Err(OrchestratorError::FrontmatterParse(_))
        ));
    }

    #[test]
    fn from_frontmatter_missing_closing_delimiter_errors() {
        let md = "---\nname: n\nbody";
        assert!(matches!(
            AgentDefinition::from_frontmatter(md),
            Err(OrchestratorError::FrontmatterParse(_))
        ));
    }

    #[test]
    fn from_frontmatter_line_without_colon_errors() {
        let md = "---\nname n\n---\nb";
        assert!(matches!(
            AgentDefinition::from_frontmatter(md),
            Err(OrchestratorError::FrontmatterParse(_))
        ));
    }

    #[test]
    fn from_frontmatter_zero_field_frontmatter_splits_and_fails_on_missing_name() {
        // The delimiter split must succeed (empty frontmatter is valid), and the
        // resulting error must be the downstream "missing required key", not a
        // (wrong) "missing closing '---'".
        match AgentDefinition::from_frontmatter("---\n---\nbody\n") {
            Err(OrchestratorError::FrontmatterParse(msg)) => {
                assert!(
                    msg.contains("required key"),
                    "expected a missing-required-key error, got: {msg}"
                );
            }
            other => panic!("expected FrontmatterParse(missing required key), got {other:?}"),
        }
    }

    fn tool_spec(name: &str) -> ToolSpec {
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
    fn from_config_assembles_validates_and_rejects_duplicates() {
        let agent = AgentDefinition::from_frontmatter(AGENT_MD).unwrap(); // researcher, tools:[calc], skills:[concise]
        let cfg = RegistryConfig {
            agents: vec![agent.clone()],
            skills: vec![SkillDef {
                name: "concise".into(),
                description: None,
                body: "b".into(),
                activation: Activation::default(),
            }],
            tools: vec![tool_spec("calc")],
            chain_bindings: vec![],
        };
        let reg = Registry::from_config(cfg).expect("assembles + validates");
        assert!(reg.agent("researcher").is_some() && reg.tool("calc").is_some());

        // Dangling ref → validate error.
        let dangling = RegistryConfig {
            agents: vec![agent.clone()],
            skills: vec![],
            tools: vec![],
            chain_bindings: vec![],
        };
        assert!(matches!(
            Registry::from_config(dangling),
            Err(OrchestratorError::UnknownToolRef { .. })
                | Err(OrchestratorError::UnknownSkillRef { .. })
        ));

        // Duplicate name → loud RegistryLoad (never a silent last-wins).
        let dup = RegistryConfig {
            agents: vec![agent.clone(), agent],
            skills: vec![SkillDef {
                name: "concise".into(),
                description: None,
                body: "b".into(),
                activation: Activation::default(),
            }],
            tools: vec![tool_spec("calc")],
            chain_bindings: vec![],
        };
        assert!(matches!(
            Registry::from_config(dup),
            Err(OrchestratorError::RegistryLoad(m)) if m.contains("duplicate") && m.contains("researcher")
        ));

        // Duplicate SKILL name → loud (each collection is checked independently).
        let dup_skill = RegistryConfig {
            agents: vec![],
            skills: vec![
                SkillDef {
                    name: "s".into(),
                    description: None,
                    body: "b".into(),
                    activation: Activation::default(),
                },
                SkillDef {
                    name: "s".into(),
                    description: None,
                    body: "b2".into(),
                    activation: Activation::default(),
                },
            ],
            tools: vec![],
            chain_bindings: vec![],
        };
        assert!(matches!(
            Registry::from_config(dup_skill),
            Err(OrchestratorError::RegistryLoad(m)) if m.contains("duplicate skill") && m.contains('s')
        ));

        // Duplicate TOOL name → loud.
        let dup_tool = RegistryConfig {
            agents: vec![],
            skills: vec![],
            tools: vec![tool_spec("calc"), tool_spec("calc")],
            chain_bindings: vec![],
        };
        assert!(matches!(
            Registry::from_config(dup_tool),
            Err(OrchestratorError::RegistryLoad(m)) if m.contains("duplicate tool") && m.contains("calc")
        ));
    }

    #[test]
    fn validate_accepts_resolvable_refs_and_rejects_dangling() {
        let agent = AgentDefinition::from_frontmatter(AGENT_MD).unwrap();
        // Missing both the "calc" tool and "concise" skill → two dangling refs.
        let bare = Registry::default().with_agent(agent.clone());
        assert!(matches!(
            bare.validate(),
            Err(OrchestratorError::UnknownToolRef { .. })
                | Err(OrchestratorError::UnknownSkillRef { .. })
        ));
        // With both registered, validation passes.
        let full = Registry::default()
            .with_agent(agent)
            .with_tool(tool_spec("calc"))
            .with_skill(SkillDef {
                name: "concise".into(),
                description: None,
                body: "b".into(),
                activation: Activation::default(),
            });
        assert!(full.validate().is_ok());
        assert!(full.agent("researcher").is_some());
        assert_eq!(full.tool("calc").map(|t| t.name.as_str()), Some("calc"));
    }

    fn role_agent(area: &str, kind: &str, chain: Option<&str>) -> AgentDefinition {
        AgentDefinition {
            default_planner: false,
            tool_limits: Default::default(),
            confirm_tools: Vec::new(),
            confirm_timeout: None,
            escalate_to: None,
            name: "role".into(),
            area: area.into(),
            kind: kind.into(),
            chain: chain.map(|c| c.into()),
            chains: HashMap::new(),
            grants: HashMap::new(),
            tools: vec![],
            skills: vec![],
            system_prompt: "SYS".into(),
            backed_by: AgentBacking::Model,
            min_output_tokens: None,
        }
    }

    fn tool_needing(name: &str, need: Permissions) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: None,
            input_schema: serde_json::json!({}),
            effect_class: EffectClass::Pure,
            ttl_secs: None,
            source: None,
            permissions: need,
            activation: Activation::default(),
            credentials: vec![],
            llm_retry_on_failure: false,
        }
    }

    #[test]
    fn validate_accepts_a_grant_narrower_than_the_tool_surface() {
        // SP-4: a grant narrower than a tool's declared surface is now LEGAL
        // (enforced per-call at runtime), so `validate` no longer errors at load.
        // The tool declares a path need; the agent lists it but grants nothing.
        let tool = tool_needing(
            "fs.write",
            Permissions {
                paths: vec!["/workspace".into()],
                ..Default::default()
            },
        );
        let mut agent = role_agent("coding", "reasoning", Some("c"));
        agent.tools = vec!["fs.write".into()]; // lists the tool, grants nothing
        let reg = Registry::default().with_agent(agent).with_tool(tool);
        assert!(
            reg.validate().is_ok(),
            "a narrower-than-surface (here: absent) grant is legal now"
        );
    }

    #[test]
    fn validate_needs_no_grant_for_a_permissionless_tool() {
        // A tool with default (empty) permissions requires no grant.
        let mut agent = role_agent("coding", "reasoning", Some("c"));
        agent.tools = vec!["calc".into()];
        let reg = Registry::default()
            .with_agent(agent)
            .with_tool(tool_needing("calc", Permissions::default()));
        assert!(reg.validate().is_ok());
    }

    #[test]
    fn resolve_chain_prefers_phase_then_explicit_then_binding_then_errors() {
        let reg = Registry::default().with_chain_binding(ChainBinding {
            area: "research".into(),
            kind: "reasoning".into(),
            chain: "bound".into(),
        });
        let mut phased = role_agent("research", "reasoning", Some("explicit"));
        phased.chains.insert("plan".into(), "phase-chain".into());
        assert_eq!(
            reg.resolve_chain(&phased, Some("plan")).unwrap(),
            "phase-chain"
        );
        assert_eq!(
            reg.resolve_chain(&phased, Some("nope")).unwrap(),
            "explicit"
        );
        assert_eq!(reg.resolve_chain(&phased, None).unwrap(), "explicit");
        let bound_only = role_agent("research", "reasoning", None);
        assert_eq!(reg.resolve_chain(&bound_only, None).unwrap(), "bound");
        let orphan = role_agent("misc", "misc", None);
        assert!(matches!(
            reg.resolve_chain(&orphan, None),
            Err(OrchestratorError::UnknownChainRef { agent }) if agent == "role"
        ));
    }

    #[test]
    fn from_frontmatter_parses_optional_chain_and_phase_chains() {
        let md = "---\nname: n\narea: a\nkind: k\nchains: [plan=plan.frontier, execute=code.mid]\n---\nbody\n";
        let ag = AgentDefinition::from_frontmatter(md).unwrap();
        assert_eq!(ag.chain, None);
        assert_eq!(
            ag.chains.get("plan").map(String::as_str),
            Some("plan.frontier")
        );
        assert_eq!(
            ag.chains.get("execute").map(String::as_str),
            Some("code.mid")
        );
        let md2 = "---\nname: n\narea: a\nkind: k\nchain: c\n---\nb\n";
        assert_eq!(
            AgentDefinition::from_frontmatter(md2)
                .unwrap()
                .chain
                .as_deref(),
            Some("c")
        );
    }

    #[test]
    fn from_frontmatter_malformed_phase_pair_errors() {
        let md = "---\nname: n\narea: a\nkind: k\nchains: [bad]\n---\nb\n";
        assert!(matches!(
            AgentDefinition::from_frontmatter(md),
            Err(OrchestratorError::FrontmatterParse(_))
        ));
    }

    #[test]
    fn from_frontmatter_empty_phase_key_or_value_errors() {
        // `[plan=]` reaches the empty-VALUE guard, `[=code.mid]` the empty-KEY
        // guard: `parse_fields` only filters comma-split empties, and both items
        // are non-empty so they survive to `optional_pairs`.
        for md in [
            "---\nname: n\narea: a\nkind: k\nchains: [plan=]\n---\nb\n",
            "---\nname: n\narea: a\nkind: k\nchains: [=code.mid]\n---\nb\n",
        ] {
            assert!(
                matches!(
                    AgentDefinition::from_frontmatter(md),
                    Err(OrchestratorError::FrontmatterParse(_))
                ),
                "expected loud parse error for {md:?}"
            );
        }
    }

    #[test]
    fn from_frontmatter_absent_chains_is_empty_map() {
        let md = "---\nname: n\narea: a\nkind: k\nchain: c\n---\nb\n";
        assert!(
            AgentDefinition::from_frontmatter(md)
                .unwrap()
                .chains
                .is_empty()
        );
    }

    #[test]
    fn agent_definition_deserializes_without_a_chains_field() {
        // A backend (e.g. a future DB ConfigSource) may serde-deserialize an
        // AgentDefinition with no `chains` key — it must default to empty, not error.
        let json = r#"{"name":"a","area":"r","kind":"k","chain":"c","tools":[],"skills":[],"system_prompt":"s"}"#;
        let ag: AgentDefinition = serde_json::from_str(json).expect("deserializes without chains");
        assert!(ag.chains.is_empty());
        assert_eq!(ag.chain.as_deref(), Some("c"));
    }

    #[test]
    fn permission_fields_deserialize_to_secure_defaults_when_absent() {
        // A backend deserializing config without the new permission fields must
        // default to the empty/deny `Permissions` — never error, never open.
        let tool: ToolSpec =
            serde_json::from_str(r#"{"name":"t","input_schema":{},"effect_class":"Pure"}"#)
                .expect("ToolSpec without permissions");
        assert_eq!(tool.permissions, Permissions::default());
        let ag: AgentDefinition = serde_json::from_str(
            r#"{"name":"a","area":"r","kind":"k","chain":"c","tools":[],"skills":[],"system_prompt":"s"}"#,
        )
        .expect("AgentDefinition without grants");
        assert!(ag.grants.is_empty());
    }

    #[test]
    fn from_config_rejects_duplicate_area_kind_binding() {
        let cfg = RegistryConfig {
            agents: vec![],
            skills: vec![],
            tools: vec![],
            chain_bindings: vec![
                ChainBinding {
                    area: "coding".into(),
                    kind: "reasoning".into(),
                    chain: "a".into(),
                },
                ChainBinding {
                    area: "coding".into(),
                    kind: "reasoning".into(),
                    chain: "b".into(),
                },
            ],
        };
        assert!(matches!(
            Registry::from_config(cfg),
            Err(OrchestratorError::RegistryLoad(m)) if m.contains("duplicate chain binding") && m.contains("coding")
        ));
    }

    #[test]
    fn validate_rejects_an_agent_with_no_resolvable_chain() {
        let reg = Registry::default().with_agent(role_agent("x", "y", None));
        assert!(matches!(
            reg.validate(),
            Err(OrchestratorError::UnknownChainRef { agent }) if agent == "role"
        ));
        let ok = Registry::default()
            .with_agent(role_agent("x", "y", None))
            .with_chain_binding(ChainBinding {
                area: "x".into(),
                kind: "y".into(),
                chain: "c".into(),
            });
        assert!(ok.validate().is_ok());
    }

    #[test]
    fn permissions_covers_each_dimension() {
        // paths: prefix covers; non-prefix fails.
        let grant = Permissions {
            paths: vec!["/workspace".into()],
            ..Default::default()
        };
        let need = Permissions {
            paths: vec!["/workspace/src/main.rs".into()],
            ..Default::default()
        };
        assert!(grant.covers(&need), "prefix grant covers deeper need");
        let bad = Permissions {
            paths: vec!["/etc/passwd".into()],
            ..Default::default()
        };
        assert!(!grant.covers(&bad), "non-prefix path not covered");

        // commands: subset covers; extra needed fails.
        let g = Permissions {
            commands: vec!["ls".into(), "cat".into()],
            ..Default::default()
        };
        assert!(g.covers(&Permissions {
            commands: vec!["ls".into()],
            ..Default::default()
        }));
        assert!(!g.covers(&Permissions {
            commands: vec!["rm".into()],
            ..Default::default()
        }));

        // network: Any ⊇ all; Hosts ⊇ subset & ⊇ Deny; Deny only ⊇ Deny.
        let any = Permissions {
            network: NetworkPolicy::Any,
            ..Default::default()
        };
        let hosts = Permissions {
            network: NetworkPolicy::Hosts(vec!["a.com".into(), "b.com".into()]),
            ..Default::default()
        };
        let deny = Permissions::default(); // network defaults to Deny
        assert!(any.covers(&hosts) && any.covers(&deny));
        assert!(hosts.covers(&Permissions {
            network: NetworkPolicy::Hosts(vec!["a.com".into()]),
            ..Default::default()
        }));
        assert!(hosts.covers(&deny));
        assert!(!hosts.covers(&any), "Hosts grant does not cover Any need");
        assert!(
            !hosts.covers(&Permissions {
                network: NetworkPolicy::Hosts(vec!["c.com".into()]),
                ..Default::default()
            }),
            "Hosts grant missing the needed host is not covered"
        );
        assert!(!deny.covers(&hosts), "Deny grant does not cover Hosts need");
        assert!(deny.covers(&Permissions::default()), "Deny covers Deny");
        assert_eq!(
            NetworkPolicy::default(),
            NetworkPolicy::Deny,
            "network default is the secure Deny"
        );

        // caps: need ≤ grant covers; need > grant fails; grant None = unlimited; need None trivially covered.
        let capped = Permissions {
            caps: ResourceCaps {
                mem_bytes: Some(1000),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(capped.covers(&Permissions {
            caps: ResourceCaps {
                mem_bytes: Some(500),
                ..Default::default()
            },
            ..Default::default()
        }));
        assert!(!capped.covers(&Permissions {
            caps: ResourceCaps {
                mem_bytes: Some(2000),
                ..Default::default()
            },
            ..Default::default()
        }));
        let uncapped = Permissions::default(); // caps all None
        assert!(
            uncapped.covers(&Permissions {
                caps: ResourceCaps {
                    mem_bytes: Some(9999),
                    ..Default::default()
                },
                ..Default::default()
            }),
            "grant None cap = unlimited, covers any need"
        );
        assert!(
            capped.covers(&Permissions::default()),
            "need None cap trivially covered"
        );

        // empty needs covered by anything (incl. an empty grant).
        assert!(Permissions::default().covers(&Permissions::default()));
    }

    #[test]
    fn covers_paths_are_component_aware() {
        let grant = Permissions {
            paths: vec!["/workspace".into()],
            ..Default::default()
        };
        let inside = Permissions {
            paths: vec!["/workspace/sub/a.txt".into()],
            ..Default::default()
        };
        let sibling = Permissions {
            paths: vec!["/workspace-secret".into()],
            ..Default::default()
        };
        let outside = Permissions {
            paths: vec!["/etc/passwd".into()],
            ..Default::default()
        };
        assert!(grant.covers(&inside));
        assert!(grant.covers(&grant), "a path covers itself");
        assert!(
            !grant.covers(&sibling),
            "/workspace must NOT cover /workspace-secret"
        );
        assert!(!grant.covers(&outside));
        let empty_grant = Permissions {
            paths: vec!["".into()],
            ..Default::default()
        };
        assert!(
            !empty_grant.covers(&inside),
            "an empty grant path covers nothing"
        );
        let traversal = Permissions {
            paths: vec!["/workspace/../etc".into()],
            ..Default::default()
        };
        assert!(
            !grant.covers(&traversal),
            "a `..` traversal need is rejected"
        );
    }

    #[test]
    fn covers_hosts_support_wildcards() {
        let wild = Permissions {
            network: NetworkPolicy::Hosts(vec!["*.example.com".into()]),
            ..Default::default()
        };
        let sub = Permissions {
            network: NetworkPolicy::Hosts(vec!["api.example.com".into()]),
            ..Default::default()
        };
        let evil = Permissions {
            network: NetworkPolicy::Hosts(vec!["example.evil.com".into()]),
            ..Default::default()
        };
        let bare = Permissions {
            network: NetworkPolicy::Hosts(vec!["example.com".into()]),
            ..Default::default()
        };
        assert!(wild.covers(&sub));
        assert!(
            !wild.covers(&evil),
            "*.example.com must not cover example.evil.com"
        );
        assert!(
            !wild.covers(&bare),
            "*.example.com does not match the bare domain"
        );
        let no_dot = Permissions {
            network: NetworkPolicy::Hosts(vec!["notexample.com".into()]),
            ..Default::default()
        };
        let left_label = Permissions {
            network: NetworkPolicy::Hosts(vec!["example.com.attacker.com".into()]),
            ..Default::default()
        };
        assert!(
            !wild.covers(&no_dot),
            "*.example.com must not cover notexample.com (no dot boundary)"
        );
        assert!(
            !wild.covers(&left_label),
            "*.example.com must not cover example.com.attacker.com"
        );
        let exact = Permissions {
            network: NetworkPolicy::Hosts(vec!["example.com".into()]),
            ..Default::default()
        };
        assert!(exact.covers(&bare));
        assert!(
            !exact.covers(&sub),
            "an exact host grant does not cover a subdomain"
        );
    }

    #[test]
    fn activation_is_active_matches_keywords_case_insensitively() {
        assert!(Activation::Always.is_active(""));
        assert!(Activation::Always.is_active("anything"));

        let on = Activation::OnKeywords(vec!["Summarize".into(), "TLDR".into()]);
        assert!(
            on.is_active("please summarize this"),
            "case-insensitive substring, any-of"
        );
        assert!(on.is_active("give me a tldr"));
        // Also case-insensitive on the QUERY side (mixed/upper-case query vs the keywords).
        assert!(on.is_active("Please SUMMARIZE Now"));
        assert!(
            !on.is_active("translate to french"),
            "no keyword → inactive"
        );

        // Empty keyword list matches nothing.
        assert!(!Activation::OnKeywords(vec![]).is_active("summarize"));

        // An empty keyword must not match everything.
        assert!(!Activation::OnKeywords(vec!["".into()]).is_active("anything"));
        assert!(
            Activation::OnKeywords(vec!["".into(), "cat".into()]).is_active("a cat"),
            "other keywords still work"
        );

        // Default is Always.
        assert_eq!(Activation::default(), Activation::Always);
    }

    /// Test fake for [`SemanticScorer`]: one programmed score for every pair.
    struct StubScorer(Option<f32>);

    impl crate::registry::SemanticScorer for StubScorer {
        fn score(&self, _query: &str, _candidate: &str) -> Option<f32> {
            self.0
        }
    }

    #[test]
    fn semantic_activation_needs_a_scorer_and_a_passing_score() {
        let on = Activation::OnSemantic { threshold: 0.7 };

        // No scorer (production default: none is wired yet) → inactive, never an error.
        assert!(!on.is_active("anything"));
        assert!(!on.is_active_with("anything", "candidate", None));

        // Scorer unavailable (`None`) → inactive.
        assert!(!on.is_active_with("anything", "candidate", Some(&StubScorer(None))));

        // Below the threshold → inactive; at it → active; above → active.
        assert!(!on.is_active_with("q", "c", Some(&StubScorer(Some(0.69)))));
        assert!(on.is_active_with("q", "c", Some(&StubScorer(Some(0.7)))));
        assert!(on.is_active_with("q", "c", Some(&StubScorer(Some(0.99)))));
    }

    #[test]
    fn semantic_activation_rejects_degenerate_numbers() {
        let on = Activation::OnSemantic { threshold: 0.7 };
        // A NaN score never passes (NaN >= t is false anyway, pinned explicit).
        assert!(!on.is_active_with("q", "c", Some(&StubScorer(Some(f32::NAN)))));
        // Non-finite or out-of-range thresholds never match, whatever the score.
        for t in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.1, 1.1] {
            let a = Activation::OnSemantic { threshold: t };
            assert!(
                !a.is_active_with("q", "c", Some(&StubScorer(Some(1.0)))),
                "threshold {t} must never activate"
            );
        }
        // Boundary thresholds are valid: 0.0 matches any real score, 1.0 only a perfect one.
        assert!(Activation::OnSemantic { threshold: 0.0 }.is_active_with(
            "q",
            "c",
            Some(&StubScorer(Some(0.0)))
        ));
        assert!(Activation::OnSemantic { threshold: 1.0 }.is_active_with(
            "q",
            "c",
            Some(&StubScorer(Some(1.0)))
        ));
    }

    #[test]
    fn semantic_activation_serde_round_trips_and_defaults() {
        let a: Activation = serde_json::from_str(r#"{"OnSemantic":{"threshold":0.8}}"#).unwrap();
        assert_eq!(a, Activation::OnSemantic { threshold: 0.8 });
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            r#"{"OnSemantic":{"threshold":0.8}}"#
        );
        // ToolSpec carries it through its `activation` field.
        let t: ToolSpec = serde_json::from_str(
            r#"{"name":"t","input_schema":{},"effect_class":"Pure","activation":{"OnSemantic":{"threshold":0.8}}}"#,
        )
        .unwrap();
        assert_eq!(t.activation, Activation::OnSemantic { threshold: 0.8 });
    }

    #[test]
    fn skill_frontmatter_parses_activate_on_into_onkeywords() {
        let md = "---\nname: s\nactivate_on: [summarize, tldr]\n---\nBODY\n";
        let s = SkillDef::from_frontmatter(md).unwrap();
        assert_eq!(
            s.activation,
            Activation::OnKeywords(vec!["summarize".into(), "tldr".into()])
        );

        // Absent activate_on → Always.
        let s2 = SkillDef::from_frontmatter("---\nname: s\n---\nBODY\n").unwrap();
        assert_eq!(s2.activation, Activation::Always);
    }

    #[test]
    fn skill_frontmatter_scalar_activate_on_is_a_loud_error() {
        // Forgot the brackets → must NOT silently become Always; a scalar activate_on is loud.
        let md = "---\nname: s\nactivate_on: summarize\n---\nBODY\n";
        assert!(
            matches!(
                SkillDef::from_frontmatter(md),
                Err(OrchestratorError::FrontmatterParse(_))
            ),
            "scalar activate_on must be a loud FrontmatterParse, not a silent Always"
        );
    }

    #[test]
    fn skill_frontmatter_parses_activate_semantic_into_onsemantic() {
        // gh#238: the scalar threshold key selects semantic activation.
        let md = "---\nname: s\nactivate_semantic: 0.7\n---\nBODY\n";
        let s = SkillDef::from_frontmatter(md).unwrap();
        assert_eq!(s.activation, Activation::OnSemantic { threshold: 0.7 });
    }

    #[test]
    fn skill_frontmatter_activate_semantic_roundtrips_through_serde() {
        // gh#238: the file form survives the registry (serde) form losslessly.
        let md = "---\nname: s\nactivate_semantic: 0.7\n---\nBODY\n";
        let s = SkillDef::from_frontmatter(md).unwrap();
        let json = serde_json::to_string(&s).unwrap();
        let back: SkillDef = serde_json::from_str(&json).unwrap();
        assert_eq!(back.activation, Activation::OnSemantic { threshold: 0.7 });
        assert_eq!(back.name, s.name);
    }

    #[test]
    fn skill_frontmatter_activate_semantic_rejects_bad_values_loudly() {
        // gh#238: out-of-range, non-numeric, non-finite, and list forms are
        // parse errors that name the key — never a silent Always.
        for bad in ["1.5", "-0.1", "high", "NaN", "inf", "[0.7]"] {
            let md = format!("---\nname: s\nactivate_semantic: {bad}\n---\nBODY\n");
            match SkillDef::from_frontmatter(&md) {
                Err(OrchestratorError::FrontmatterParse(msg)) => {
                    assert!(
                        msg.contains("activate_semantic"),
                        "{bad:?} error must name the key: {msg}"
                    );
                }
                other => panic!("activate_semantic {bad:?} must be a loud error, got {other:?}"),
            }
        }
    }

    #[test]
    fn skill_frontmatter_activate_semantic_with_activate_on_is_a_loud_error() {
        // gh#238: the two activation keys are mutually exclusive — a silent
        // precedence would defeat whichever gate the author meant.
        let md = "---\nname: s\nactivate_on: [summarize]\nactivate_semantic: 0.7\n---\nBODY\n";
        match SkillDef::from_frontmatter(md) {
            Err(OrchestratorError::FrontmatterParse(msg)) => {
                assert!(
                    msg.contains("activate_semantic"),
                    "error must name the key: {msg}"
                );
            }
            other => panic!("combined activation keys must be a loud error, got {other:?}"),
        }
    }

    #[test]
    fn tool_spec_deserializes_activation_default_and_onkeywords() {
        // Absent → Always.
        let t: ToolSpec =
            serde_json::from_str(r#"{"name":"t","input_schema":{},"effect_class":"Pure"}"#)
                .unwrap();
        assert_eq!(t.activation, Activation::Always);
        // Explicit OnKeywords round-trips.
        let t2: ToolSpec = serde_json::from_str(
            r#"{"name":"t","input_schema":{},"effect_class":"Pure","activation":{"OnKeywords":["sql"]}}"#,
        )
        .unwrap();
        assert_eq!(t2.activation, Activation::OnKeywords(vec!["sql".into()]));
    }

    #[test]
    fn tool_spec_credentials_default_empty() {
        let spec: ToolSpec =
            serde_json::from_str(r#"{"name":"t","input_schema":{},"effect_class":"Pure"}"#)
                .unwrap();
        assert!(spec.credentials.is_empty());
    }

    // A minimal in-core ConfigSource for handle tests (yields a fixed config).
    struct FixedSource(RegistryConfig);
    #[async_trait::async_trait]
    impl ConfigSource for FixedSource {
        async fn load(&self) -> Result<RegistryConfig, OrchestratorError> {
            Ok(self.0.clone())
        }
    }

    fn cfg_with_skill(name: &str) -> RegistryConfig {
        RegistryConfig {
            agents: vec![],
            skills: vec![SkillDef {
                name: name.into(),
                description: None,
                body: "B".into(),
                activation: Activation::default(),
            }],
            tools: vec![],
            chain_bindings: vec![],
        }
    }

    /// A ConfigSource that reports a durable generation (as torii's PgConfigStore does).
    /// Overrides `load_versioned` for the same reason the real backend must: a versioned
    /// source owes callers ONE consistent (config, generation) pair, and the default's two
    /// separate reads are the torn-pair hazard. Its own fields are immutable, so returning
    /// them together IS the atomic snapshot.
    struct VersionedSource(RegistryConfig, u64);
    #[async_trait::async_trait]
    impl ConfigSource for VersionedSource {
        async fn load(&self) -> Result<RegistryConfig, OrchestratorError> {
            Ok(self.0.clone())
        }
        async fn version(&self) -> Result<Option<u64>, OrchestratorError> {
            Ok(Some(self.1))
        }
        async fn load_versioned(&self) -> Result<(RegistryConfig, Option<u64>), OrchestratorError> {
            Ok((self.0.clone(), Some(self.1)))
        }
    }

    #[tokio::test]
    async fn registry_handle_new_current_and_generation() {
        let reg = Registry::from_config(cfg_with_skill("s0")).unwrap();
        let h = RegistryHandle::new(reg);
        assert_eq!(h.generation(), 0);
        assert!(h.current().skill("s0").is_some());
        let (snap_reg, snap_gen) = h.snapshot();
        assert_eq!(snap_gen, 0);
        assert!(snap_reg.skill("s0").is_some());
    }

    #[tokio::test]
    async fn registry_handle_reload_swaps_and_bumps_generation() {
        let h = RegistryHandle::new(Registry::from_config(cfg_with_skill("s0")).unwrap());
        let new_gen = h.reload(&FixedSource(cfg_with_skill("s1"))).await.unwrap();
        assert_eq!(new_gen, 1);
        assert_eq!(h.generation(), 1);
        assert!(h.current().skill("s1").is_some(), "new config is live");
        assert!(h.current().skill("s0").is_none(), "old config swapped out");
    }

    #[tokio::test]
    async fn registry_handle_reload_is_validated_and_last_good() {
        let h = RegistryHandle::new(Registry::from_config(cfg_with_skill("s0")).unwrap());
        // A config whose agent references a missing tool → from_config validate fails.
        let bad = RegistryConfig {
            agents: vec![AgentDefinition {
                default_planner: false,
                tool_limits: Default::default(),
                confirm_tools: Vec::new(),
                confirm_timeout: None,
                escalate_to: None,
                name: "a".into(),
                area: "x".into(),
                kind: "y".into(),
                chain: Some("c".into()),
                chains: std::collections::HashMap::new(),
                grants: std::collections::HashMap::new(),
                tools: vec!["missing".into()],
                skills: vec![],
                system_prompt: "s".into(),
                backed_by: AgentBacking::Model,
                min_output_tokens: None,
            }],
            skills: vec![],
            tools: vec![],
            chain_bindings: vec![],
        };
        let err = h.reload(&FixedSource(bad)).await;
        assert!(err.is_err(), "invalid config → reload errors");
        // Last-good preserved: old registry still live, generation unchanged.
        assert_eq!(h.generation(), 0);
        assert!(h.current().skill("s0").is_some());
    }

    #[tokio::test]
    async fn reload_from_a_versioned_source_pins_the_durable_version_not_a_blind_increment() {
        let h = RegistryHandle::new(Registry::from_config(cfg_with_skill("s0")).unwrap());
        assert_eq!(h.generation(), 0);
        let g = h
            .reload(&VersionedSource(cfg_with_skill("s1"), 5))
            .await
            .unwrap();
        assert_eq!(g, 5, "the durable version is pinned as the generation");
        assert_eq!(h.generation(), 5);
        assert!(h.current().skill("s1").is_some(), "new config is live");
    }

    #[tokio::test]
    async fn reload_from_an_unversioned_source_keeps_the_local_increment() {
        let h = RegistryHandle::new(Registry::from_config(cfg_with_skill("s0")).unwrap());
        assert_eq!(
            h.reload(&FixedSource(cfg_with_skill("s1"))).await.unwrap(),
            1
        );
        assert_eq!(
            h.reload(&FixedSource(cfg_with_skill("s2"))).await.unwrap(),
            2
        );
    }

    #[tokio::test]
    async fn from_source_boots_at_the_durable_version_and_unversioned_at_zero() {
        let h = RegistryHandle::from_source(&VersionedSource(cfg_with_skill("s0"), 7))
            .await
            .unwrap();
        assert_eq!(h.generation(), 7);
        assert!(h.current().skill("s0").is_some());
        let h0 = RegistryHandle::from_source(&FixedSource(cfg_with_skill("s0")))
            .await
            .unwrap();
        assert_eq!(h0.generation(), 0);
    }

    /// A source that counts how many times each read method is called, so we can
    /// prove `reload` uses the ATOMIC pair method rather than the two separate reads.
    struct CountingSource {
        cfg: RegistryConfig,
        version: u64,
        loads: std::sync::atomic::AtomicUsize,
        versions: std::sync::atomic::AtomicUsize,
        pairs: std::sync::atomic::AtomicUsize,
    }

    impl CountingSource {
        fn new(cfg: RegistryConfig, version: u64) -> Self {
            Self {
                cfg,
                version,
                loads: Default::default(),
                versions: Default::default(),
                pairs: Default::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl ConfigSource for CountingSource {
        async fn load(&self) -> Result<RegistryConfig, OrchestratorError> {
            self.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.cfg.clone())
        }
        async fn version(&self) -> Result<Option<u64>, OrchestratorError> {
            self.versions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Some(self.version))
        }
        async fn load_versioned(&self) -> Result<(RegistryConfig, Option<u64>), OrchestratorError> {
            self.pairs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok((self.cfg.clone(), Some(self.version)))
        }
    }

    #[tokio::test]
    async fn reload_reads_config_and_version_through_the_atomic_pair_method() {
        use std::sync::atomic::Ordering::SeqCst;
        let src = CountingSource::new(cfg_with_skill("s1"), 9);
        let h = RegistryHandle::new(Registry::default());
        let g = h.reload(&src).await.expect("reloads");
        assert_eq!(g, 9, "the durable version is pinned as the generation");
        assert_eq!(src.pairs.load(SeqCst), 1, "reload must use load_versioned");
        assert_eq!(
            (src.loads.load(SeqCst), src.versions.load(SeqCst)),
            (0, 0),
            "reload must NOT issue the two separate reads (that is the TOCTOU)"
        );
    }

    #[tokio::test]
    async fn from_source_also_uses_the_atomic_pair_method() {
        use std::sync::atomic::Ordering::SeqCst;
        let src = CountingSource::new(cfg_with_skill("s1"), 4);
        let h = RegistryHandle::from_source(&src).await.expect("boots");
        assert_eq!(h.generation(), 4);
        assert_eq!(src.pairs.load(SeqCst), 1);
        assert_eq!((src.loads.load(SeqCst), src.versions.load(SeqCst)), (0, 0));
    }

    /// The DEFAULT impl must keep today's behavior for unversioned sources, whose
    /// `version()` is None — so there is no generation for the content to be
    /// inconsistent with, and the non-atomic default is harmless.
    #[tokio::test]
    async fn the_default_load_versioned_delegates_to_load_and_version() {
        let src = FixedSource(cfg_with_skill("s0"));
        let (cfg, ver) = src.load_versioned().await.expect("pair");
        assert_eq!(ver, None, "an unversioned source reports no generation");
        assert_eq!(cfg.skills.len(), 1);
    }

    /// A source whose `load` fails (a transport/IO failure), so the DEFAULT
    /// `load_versioned` propagates the error through its `?` — the path `reload`
    /// and `from_source` now take through the chokepoint. Does NOT override
    /// `load_versioned`: the point is proving the default's propagation, not a
    /// bespoke one.
    struct FailingSource;
    #[async_trait::async_trait]
    impl ConfigSource for FailingSource {
        async fn load(&self) -> Result<RegistryConfig, OrchestratorError> {
            Err(OrchestratorError::RegistryLoad("transport failure".into()))
        }
    }

    #[tokio::test]
    async fn reload_from_a_failing_source_leaves_the_previous_registry_live() {
        let h = RegistryHandle::new(Registry::default());
        let g0 = h
            .reload(&FixedSource(cfg_with_skill("known-good")))
            .await
            .expect("first reload succeeds");
        assert_eq!(g0, 1);

        let err = h.reload(&FailingSource).await;
        assert!(err.is_err(), "a failing source must not silently succeed");

        // Previous registry still live — a failed reload never tears down the last-good state.
        assert!(
            h.current().skill("known-good").is_some(),
            "the previously-loaded config remains resolvable"
        );
        // Generation did not advance — a partial commit that bumped the counter while
        // leaving the old registry would be a silent fence drift.
        assert_eq!(
            h.generation(),
            g0,
            "a failed reload must not advance the generation"
        );
    }

    #[tokio::test]
    async fn from_source_on_a_failing_source_yields_err_and_no_handle() {
        let err = RegistryHandle::from_source(&FailingSource).await;
        assert!(
            matches!(err, Err(OrchestratorError::RegistryLoad(_))),
            "a failing source must yield Err, never a half-built handle"
        );
    }

    fn human_agent(name: &str) -> AgentDefinition {
        AgentDefinition {
            default_planner: false,
            tool_limits: Default::default(),
            confirm_tools: Vec::new(),
            confirm_timeout: None,
            escalate_to: None,
            name: name.to_string(),
            area: "review".into(),
            kind: "human".into(),
            chain: None,
            chains: HashMap::new(),
            grants: HashMap::new(),
            tools: vec![],
            skills: vec![],
            system_prompt: "Does this contract permit sub-processing?".into(),
            backed_by: AgentBacking::Human { timeout: None },
            min_output_tokens: None,
        }
    }

    /// The fixture registry HOLDS `fs_read`. That is load-bearing, not decoration:
    /// with an empty tool table the pre-existing `UnknownToolRef` check fires FIRST
    /// for any agent that names a tool, and its message ("agent \"reviewer\"
    /// references unknown tool \"fs_read\"") happens to satisfy loose assertions on
    /// the human-backing rules — a review proved the tools-on-a-human-agent rule
    /// could be deleted outright with every test still green. Registering the tool
    /// removes the masking check so the rule under test is the one that fires.
    fn registry_of(agents: Vec<AgentDefinition>) -> Registry {
        let mut r = Registry::default().with_tool(tool_spec("fs_read"));
        for a in agents {
            r.agents.insert(a.name.clone(), a);
        }
        r
    }

    /// A human-backed role has NO chain by construction, so `validate`'s
    /// chain-resolvability rule must not apply to it. That rule runs at config-LOAD
    /// time, independent of the executor's runtime short-circuit, so leaving it
    /// unconditional would reject essentially every human-backed agent before any
    /// node ever ran.
    #[test]
    fn a_human_backed_agent_needs_no_chain() {
        registry_of(vec![human_agent("reviewer")])
            .validate()
            .expect("a human-backed agent resolves no chain and must not need one");
    }

    /// A model-backed agent still does — the skip is narrow, not a hole.
    #[test]
    fn a_model_backed_agent_still_needs_a_chain() {
        let mut a = human_agent("modelled");
        a.backed_by = AgentBacking::Model;
        let e = registry_of(vec![a])
            .validate()
            .expect_err("no chain, no binding");
        assert!(format!("{e}").contains("modelled"), "{e}");
    }

    /// Tools on a human-backed agent are never consulted — the loop that would use
    /// them never runs. A grant that grants nothing is the confused-deputy shape
    /// SP-4 s1 argues against, so reject the config rather than ignore it.
    #[test]
    fn a_human_backed_agent_may_not_declare_tools() {
        let mut a = human_agent("reviewer");
        a.tools = vec!["fs_read".into()];
        let e = registry_of(vec![a])
            .validate()
            .expect_err("tools on a human agent");
        let m = format!("{e}");
        assert!(m.contains("reviewer"), "must name the agent: {m}");
        // Substrings UNIQUE to this rule. `contains("tool")` alone was satisfied by
        // `UnknownToolRef`, which is why this test used to pass with the rule deleted.
        assert!(m.contains("human-backed"), "must name the backing: {m}");
        assert!(
            m.contains("never runs the tool loop"),
            "must name the reason: {m}"
        );
    }

    /// A grant is inert without a tool — SP-4 s1 authorizes on `tool ∈ agent.tools`
    /// AND `grants[tool].covers(…)`, so a grant alone can never widen anything. It is
    /// still a lie in the config (it says a human may read files), and `grants.json`
    /// is a SEPARATE authoring surface from the agent md, so it is reachable without
    /// ever writing `tools:`. Reject it for the same reason the tools rule exists:
    /// refuse the declaration rather than silently ignore it.
    #[test]
    fn a_human_backed_agent_may_not_declare_grants() {
        let mut a = human_agent("reviewer");
        a.grants.insert("fs_read".into(), Permissions::default());
        let e = registry_of(vec![a])
            .validate()
            .expect_err("grants on a human agent");
        let m = format!("{e}");
        assert!(m.contains("reviewer"), "must name the agent: {m}");
        assert!(m.contains("human-backed"), "must name the backing: {m}");
        assert!(m.contains("grant"), "must name the rule: {m}");
        assert!(m.contains("fs_read"), "must name the offending grant: {m}");
    }

    /// A chain on a human-backed agent is the SAME inert declaration as a tool or a grant,
    /// and it was the one the block said nothing about.
    ///
    /// The asymmetry is what makes it worth a rule. `validate` deliberately SKIPS the
    /// chain-resolvability requirement for a human agent (see
    /// `a_human_backed_agent_needs_no_chain`), so a `chain:` here is not merely unused — it
    /// is never even resolved, and `drive_agent` short-circuits to `run_human_agent` before
    /// `resolve_chain` is reached. A `chain: research.bulk` on a human role therefore names
    /// a binding that may not exist at all and nothing ever notices.
    ///
    /// It is exactly the shape `parse_backing` is already LOUD about in the mirror
    /// direction — "timeout is only meaningful with `backed_by: human`; a model-backed
    /// agent's timeout is inert" — and the shape the tools and grants rules above reject in
    /// this one. Silence here was the odd rule out.
    ///
    /// `chains` (the per-phase map) is covered by the same rule and the same test: it is the
    /// identical declaration keyed by phase, and a rule that caught only the singular form
    /// would just move the footgun one line down the md.
    #[test]
    fn a_human_backed_agent_may_not_declare_a_chain() {
        let mut a = human_agent("reviewer");
        a.chain = Some("research.bulk".into());
        let e = registry_of(vec![a])
            .validate()
            .expect_err("a chain on a human agent resolves nothing");
        let m = format!("{e}");
        assert!(m.contains("reviewer"), "must name the agent: {m}");
        assert!(m.contains("human-backed"), "must name the backing: {m}");
        assert!(m.contains("chain"), "must name the rule: {m}");

        let mut a = human_agent("reviewer");
        a.chains.insert("draft".into(), "research.bulk".into());
        let e = registry_of(vec![a])
            .validate()
            .expect_err("a per-phase chain map resolves nothing either");
        assert!(
            format!("{e}").contains("chain"),
            "the per-phase map is the same declaration keyed by phase: {e}"
        );
    }

    /// The prompt IS the question. An empty one asks a human nothing.
    #[test]
    fn a_human_backed_agent_needs_a_system_prompt() {
        let mut a = human_agent("reviewer");
        a.system_prompt = String::new();
        let e = registry_of(vec![a]).validate().expect_err("empty prompt");
        let m = format!("{e}");
        assert!(m.contains("reviewer"), "must name the agent: {m}");
        // Rule-specific: every message in the human block interpolates the name, so
        // the name alone cannot tell which of the four rules fired.
        assert!(m.contains("empty system_prompt"), "must name the rule: {m}");

        // Whitespace-only is empty too — the `.trim()` is the only thing rejecting
        // this, and without this case the trim could be dropped silently.
        let mut a = human_agent("reviewer");
        a.system_prompt = "   \n\t ".into();
        let e = registry_of(vec![a])
            .validate()
            .expect_err("whitespace-only prompt");
        assert!(
            format!("{e}").contains("empty system_prompt"),
            "a whitespace-only prompt asks nothing either: {e}"
        );
    }

    /// `MAX_AWAIT_SIGNAL_TIMEOUT` bounds the sibling kinds in `Graph::validate_dag`,
    /// which is pure over the graph and never sees the registry — so the same bound
    /// has to be applied here instead.
    #[test]
    fn a_human_backed_timeout_obeys_the_century_bound() {
        let ok = |t| {
            let mut a = human_agent("reviewer");
            a.backed_by = AgentBacking::Human { timeout: Some(t) };
            registry_of(vec![a]).validate()
        };
        ok(chrono::Duration::hours(48)).expect("48h SLA");
        ok(crate::graph::MAX_AWAIT_SIGNAL_TIMEOUT).expect("exactly the bound");
        // Each branch asserts a substring unique to ITSELF: the agent name appears in
        // all four human-block messages, so naming it proves only that *some* rule
        // fired, not which — and not that the two bounds are wired the right way round.
        let e = ok(crate::graph::MAX_AWAIT_SIGNAL_TIMEOUT + chrono::Duration::days(1))
            .expect_err("over the bound");
        let m = format!("{e}");
        assert!(m.contains("reviewer"), "must name the agent: {m}");
        assert!(m.contains("too long"), "must be the upper-bound rule: {m}");
        let e = ok(chrono::Duration::zero()).expect_err("non-positive");
        let m = format!("{e}");
        assert!(m.contains("reviewer"), "must name the agent: {m}");
        assert!(
            m.contains("non-positive"),
            "must be the lower-bound rule: {m}"
        );
    }

    // ---- AG-15 (#90): per-tool call ceiling, confirm-before-run, escalation ----

    /// A model-backed agent that LISTS `fs_read` (which `registry_of` registers), on an
    /// explicit chain so the chain rule is satisfied and the rule under test is the one
    /// that fires.
    fn tool_user(name: &str) -> AgentDefinition {
        let mut a = human_agent(name);
        a.backed_by = AgentBacking::Model;
        a.chain = Some("c".into());
        a.tools = vec!["fs_read".into()];
        a
    }

    /// A human-backed agent with an SLA, escalating to `to`.
    fn escalating(name: &str, to: Option<&str>) -> AgentDefinition {
        let mut a = human_agent(name);
        a.backed_by = AgentBacking::Human {
            timeout: Some(chrono::Duration::hours(1)),
        };
        a.escalate_to = to.map(str::to_string);
        a
    }

    #[test]
    fn agent_from_frontmatter_parses_the_ag15_policy_fields() {
        let md = "---\nname: ops\narea: ops\nkind: k\nchain: c\ntools: [shell, deploy]\n\
                  tool_limits: [shell=3, deploy=1]\nconfirm_tools: [deploy]\n\
                  confirm_timeout: 2h\n---\nbody\n";
        let a = AgentDefinition::from_frontmatter(md).expect("parses");
        assert_eq!(
            a.tool_limits,
            HashMap::from([("shell".to_string(), 3), ("deploy".to_string(), 1)])
        );
        assert_eq!(a.confirm_tools, vec!["deploy".to_string()]);
        assert_eq!(a.confirm_timeout, Some(chrono::Duration::hours(2)));
        assert_eq!(a.escalate_to, None);

        let md = "---\nname: reviewer\narea: review\nkind: human\nbacked_by: human\n\
                  timeout: 4h\nescalate_to: legal-lead\n---\nQ?\n";
        let a = AgentDefinition::from_frontmatter(md).expect("parses");
        assert_eq!(a.escalate_to.as_deref(), Some("legal-lead"));
    }

    /// Absent keys are the ONLY silent path; every present-but-unusable spelling is loud,
    /// the `parse_backing`/`activate_on` discipline: a ceiling the author believes they set
    /// must never silently become "no ceiling".
    #[test]
    fn agent_from_frontmatter_rejects_malformed_ag15_policy_fields() {
        for (bad, why) in [
            ("tool_limits: shell=3", "a scalar tool_limits"),
            ("tool_limits: [shell]", "a tool_limits entry with no '='"),
            ("tool_limits: [shell=three]", "a non-numeric ceiling"),
            ("tool_limits: [shell=-1]", "a negative ceiling"),
            ("confirm_tools: deploy", "a scalar confirm_tools"),
            ("confirm_timeout: 2 hours", "an unparsable confirm_timeout"),
            ("confirm_timeout: [2h]", "a list confirm_timeout"),
            ("escalate_to: [a, b]", "a list escalate_to"),
            ("escalate_to:", "an empty escalate_to"),
        ] {
            let md = format!("---\nname: n\narea: a\nkind: k\nchain: c\n{bad}\n---\nb\n");
            let e = AgentDefinition::from_frontmatter(&md).expect_err(why);
            assert!(
                matches!(e, OrchestratorError::FrontmatterParse(_)),
                "{why} must be a loud parse error, got {e}"
            );
        }
    }

    /// The jsonb surface: a row written before AG-15 deserializes with every policy field
    /// at its inert default, and an agent that uses none of them SERIALIZES byte-identically
    /// to the pre-AG-15 shape (no new keys), so a `config diff` over an untouched agent is
    /// empty.
    #[test]
    fn ag15_fields_are_serde_defaulted_and_absent_when_unused() {
        let row = serde_json::json!({
            "name": "researcher", "area": "research", "kind": "reasoning",
            "chain": "c", "tools": [], "skills": [], "system_prompt": "b"
        });
        let a: AgentDefinition = serde_json::from_value(row).expect("a pre-AG-15 row loads");
        assert!(a.tool_limits.is_empty());
        assert!(a.confirm_tools.is_empty());
        assert_eq!(a.confirm_timeout, None);
        assert_eq!(a.escalate_to, None);
        let v = serde_json::to_value(&a).unwrap();
        for key in [
            "tool_limits",
            "confirm_tools",
            "confirm_timeout",
            "escalate_to",
        ] {
            assert!(
                v.get(key).is_none(),
                "unused {key} must not be serialized: {v}"
            );
        }

        let mut used = escalating("reviewer", Some("lead"));
        used.tool_limits.insert("x".into(), 2);
        used.confirm_tools = vec!["x".into()];
        used.confirm_timeout = Some(chrono::Duration::hours(1));
        let back: AgentDefinition =
            serde_json::from_value(serde_json::to_value(&used).unwrap()).unwrap();
        assert_eq!(back.tool_limits, used.tool_limits);
        assert_eq!(back.confirm_tools, used.confirm_tools);
        assert_eq!(back.confirm_timeout, used.confirm_timeout);
        assert_eq!(back.escalate_to, used.escalate_to);
    }

    #[test]
    fn a_valid_ag15_policy_loads() {
        let mut a = tool_user("ops");
        a.tool_limits.insert("fs_read".into(), 1);
        a.confirm_tools = vec!["fs_read".into()];
        a.confirm_timeout = Some(chrono::Duration::hours(2));
        registry_of(vec![
            a,
            escalating("reviewer", Some("lead")),
            escalating("lead", Some("director")),
            escalating("director", None),
        ])
        .validate()
        .expect("a ceiling, a confirmation and an acyclic escalation chain all load");
    }

    #[test]
    fn a_call_ceiling_must_name_a_listed_tool_and_be_positive() {
        let mut a = tool_user("ops");
        a.tool_limits.insert("shell".into(), 2);
        let m = format!("{}", registry_of(vec![a]).validate().expect_err("unlisted"));
        assert!(m.contains("ops") && m.contains("shell"), "{m}");
        assert!(m.contains("tool_limits"), "must name the rule: {m}");
        assert!(m.contains("does not list"), "must name the reason: {m}");

        let mut a = tool_user("ops");
        a.tool_limits.insert("fs_read".into(), 0);
        let m = format!("{}", registry_of(vec![a]).validate().expect_err("zero"));
        assert!(m.contains("ops") && m.contains("fs_read"), "{m}");
        assert!(m.contains("at least 1"), "must name the bound: {m}");
    }

    #[test]
    fn a_confirmation_must_name_a_listed_tool() {
        let mut a = tool_user("ops");
        a.confirm_tools = vec!["deploy".into()];
        let m = format!("{}", registry_of(vec![a]).validate().expect_err("unlisted"));
        assert!(m.contains("ops") && m.contains("deploy"), "{m}");
        assert!(m.contains("confirm_tools"), "must name the rule: {m}");
        assert!(m.contains("does not list"), "must name the reason: {m}");
    }

    #[test]
    fn a_confirm_timeout_needs_confirm_tools_and_obeys_the_bounds() {
        let mut a = tool_user("ops");
        a.confirm_timeout = Some(chrono::Duration::hours(1));
        let m = format!("{}", registry_of(vec![a]).validate().expect_err("inert"));
        assert!(m.contains("ops") && m.contains("confirm_timeout"), "{m}");
        assert!(m.contains("confirms no tool"), "must name the reason: {m}");

        let with = |t| {
            let mut a = tool_user("ops");
            a.confirm_tools = vec!["fs_read".into()];
            a.confirm_timeout = Some(t);
            registry_of(vec![a]).validate()
        };
        with(crate::graph::MAX_AWAIT_SIGNAL_TIMEOUT).expect("exactly the bound");
        let m = format!("{}", with(chrono::Duration::zero()).expect_err("zero"));
        assert!(m.contains("non-positive"), "{m}");
        let m = format!(
            "{}",
            with(crate::graph::MAX_AWAIT_SIGNAL_TIMEOUT + chrono::Duration::days(1))
                .expect_err("over the bound")
        );
        assert!(m.contains("too long"), "{m}");
    }

    #[test]
    fn an_escalation_target_must_exist_and_not_be_the_agent_itself() {
        let m = format!(
            "{}",
            registry_of(vec![escalating("reviewer", Some("ghost"))])
                .validate()
                .expect_err("dangling")
        );
        assert!(m.contains("reviewer") && m.contains("ghost"), "{m}");
        assert!(m.contains("does not exist"), "must name the reason: {m}");

        let m = format!(
            "{}",
            registry_of(vec![escalating("reviewer", Some("reviewer"))])
                .validate()
                .expect_err("self")
        );
        assert!(m.contains("reviewer"), "{m}");
        assert!(m.contains("itself"), "must name the reason: {m}");
    }

    #[test]
    fn escalation_is_only_from_and_to_a_human_backed_agent_with_an_sla() {
        // From a model-backed agent: it has no SLA to expire.
        let mut a = tool_user("ops");
        a.escalate_to = Some("lead".into());
        let m = format!(
            "{}",
            registry_of(vec![a, escalating("lead", None)])
                .validate()
                .expect_err("model-backed escalator")
        );
        assert!(m.contains("ops") && m.contains("escalate_to"), "{m}");
        assert!(m.contains("human-backed"), "{m}");

        // From a human with NO timeout: it never expires, so it never escalates.
        let mut a = escalating("reviewer", Some("lead"));
        a.backed_by = AgentBacking::Human { timeout: None };
        let m = format!(
            "{}",
            registry_of(vec![a, escalating("lead", None)])
                .validate()
                .expect_err("no SLA")
        );
        assert!(m.contains("reviewer") && m.contains("timeout"), "{m}");
        assert!(m.contains("never expires"), "must name the reason: {m}");

        // To a model-backed agent: the escalation target is asked by a person.
        let mut lead = tool_user("lead");
        lead.tools = vec![];
        let m = format!(
            "{}",
            registry_of(vec![escalating("reviewer", Some("lead")), lead])
                .validate()
                .expect_err("model-backed target")
        );
        assert!(m.contains("reviewer") && m.contains("lead"), "{m}");
        assert!(m.contains("not human-backed"), "must name the reason: {m}");
    }

    /// A cycle never ends: each expiry would hand the question round forever. The message
    /// is asserted identical across fresh registries because `validate` walks a `HashMap`.
    #[test]
    fn an_escalation_cycle_is_loud_and_deterministic() {
        let build = || {
            registry_of(vec![
                escalating("a", Some("b")),
                escalating("b", Some("c")),
                escalating("c", Some("a")),
            ])
        };
        let first = format!("{}", build().validate().expect_err("cycle"));
        assert!(first.contains("cycle"), "{first}");
        assert!(first.contains("a -> b -> c -> a"), "{first}");
        for _ in 0..16 {
            assert_eq!(format!("{}", build().validate().unwrap_err()), first);
        }
    }
}
