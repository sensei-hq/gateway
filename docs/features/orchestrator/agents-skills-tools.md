---
title: Agents · Skills · Tools
doctype: feature
module: orchestrator
status: partial
phase: 3
spec: SP-1, SP-2, SP-4, SP-6-3, SP-6-4, SP-7a, SP-7b, AG-15
source: crates/orchestrator*
---

# Agents · Skills · Tools

> **Status: Partial (Phase 3 · SP-1 slice 2 + SP-2 slice 1 + SP-2 slice 2 + SP-2 slice 3 + SP-2 slice 4 + SP-2 slice 5 (SP-2 complete) + SP-4 s1/s3/s4 + credential broker + SP-6-3 + SP-6-4 + SP-7a + SP-7b + AG-15).** Design §6/§9;
> config-source design
> [`../../superpowers/specs/2026-08-11-sp2-config-source-design.md`](../../superpowers/specs/2026-08-11-sp2-config-source-design.md).
> **SP-2 slice 1 — pluggable config loading:** the `Registry` now loads from a
> backend-agnostic **`ConfigSource`** seam (`load() -> RegistryConfig` of domain
> objects — no serialization format in the contract). `Registry::from_config`
> assembles + **rejects duplicate names** + `validate`s (the single, shared
> assembly point). Backends: **`FilesystemConfigSource`** (`<root>/agents/*.md` +
> `<root>/skills/*.md` via `from_frontmatter`, `<root>/tools/*.json` via serde —
> ALL md/JSON parsing isolated here; missing subdir ⇒ empty, missing root / bad
> file ⇒ loud `RegistryLoad`) and **`InMemoryConfigSource`**. `ConfigSource` is
> the **extension seam** (torii's tenant-scoped `PgConfigStore` implements it; any other
> backend can, reusing `from_config` unchanged); `Registry` is the uniform
> assembled result. The in-memory `.with_*` builders + `from_frontmatter` stay.
> Tool **executors** still bind via `ToolRegistry` (a disk `ToolSpec` with no code
> executor loads/validates but is a loud `UnknownTool` at execution — MCP bridge
> deferred). **Deferred (later SP-2 slices):** tool
> permission declarations, activation policy (Q4), hot-reload.
>
> **SP-2 slice 2 — role/kind → chain resolution:** an agent declares `(area, kind)`
> (plus an optional explicit `chain` and an optional per-phase `chains` map) and
> `Registry::resolve_chain(agent, phase)` yields the concrete gateway chain-id
> (order: per-phase → explicit → `(area,kind)` binding → loud `UnknownChainRef`).
> `chain` is now optional; the `(area,kind)` policy table loads from
> `<root>/chains.json`. Phase is an `Agent`-node attribute (not a mid-loop
> transition). **Deferred:** tiers (gateway-catalog), planner-driven phase
> transitions, tenant dimension (multi-tenancy is by composition — per-tenant
> `Executor` = per-tenant `Gateway` + tenant-scoped `ConfigSource`).
>
> **SP-2 slice 3 — tool permission declarations:** a tool declares the capabilities
> it needs (`ToolSpec.permissions`: path/command/network allowlists + resource caps,
> secure-default deny) and an agent declares per-tool grants (`AgentDefinition.grants`,
> loaded from a central auditable `<root>/grants.json`). `Registry::validate` rejects
> any agent whose grant does not **cover** a referenced tool's declared needs
> (`PermissionNotGranted`); `Permissions::covers` is the shared predicate (path-prefix,
> command subset, network `Any`/`Hosts`/`Deny` lattice, caps `need ≤ grant` with
> grant-`None` = unlimited). Declarations are **inert** — not in the prompt/hash, tool
> runtime unchanged this slice. **✅ SP-4 slice 1 turned these declarations into runtime
> enforcement** (authorization gate + the `covers()` hardening — see the SP-4 note below).
> **Still deferred (later SP-4 slices):** runtime *confinement* (a sandbox intercepting
> fs/network so a tool that under-reports its needs can't exceed its grant) + resource-cap
> *killing*, workspace isolation, command deny-lists, secret redaction.
>
> **SP-2 slice 4 — skill/tool activation policy (Q4):** skills/tools carry a
> definition-level `Activation` (`Always` default, `OnKeywords`, or `OnSemantic` — see
> the note at the end of this block) — `SkillDef`
> frontmatter `activate_on: [..]`, tool JSON `"activation"`. `assemble_prompt` composes
> a skill body / tool schema only when `activation.is_active(query)` for the agent's
> rendered input (matched once per run, case-insensitive substring ANY-of) —
> progressive disclosure to fit the prompt budget. `Always` is byte-identical to the
> old behavior. An over-window turn used to be refused rather than truncated — SP-7a
> moved that refusal to the gateway's `ContextWindowGate`, which asks it per candidate —
> and since **SP-7b** it is CUT to fit the chain's largest window and dispatched, which
> is where activation and budgeting meet: `plan_budget` drops whole tool schemas from
> the END of the activation order (the activation policy's own ranking, reversed) when
> the context floor will not otherwise fit. Determinism-safe
> (the query is the node input, already in `agent_input_hash`). Activation gates prompt
> **disclosure**, not execution: a tool gated out of a run's prompt simply isn't offered
> to the model that run — the permission grants (slice 3), validated at load, remain the
> security boundary. **Semantic activation mechanism (AG-8 #135):** `Activation::OnSemantic
> { threshold }` gates the same way, but a `SemanticScorer` scores the query against the
> candidate's text (a skill's body, a tool's description) and the candidate is composed
> only at or above the threshold. The scorer is caller-supplied; production passes none
> until a similarity source (embeddings / content store) is wired, so it is inert by
> default and byte-identical to today's behavior — the mechanism, the fail-closed rules
> (no scorer, unscorable pair, degenerate number all stay inactive), and stub tests ship
> without a similarity model. Scorers must be deterministic (the verdict is hashed into
> `agent_input_hash`). **Deferred:** the similarity source itself, per-agent
> override, planner-selected activation (SP-3), retrieval-ranked match (SP-7),
> per-turn re-activation, prompt compaction (SP-7).
>
> **SP-2 slice 5 — registry hot-reload (closes SP-2):** a `RegistryHandle`
> (`orchestrator-core`) wraps a swappable `Arc<Registry>` + a config generation;
> `reload(source)` is atomic, validated (`Registry::from_config`), and last-good (a
> failed load/validate keeps the old config live). `Executor::with_registry_handle`
> pins the handle's `(registry, generation)` once per run, folding the generation
> into the fence version (`"{base}#cfg{gen}"`). A reload takes effect for NEW runs;
> resuming an in-flight run after a reload is refused loud via the existing
> `VersionFenceMismatch` (one config generation per run). No handle wired ⇒
> byte-identical. **Deferred:** version-pinned resume, an `on_config_reloaded` hook,
> file-watch/auto-reload, and a persistent cross-process config version (SP-DATA
> `config_versions`).
>
> **SP-4 slice 1 — tool permission ENFORCEMENT (runtime authorization):** the SP-2‑s3
> declarations now gate execution. In `execute_tool_effect` (the single chokepoint for
> Pure/Observation/Mutation calls), a tool call is denied unless `tool ∈ agent.tools`
> **and** `agent.grants[tool].covers(tool.required(args))`. **`Tool::required(&self,args)
> -> Permissions`** (default = static `spec().permissions`) reports a call's **concrete**
> needs, so a grant may be *narrower* than the tool's declared surface (a runtime
> **ceiling**) — the load-time full-surface `validate` check is **dropped** (a narrow
> grant is legal, enforced per-call). `covers()` is now **component-aware** (`/work` ⊄
> `/workspace-secret`; empty grant path rejected; `..` rejected) with **host wildcards**
> (`*.example.com`). A denial records a **Pure `EffectRecorded`** (no tool run; **no
> `EffectIntent`** for a Mutation) and is fed back to the agent as a **terse** tool-result
> error (never echoes the grant → confused-deputy defense) ⇒ a resume replays it from the
> memo, tool never re-invoked. **Authorizes, does not confine:** a tool that under-reports
> its `required` bypasses the gate — runtime confinement + cap-killing = the sandbox slice.
> No-permission tools + agents that list them are byte-identical.
>
> **SP-4 credential broker — ephemeral secret injection:** lets a tool authenticate to an
> external system **without the secret ever reaching the model or the durable journal**
> (completes the SP-4 arc: s1 authorizes, s2 redacts outputs, s5 makes writes exactly-once,
> the broker provides the credential out-of-band). A tool **declares** its credential refs
> on `ToolSpec.credentials: Vec<String>` (alongside `permissions`); `record_tool_effect`
> resolves each ref via an injected async **`CredentialBroker`** (`Executor::with_credential_broker`,
> default none; demo `StaticCredentialBroker`, real vault-backed impl
> `VaultCredentialBroker` (AG-8 #160)) and injects the resolved **`Secret`**s
> (`Zeroizing<String>`, `[REDACTED]` Debug, audited `expose()`)
> into `ToolContext.credentials: Arc<HashMap<String,Secret>>` — resolved **before** the sync
> `call_ctx` (forced by the async-broker / sync-tool boundary). **Reversible
> tokenization (AG-8 #161):** the tool receives per-call opaque tokens
> (`gw-token-<uuid>`), never the secrets themselves; a token the tool echoes
> back is restored to its secret before the scrub below runs, so downstream
> behavior is identical to an un-tokenized call. **Ephemeral:** never
> journaled / hashed (`input_hash` is over `args`) / re-injected on a memoized resume (the
> broker is not re-consulted for a replayed tool). **Echo-leak closed** by a per-call
> exact-value scrub of the tool's output (pure over *this* call's output + creds — not a
> run-wide set that would diverge on resume); it runs **before** the s2 pattern redactor so
> a wrapped/composite secret can't be fragmented past the exact-value match. **Fail-loud:**
> a declared ref with no broker / an unresolved (`None`) / an errored broker → journal
> `NodeFailed` + `ToolOutcome::Failed`, tool never runs. **Confused-deputy safe:** a tool
> sees only its *own* declared creds. **No broker + empty `credentials` ⇒ byte-identical.**
> **Deferred:** sandbox egress confinement + resource-cap killing (blocked on the
> tool-execution-model), per-tenant credential scoping.
>
> **SP-4 s3 — workspace isolation (in-process jail + real fs tools):** the first tools that
> do REAL I/O — **`fs_write`** (Mutation) + **`fs_read`** (Observation) — confined to a durable
> per-run `base/<run_id>/` workspace. `Executor::with_workspace_root(base)` (default none ⇒
> byte-identical) resolves + **canonicalizes** the per-run dir and injects it into
> `ToolContext.workspace_root`; a jail helper `confine(root, requested)` rejects
> absolute/`..`/root components and defends symlink-out (lstat the deepest existing ancestor +
> `starts_with` the canonical root — the lstat matters: `Path::exists` follows links, so a
> *dangling* symlink would otherwise escape). Enforcement is two-sided: s1 authorizes
> (`grant.covers(required(args))`, first) then the executor's jail pre-check confines every
> declared path to the per-run root (an escape → a terse Pure denial, no side effect, no
> `EffectIntent`, replayed on resume); the tools re-`confine` for defense in depth. The jail's
> unique value over s1 is per-run **isolation** (distinct runs → distinct dirs) +
> **canonicalization/symlink** defense (s1's `covers` is lexical). A completed `fs_write`
> replays `{bytes,path}` from the memo on resume — not re-run, file not re-written; s2
> redaction composes over real file content. **Honest limit:** an in-process tool that
> BYPASSES the shared `confine` helper cannot be prevented (ambient authority) — bypass-proof
> confinement + cpu/mem/wall cap-killing are the deferred subprocess sandbox.
>
> **SP-4 s4 — subprocess sandbox + resource-cap killing (macOS-first):** runs an EXTERNAL
> command as a killable, OS-confined child — what the in-process jail can't do. A portable
> `spawn_capped` (process-group + `setrlimit` + wall-timeout `kill(-pgid, SIGKILL)` + bounded
> output capture) underlies a `Sandbox` trait; `MacosSandbox` (`#[cfg(macos)]`) wraps it in
> `sandbox-exec` (WRITE confined to the per-run workspace, network `(deny network*)` per
> `NetworkPolicy`). The built-in **`ShellTool`** (`shell`, Mutation) runs its argv through a
> per-call **`BoundSandbox`** the executor builds from the agent's GRANT (caps/network) + the
> per-run workspace — the tool supplies only argv and CANNOT widen the policy (finally enforcing
> the `ResourceCaps`+`NetworkPolicy` s1 declared). `required(args)` gates `commands:[argv[0]]`
> (strict argv, so the gated command == the executed one). **Fail-closed:** no sandbox / non-macOS
> / no grant / no workspace ⇒ `shell` refuses loud — never an unconfined run (the Linux/CI-tested
> path until a landlock backend lands). A completed `shell` replays from the memo on resume (not
> re-spawned); stdout flows through s2 redaction. `Executor::with_sandbox`, default none ⇒
> byte-identical. **Linux backend (landed):** a `LinuxSandbox` (`#[cfg(target_os="linux")]`) reaches
> macOS parity UNPRIVILEGED — **landlock** confines WRITE to the per-run workspace (ABI V5 handles
> TRUNCATE; reads confined per gh#157 below; `/dev/null` carve-out) and **seccomp** denies IP egress
> (`socket(AF_INET|AF_INET6|AF_PACKET)` + `io_uring_setup` → EPERM) under `Deny`, built-in-parent /
> applied-in-child via the `spawn_capped_with` seam, fail-closed (refuse if a mechanism can't be
> enforced). Verified in a Docker Linux container + `ubuntu-latest` CI (the dev box is macOS).
> **AG-8 egress proxy (landed, #156):** a `Hosts` policy now enforces PRECISE host allowlists in
> the sandbox via a per-sandbox CONNECT proxy (`EgressProxy` on a `127.0.0.1:0` listener, living
> for the sandbox lifetime; the child is steered at it via `HTTP(S)_PROXY`/`http(s)_proxy` with a
> cleared `NO_PROXY` — no bypass). Allowlist semantics mirror the s1 grant (`host_covers`: exact +
> `*.suffix` wildcard with a dot boundary). **Linux deny-rest (enforced):** the child is
> restricted to the proxy — landlock `ConnectTcp` on the proxy's ephemeral port (a child-hook
> self-test proves the net rule is enforced, else refuse-loud) plus a TCP-only seccomp filter
> (non-TCP IP sockets / AF_PACKET / io_uring → EPERM); a raw direct socket to a non-allowlisted
> host fails. Child-side DNS is unavailable (UDP blocked); the proxy resolves targets. **macOS
> gap (named, not hidden):** Seatbelt cannot filter by destination port/host, so the child is
> steered at the proxy but a direct dial is NOT blocked — enforcement there is the proxy
> allowlist for proxy users. **Residual (Linux):** landlock mediates ports, not addresses, so the
> child could connect to any address on the proxy's ephemeral port (that port listens only on
> loopback, so other addresses are dead in practice). Proxy setup failure refuses loud, never an
> unconfined run. `Deny`/`Any`, `ResourceCaps`, and the fs/workspace confinement are unchanged.
> **gh#157/#158 hardening (landed):** children inherit NO daemon environment
> (`env_clear` + `PATH` only, then the proxy-steering pairs — a `DATABASE_URL` can no longer leak
> into a sandboxed command); an optional `ResourceCaps::output_bytes` bounds captured
> stdout/stderr per stream (the reader drains past the cap discarding, flags
> `output_truncated`, surfaced in the shell result JSON); READ confinement on both backends
> (Seatbelt subpaths / landlock: workspace + system prefixes a binary needs to start +
> `/etc` + `/dev` + the argv0 file itself — tools in `~/.cargo/bin` still run; the macOS
> profile also carries the literal `/` dyld stats at startup and the xcode-select
> `developer_dir` shim chain, found by bisecting sys-log denials); child cwd is the
> per-run workspace; on Linux a delegated cgroup-v2 root (probe `/sys/fs/cgroup`, or
> `SENSEI_SANDBOX_CGROUP_ROOT` — explicit-but-unwritable refuses loud) adds `memory.max`
> accounting + `cgroup.kill` teardown (CPU stays `RLIMIT_CPU`: `cpu.max` is a rate,
> `cpu_ms` is a total); and a `shell` crash reconciler (`ShellReconciler`, register under
> `"shell"`) confirms in-doubt effects from the completion marker the tool writes to
> `<base>/.shell-markers/<idempotency_key>.json` — no marker still pauses loud.
> **Deferred:** a `close_range` egress-hardening, BSD `pledge`/`unveil`.
>
> **SP-6 s3 — a human-backed agent (who answers is a REGISTRY fact):** `AgentDefinition`
> gains **`backed_by: AgentBacking`** — `Model` (the `#[derive(Default)]` variant) or
> `Human { timeout: Option<chrono::Duration> }`. `#[serde(default)]` ⇒ an absent key means
> `Model`, so every agent md written before s3 and every `config_agents` jsonb row parses
> and round-trips **byte-identically**. The timeout lives on the ROLE, not on
> `NodeKind::Agent`, so the role and its SLA travel together ("legal-reviewer always has
> 48h") and swapping a model-backed `AgentRef` for a human-backed one needs **no graph
> change** — the stated cost being one SLA per role, not per use site.
> **`from_frontmatter`** parses the pair (`backed_by: human` + `timeout: 48h`) through
> `parse_backing`, which is loud on everything it does not understand: an unknown value
> (`backed_by: huamn` must not silently read as a model — that config looks correct and
> quietly never asks anyone), a list instead of a scalar, and a `timeout` with no
> `backed_by: human` (inert, so it is an author error, not a default).
> **`Registry::validate` gains three rules and SKIPS one it already had.** The skip is
> load-bearing: the chain-resolvability rule (`chain.is_none() && chain_binding(..).is_none()`
> ⇒ `UnknownChainRef`) runs at config-LOAD time, independent of the runtime short-circuit, so
> leaving it unconditional would reject essentially every human-backed agent before any node
> ever ran — and a dummy binding to satisfy it would be a lie in the config. The three added
> rules reject, loudly at load: **declared `tools`** and **declared `grants`** (the ReAct loop
> that would use them never runs, so the declaration states something untrue about the agent;
> `grants.json` is checked separately from `tools:` because it is its own authoring surface —
> there is no privilege hole either way, since SP-4 s1 authorizes on `tool ∈ agent.tools` AND
> the grant), an **empty `system_prompt`** (the prompt IS the question, so an empty one asks
> the human nothing), and a **non-positive or over-`MAX_AWAIT_SIGNAL_TIMEOUT` timeout**
> (`None` is the way to wait indefinitely) — the same bound `Graph::validate_dag` applies to
> the sibling waiting kinds, applied here because that pass is pure over the graph and never
> sees the registry. At runtime the branch sits in `drive_agent` **after** prompt assembly and
> **before** `resolve_chain`, so the human's question reuses the model path's own
> `assemble_prompt_parts` rather than a second implementation that could drift, and zero token
> spend is STRUCTURAL rather than measured. **Deferred:** tool use by a human-backed role,
> multi-turn (one ask, one answer), human-as-fallback when a model declines, and per-use-site
> SLA overrides.
>
> **SP-6 s4 — a human-backed role now has a SECOND use site, and the seam is shared.** The
> registry side is unchanged (no new field, no new rule, no `config_agents` migration), but
> `GateSpec::Human { agent, menu }` resolves an `AgentRef` the same way `NodeKind::Agent` does:
> the role's `system_prompt` and activated skills compose the loop gate's question, and its
> `backed_by: human { timeout }` is that gate's SLA. So the "one SLA per role, not per use
> site" cost above is now paid at two sites rather than one, and the three human-backing rules
> `Registry::validate` added at s3 (no declared `tools`/`grants`, a non-empty `system_prompt`, a
> bounded `timeout`) govern a gate role exactly as they govern an agent-node one — they are
> load-time facts about the ROLE, so no use site can opt out of them. Both callers
> go through **one seam, `Executor::human_question_for`** (`executor/human.rs`), which resolves
> the role, asserts the backing and returns `(question, timeout)` — s3's branch and s4's gate
> arm cannot drift on what "the agent's prompt" means. Its SLA half, `human_sla_for`, is split
> out deliberately: a loop gate is re-entered for every iteration on every wake of the run, so
> composing eagerly there would cost N `assemble_prompt_parts` runs and N redaction passes over
> up to `MAX_HUMAN_CONTEXT_BYTES` of iteration output, all discarded by an arm that then pauses.
> **A MODEL-backed role named in a `GateSpec::Human` fails LOUDLY** — the mirror of the refusal
> `drive_agent` gives a human-backed role at an illegal position, and for the same reason:
> silence would let an author believe a person is in the loop while the run quietly decides for
> itself. The seam returns `Err` rather than journaling, because its two callers differ on what
> a failure means (s3 `?`-propagates; s4 turns it into a `NodeFailed` that fails the `Loop`).
>
> **AG-15 (#90) — engine-enforced agent tool policy and escalation.** Four `AgentDefinition`
> fields, each `#[serde(default)]` and skipped when unused on serialize, so every existing
> registry and `config_agents` row loads and re-serializes byte-identically, and a run that
> uses none of them journals exactly what it did before. Frontmatter:
> `tool_limits: [shell=3]`, `confirm_tools: [deploy]`, `confirm_timeout: 2h`,
> `escalate_to: legal-lead` — every present-but-malformed spelling is a loud
> `FrontmatterParse`. `Registry::validate` rejects, at load: a ceiling or confirmation on a
> tool the agent does not list (it could never fire), a ceiling of 0 (remove the tool
> instead), a `confirm_timeout` with no `confirm_tools` or outside `(0, MAX_AWAIT_SIGNAL_TIMEOUT]`,
> and an `escalate_to` that cannot happen — on a model-backed agent or a human one with no
> `timeout`, to itself, to a missing or model-backed agent, or round a cycle (reported in name
> order so the message is stable).
>
> - **Call ceiling** (`tool_limits`): once the model has asked for a tool N times in ONE agent
>   invocation (one ReAct loop — an `Agent` node, a `Map` child, a `Loop` iteration's body),
>   every further call is refused with a terse Pure `{"error":"call_limit_reached"}` fed back
>   to the model, exactly like an ungranted tool. **What counts is every call REQUESTED**, in
>   transcript order, including ones denied by a grant, refused at confirmation or refused by
>   the ceiling itself. The count is rebuilt on every drive from the memoized turns, so it is
>   a function of the journal — a fresh worker resuming the run sees the same count. The scope
>   is the invocation, not the run, because a run-wide count would race between concurrently
>   driven `Map` children and decide differently on a resume.
> - **Confirm-before-run** (`confirm_tools`, `confirm_timeout`): each call of a listed tool —
>   after the s1 permission gate, the ceiling and the workspace jail, so nobody is asked to
>   approve a call that would be refused anyway — journals `ToolConfirmAwaited` (redacted
>   arguments, absolute deadline) and pauses the run (`RunPaused{resume_after: deadline}`).
>   Nothing runs, not even a Mutation's `EffectIntent`, until `ToolConfirmDecided{approved:
>   true}` is folded inside the deadline; a rejection, an expiry (checked BEFORE the decision
>   is read, the `HumanGate` ordering) or arguments over `MAX_HUMAN_TEXT_BYTES` become a terse
>   Pure `{"error":"not_confirmed"}` for the model. Unlike a gate, a refusal does not fail the
>   node: the model is told and carries on. The pause reason names the tool, the node and the
>   call's effect id — the key an operator answers with. **An approval is never re-judged once
>   it has been acted on:** a call with a standing `EffectIntent` (journaled only after an
>   approval) is IN DOUBT, and a resume sends it straight to the §7.3 reconcile — even past the
>   deadline or after a later corrective rejection — instead of recording `not_confirmed` over a
>   side effect that may already have happened.
> - **Escalation** (`escalate_to`, human-backed agents only): when the asked agent's SLA
>   expires unanswered, the SAME journaled question is handed to the escalation agent on ITS
>   OWN SLA from that instant (`AgentEscalated`), and the run pauses on that deadline. Chains
>   are followed one hop per wake; only the last agent in the chain expiring fails the node,
>   naming the walk. The answer is the usual `AgentAnswered` (read before any expiry, so
>   escalation never pre-empts an answer that landed). Applies to a top-level `Agent` node
>   only: a `GateSpec::Human` loop gate does not escalate, and its expiry failure says so when
>   its role declares `escalate_to`.
>
> **Hooks:** the new events fire AG-2's HITL hooks — `on_tool_confirm_awaited`,
> `on_tool_confirm_decided` and `on_agent_escalated`, once per real occurrence and never on a
> resumed replay; see [hooks](hooks.md#confirm-before-run-and-escalation-hooks-ag-2--ag-15).
>
> **Carry-forwards:** who may answer a confirmation or an escalated question is `torii`'s
> (torii#47) — `actor` is attribution only; a stale `Observation` re-read of an already
> APPROVED confirm tool past its confirm deadline is refused rather than re-read (the expiry is
> checked before the decision for every live pass).

Externally-configured **agents** (md+frontmatter: name, area, kind, chain(s),
tools, skills, subagents, system-prompt body), **skills** (injectable
instruction modules), and **tools** (executable capabilities with an effect
class + permissions). The agent runtime assembles the prompt, resolves the
role→chain, calls the gateway, and runs a ReAct/tool loop. It does **not**
budget that prompt to a window any more — since SP-7a the fit question belongs
to the gateway's selection pipeline, which can ask it of a real candidate
instead of guessing against the chain's smallest member.

## Scenarios

```gherkin
Feature: Agent runtime
  Scenario: An agent's chain is resolved from its role/kind
    Given a coding-planner agent with chain "plan.frontier"
    Then its model calls route through the plan.frontier chain

  Scenario: Skills are composed into the system prompt
    Given an agent listing skills [clean-code, security-compliance]
    Then those skill modules appear in the assembled system prompt

  Scenario: The runtime executes tool calls the gateway returned
    Given the model returns a tool call for "fs.read"
    Then the orchestrator executes fs.read (the gateway does not) and feeds the result back

  # Rewritten by SP-7a. It used to read "Prompt is budgeted to the smallest model in
  # the chain / Given a chain whose smallest model has a 32k context window / Then
  # prompt assembly fits within 32k". That scenario described the behaviour SP-7a
  # DELETED: the chain minimum is not a fact about any candidate, so budgeting to it
  # refused prompts the chain's larger models could serve. Both replacements below are
  # executable, unlike the line they replace — see
  # gateway::selection::a_chain_serves_a_prompt_only_its_larger_model_can_hold and
  # gateway::engine::tests::a_request_over_every_window_is_all_gated_with_the_numbers.
  Scenario: A chain serves a prompt only its larger model can hold
    Given a chain [big 128k, small 8k] and a request estimated at 20k input tokens
    Then the gateway's ContextWindowGate skips "small" and selects "big"

  Scenario: A prompt over EVERY candidate's window is refused by the GATEWAY
    Given the same chain and a request estimated at 200k input tokens
    Then selection admits nothing and the caller gets an AllGated naming each
      candidate's own window, the estimate that exceeded it, and the remedy
      UseLargerContextWindow — distinct from RaiseBudget, because spending more
      at the same model cannot make its window bigger

  # Added by SP-7b. The scenario above is still exactly what the GATEWAY does with a
  # request no candidate can hold; what changed is that an agent turn no longer arrives
  # there. The orchestrator cuts first, and only hands the gateway a prompt it could not
  # cut. See executor::tests::an_over_window_agent_turn_is_budgeted_and_dispatched,
  # ::oversized_dependency_context_halts_over_budget_never_truncates and
  # ::an_over_window_agent_prompt_pauses_the_run_with_the_gateways_diagnosis — one test
  # per branch below.
  Scenario: An over-window AGENT turn is cut to fit and dispatched
    Given an agent whose dependency context pushes its prompt past every window
    Then the "## Context" half is bounded to max_context_window(chain), whole tool
      schemas are dropped from the end of the activation order to make room, and the
      turn is DISPATCHED — disclosed by a truncation marker in the prompt, a
      ContextBudgeted journal row, an additive context_budgeted key on the output,
      and an operator warn

  Scenario: A cut that would retain almost nothing is refused instead
    Given the same agent and a dependency context so large that no cut fitting the
      window retains 25% of it
    Then the run PAUSES recoverably with a reason prefixed "context budget: ", no
      provider is called, and the node produces no output

  Scenario: A prompt no cut can fit is still the gateway's refusal
    Given an agent whose own system_prompt alone exceeds every candidate's window
    Then the orchestrator budgets nothing — the authored half is never cut — and the
      un-cut prompt goes to selection for the AllGated diagnosis above
```

## Slice 2 (implemented)

- An in-memory **registry** (`AgentDefinition` / `SkillDef` / `ToolSpec`) with a
  md+frontmatter-subset parser (`from_frontmatter`) and `Registry::validate`
  (dangling agent/skill/tool refs are a loud load-time error).
- **Prompt assembly** (`assemble_prompt`: system-prompt body + each listed
  skill's body, in order). As shipped in this slice it carried **per-turn window
  budgeting** (`over_budget`) — halt-loud when a turn's estimate exceeded the chain's
  SMALLEST context window. **SP-7a removed that**: the chain minimum is not a fact about
  any candidate, so a `[128k, 8k]` chain refused prompts the primary would have served.
  The question is now asked per candidate by the gateway's `ContextWindowGate`
  (`crates/gateway/src/gates/context_window.rs`), which skips the candidates that cannot
  hold the request and only fails when none can. **SP-7b then made the none-can case a
  DEGRADATION rather than a refusal** (`plan_budget` + `PromptParts::join_bounded`): the
  `## Context` half is cut to fit `max_context_window(chain)` and the turn is dispatched,
  with the byte budget journaled before dispatch so every later drive reproduces the same
  cut. Still no *silent* truncation — the cut is disclosed on four channels, the authored
  half is never cut, and a cut retaining under 25% of the requested dependency bytes is
  refused as a force-wakeable pause instead.
- A **Pure-only tool runtime** (`Tool` / `ToolRegistry` + the demo `calc` tool);
  Observation/Mutation tools are rejected loud (`ToolEffectDeferred`), never
  silently skipped or run early.
- `NodeKind::Agent`, driving a durable **ReAct loop** (`drive_agent`) where each
  turn's model call is a Pure `ModelCall` effect and each Pure tool call is its
  own Pure effect — so resume-without-re-spend (the durable-executor spine)
  extends into the loop, not just the top-level graph.

**Deferred:** Observation/Mutation tools + TTL/two-phase/reconcile (slice 4);
a filesystem directory loader for the registry; a SEMANTIC summarize/select
budgeting strategy (SP-7b shipped the positional one — an over-window turn's
context is cut to fit the chain's largest window, per-dependency prefixes with
markers; choosing or summarizing what to keep, and compacting the TRANSCRIPT
rather than the `## Context` half, are still open);
blackboard/shared-context, `Map` fan-out, subagents, per-phase chains, and
streaming (slice 3+).

Source: `crates/orchestrator/src/agent/*` + `executor.rs` (`drive_agent`).

## Notes

- Tool execution + permissions are the orchestrator's job — the gateway only returns `tool_calls` (see [inference/tool-calling](../inference/tool-calling.md)).
