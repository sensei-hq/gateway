# Upgrading

Re-pin the gateway git dependency when moving between release tags. Sections are
**newest-first** — apply the one(s) that span your current tag → your target tag. The
routing call path (build a request, `gateway.execute(&req).await`, read
`InferenceResponse`) stays source-compatible across every step below; each section
lists only what you must touch.

## 0.16.x → 0.17.0 (unreleased)

Not tagged yet. gh#239, gh#240 and gh#241 ship together as one release, so this is the
only section for all three: each issue lists what you must touch under its own heading.

### Request checks (foundation for all three)

| Area | Change | Action |
|---|---|---|
| Payload and capability | **Behaviour change.** A request whose `payload` is not the kind its `capability` takes (an `embed` payload under `TextChat`, say) is refused with `GatewayError::InvalidRequest` by `execute` and `execute_stream`, before selection. It used to be tried on every candidate and end in `AllAttemptsFailed { retryable: true }`, or in a stream that opened and finished with `Error { code: "provider_error" }`, and each try counted against the candidate's circuit breaker | none for a well-formed request. If you retried on `AllAttemptsFailed` or matched the "expected … payload for this capability" text, stop: `InvalidRequest` is not retryable. A service that builds the request from caller input should answer it with a 4xx |

### gh#239 — structured output

### gh#240 — BYOK caller credentials

| Area | Change | Action |
|---|---|---|
| Async-job adapters (`replicate`, `kling`, `fal`, `runway`, `luma`, and `flux` polls) | **Behaviour change.** A refused submit, poll or (fal) result fetch is mapped like every other adapter's: 401 is `GatewayError::Authentication`, 429 is `RateLimit` carrying `Retry-After`, any other code is `ProviderError` carrying its status. Submits used to return `ProviderError { status: Some(code) }` for every code and polls `ProviderError { status: None }`. That is what a caller of the adapter traits, or of `cloud_providers::base::{post_json_bearer, get_json_bearer}`, gets. `gateway.execute` never returns one attempt's error; it now treats these as it does elsewhere: a 401 locks the endpoint and skips that router's remaining candidates (`TokenExpired`, with no lock, on a bearer-marked router), a 429 writes a timed lock and falls over whatever `fallback_triggers` holds, and a 402 or 403 on a poll locks. When no other candidate serves the request it ends in `AllGated` (wire code `all_gated`) where it ended in `AllAttemptsFailed { retryable: true }` (wire code `all_attempts_failed`): with `human_action: RotateCredential` and no `resume_after` after a 401, and with `resume_after` from `Retry-After` after a 429. A bearer-marked router's 401 still ends in `AllAttemptsFailed`. Circuit breaker: a 401 or 429 counts as a failure, on a poll as before and on a submit for the first time (a 4xx `ProviderError` casts no vote, and that is what they were); any other 4xx on a poll (400, 402, 403, 404, …) no longer counts | if you call `gateway.execute` for image or video and retried on `AllAttemptsFailed { retryable: true }`, handle `AllGated` as for any other adapter: `is_retryable()` is false for it, so wait until `resume_after` when it is set, and when only `human_action` is set stop, fix the key (or top up) and lift the lock with `Gateway::clear_lockout`. A wire consumer switches on `all_gated` where it saw `all_attempts_failed`. If you call the adapters or the `base` helpers directly and matched `ProviderError { status: Some(401) }` or `Some(429)`, match `Authentication` and `RateLimit` (codes `authentication` / `rate_limit` if you put them on the wire yourself); `Authentication` is not retryable. If you read `status: None` as "the poll failed", read the status: `None` is now only a job that ended in a failure state or a body that did not parse. If you alert on breaker state, expect a run of 401s or 429s on submits to count toward the threshold |
| Async-job polls under a 429 | **Behaviour change.** A 429 on a status poll, or on fal's result fetch, is waited out: the adapter waits for `Retry-After` (never less than the poll interval) and asks again, inside the router's `timeout_ms`. It returns `RateLimit` only when that wait does not fit in what is left of `timeout_ms`, and a poll throttled until then ends as that `RateLimit`, not as `Timeout`. The job was accepted and is billed, and a `RateLimit` makes the gateway start it again on the next candidate. Any other refused poll (401, 402, 403, 5xx) still ends the job on the first answer; the provider is not asked to cancel it, and the next candidate submits it again. `cloud_providers::async_job::poll_until_complete` does this for every caller, and `async_job::retry_while_throttled` is new | none for the shipped adapters. `timeout_ms` is the longest a throttled job is waited for, so set it to what a job may take. In an adapter of your own on `poll_until_complete`, a status closure that returns `RateLimit` is now asked again, so return another error if the throttle must end the job, and wrap a request that follows the poll (a result fetch) in `retry_while_throttled` |
| `execute_stream` on a bearer-marked router (`RouterConfig.bearer_token` set) | **Behaviour change.** Two things `execute` already did now hold on a stream. An entry in `InferenceRequest.credentials` for that router is sent as the bearer: it used to be written to `api_key`, which an adapter reads after `bearer_token`, so the stream went out on the operator's bearer and the caller's credential was never sent. And a 401 before the first chunk is `TokenExpired`: the stream ends in `Error { code: "token_expired" }`, with no lock and no switch to another candidate. It used to lock the endpoint until `Gateway::clear_lockout`, skip that router's other candidates, and switch to the next router or end in `Error { code: "all_gated" }`. A router with no `bearer_token` streams as before. A 401 carried by a chunk after the stream has started still ends it in `Error { code: "authentication" }` and locks the endpoint | none if no router of yours sets `bearer_token`. Otherwise handle `token_expired` on a stream as you do `GatewayError::TokenExpired` from `execute`: refresh the bearer and call again, and do not wait for another router to serve the stream after a 401. If you send `credentials` for that router on a stream, it is now that credential the provider sees, so send one the provider accepts as a bearer. An endpoint an earlier streamed 401 locked stays locked until `Gateway::clear_lockout` |
| An adapter of your own, on an attempt that carries `InferenceRequest.credentials` for its router | **Behaviour change.** The `RouterConfig` the adapter is called with for that attempt, on `execute` and `execute_stream`, holds the caller's credential and none of the operator's key slots: `api_key_env` is `None`, and on a bearer-marked router, where the caller's value is in `bearer_token`, `api_key` is `None` too. Those slots used to keep what the operator configured. The router's own config is not changed, and an attempt with no entry for its router is handed it as it stands. `RouterConfig.headers` are passed as configured, so a credential kept in a router's `headers` is still sent on a caller's attempt | none for the shipped adapters: they read the slots through `cloud_providers::base::resolve_api_key` and send what they sent before. In an adapter of your own, read the key that way, or in its order (`bearer_token`, then `api_key`, then `api_key_env`). One that reads `config.api_key` or `config.api_key_env` directly, to send a second key or to choose a mode, finds `None` on a caller's attempt |

### gh#241 — cost attribution and caller caps

| Area | Change | Action |
|---|---|---|
| `chain` + `model` | **Breaking (behaviour, not source).** A request that sets both and no `router` is refused with `GatewayError::InvalidRequest` by `execute` and `execute_stream`, before selection and before any provider call. It used to walk the chain, price and record the chain's candidate, and send `request.model` to the provider. With a `router` the request is a direct `router` + `model` call, as before, and the chain is not read | send one of the two shapes that select something: the `chain` alone (with `routing.only.models` to keep it to some of its models), or `router` + `model` for a direct call. Do not just drop `chain` and keep `model`: a `model` with no `router` is not served, it selects nothing and ends in `NoCandidates` (router not found). A service that forwards caller-supplied `chain` and `model` fields should reject the pair itself with a 4xx: `InvalidRequest` is the caller's mistake, not a provider fault |
| `chain` + `model` as a pass-through | a request that named a chain only to reach its router, and a `model` the chain does not list so that id would be sent to the provider (a local runtime serving whichever model the user picked, say), relied on `request.model` being forwarded unchecked. Nothing forwards it now: the provider is only ever asked for a selected candidate's `api_model_id` | `routing.only.models` does not replace this. It filters the chain's own entries, so a model the chain does not list leaves no candidates. Register every model a caller may pick in `GatewayConfig.models`, then either send `router` + `model` as a direct call (the model must be in the registry, or the pair is skipped as `ModelNotFound`), or give the chain an entry per model and send the chain with `routing.only.models` naming the one wanted |
| Direct requests | the provider is asked for the model's resolved `api_model_id` (`ModelConfig.api_model_id`, else the registry id) instead of the registry id in `request.model`. `InferenceResponse.model` still reports the registry id | none when `api_model_id` is unset or equals the id. If a direct call only worked because the registry id reached the provider, correct that model's `api_model_id` |

| `InferenceResponse.attribution` | **Breaking (source).** Every response now carries `attribution: Option<Box<Attribution>>` (the call's itemized bill: `call_id`, `cost_basis`, `charged_usd_micros`, `credential_source`, priced `cost` when known). Exhaustive `InferenceResponse` literals must add the field | add `attribution: None` to literals you build by hand; read it to debit by `call_id` |
| `StreamEvent::Done` / `Error` | **Breaking (source).** `Done` lost its `tokens` and `cost` fields and gained `attribution`; `Error` gained `attribution`. A usage-less streamed success now reports `usage: None` on the assembled response instead of zeros | read tokens/cost from `attribution.usage` / `attribution.cost`; handle `attribution: None` on an `Error` that never reached a provider |
| Exhaustion errors | **Breaking (source).** `AllAttemptsFailed` gains `attribution` (the failed call's, when a row was built); `AllGated` gains `attempts_detail` and `attribution`. Patterns and constructors must add the fields | add the fields to patterns/constructors; read `attribution` to tell a billed failure from an unbilled one |
| `QuotaExceeded` / `InputRejected` | **Breaking (source).** `QuotaExceeded` gains `subject` (the key refused — a caller id for caller caps) and `requested` (the delta refused, including a dollar hold). `InputRejected` gains `usage: Option<TokenUsage>`, so a rejected-but-billed candidate reports its usage | add the fields (`usage: None` on `InputRejected` constructors); use `subject`/`requested` to tell a subject cap from a caller cap, and a hold refusal from exhaustion |
| New error variants | **Breaking (source).** `GatewayError::WorkflowAborted { source, served_attributions }` (a consensus/purpose failure after paid legs, naming them) and `HumanAction::DeclarePricing` (an `AllGated` whose remedy is declaring a price) join exhaustive matches. `WorkflowAborted::is_retryable` delegates to its source | add arms; on `WorkflowAborted`, reconcile the named legs before retrying the workflow |
| `AuthContext.caller` | **Breaking (source).** `AuthContext` gains `caller: Option<CallerCaps>` — per-caller metering key + limits, folded and reserved alongside the tier quota. Literals must add the field (there is no constructor helper) | add `caller: None` to literals; set `Some(CallerCaps { id, limits })` to charge a caller their own key in addition to the subject |
| `InferenceCall` rows / SQL | **Breaking (source + schema).** Rows gain `cost_basis`, `charged_usd_micros`, `caller_id`, `reservations`. `UsageTotals.cost_usd_millis` is renamed `cost_usd_micros`; the aggregate is now the sum of each row's charged micros, with `ceil(cost_usd * 1e6)` only for rows written before the column existed | add the fields (SQL: nullable `cost_basis`, `charged_usd_micros`, `caller_id`); sum `coalesce(charged_usd_micros, ceil(cost_usd * 1e6))` |
| Dollar / caller caps on a soft store | **Breaking (behaviour).** A `cost_usd_millis` limit on the subject, or any per-caller limit, now refuses to engage unless the store holds reservations atomically: `Gateway::try_new_with_store` rejects the pairing at build, and requests fail closed with `InvalidConfig`. Previously such limits were soft-checked after spend | implement the hard-cap contract, return `true` from `enforces_hard_caps`, and run `gateway::store_conformance` (feature `conformance`) against your store before enabling dollar or caller caps |
| `ModelPricing.cache_write_per_1k` | **Breaking (source).** `ModelPricing` gains `cache_write_per_1k: Option<f64>` (cache-write pricing; `None` = cache writes unpriced, as before) | add `cache_write_per_1k: None` to literals |
| Behaviour notes | Dollar holds before dispatch (unpriced candidates skipped `UnpricedUnderCostCap`; nothing priced left ends `AllGated`/`DeclarePricing`), flat-priced calls costed with no usage, `Presumed` charges for timeouts/mid-stream faults/abandonment, reservations not committed when the row write fails, workflow legs inheriting the caller, and streamed agent failure text reading `all N attempts failed: …` | read the `### Behaviour changes` block in the changelog for the full list before re-pinning |

## 0.12.x → 0.14.0 (System One decisions in the executor)

The routing call path is unchanged. This is an orchestrator-crate addition plus one
**breaking** trait method, and one additive routing field that is source-breaking only for
exhaustive struct literals. Everything here shipped in 0.13.0 except `ChoiceOrder.kind` and
`ChoiceOrderKind`, which arrived in 0.14.0.

| Area | Change | Action |
|---|---|---|
| `ModelDispatch` | new **required** `choose(&ChoiceQuestion, Option<&str>, Option<&ChoiceOrder>) -> Result<ChoiceAnswer, OrchestratorError>` — one metered System One **choice** decision (state + instruction + option menu → the winning key), plus the measured order it may run under. The executor's `SelectorDispatch` implements it through the same `dispatch_metered` chokepoint as `complete`: budget gate, live meter, durable `EffectRecorded` under `"{expand}/__select__"`, and memo replay | custom `ModelDispatch` impls must add the method; a text-only dispatcher should return an `Err` that names the limitation rather than pretend to decide. An implementor must APPLY `order` or fail — answering without it silently discards the caller's evidence |
| Port types | `orchestrator_core::{ChoiceQuestion, ChoiceOption, ChoiceAnswer}` (re-exported at the crate root). Only the `choice` question shape is exposed — `noul` / `score` have no consumer yet | use them to build a question; `ChoiceAnswer.confidence` is concentration, not correctness |
| `ChoiceOrder` / `ChoiceRef` | new `orchestrator_core` types carrying a preference over the models a decision may run on (`category`, best-first `preferred` refs, `artifact`/`revision`/`generated_at` provenance, and a `kind`). The kernel-free mirror of `kernel::Ranking` — `orchestrator-core` depends on no gateway crate. `SelectorDispatch::choose` translates it by kind: `ChoiceOrderKind::Measured` → `RoutingPreferences::ranking` (a claim with provenance), `ChoiceOrderKind::Policy` → `RoutingPreferences::order` (an authored sequence, for a tie broken by a rule — nothing measured it, so nothing in the trace may say so). It orders survivors only: a gated or dead model stays skipped. `None` is byte-identical to before, including in the memo key | pass `Some(&order)` from a ranking-aware selector and set `kind` honestly; never reconstruct an order inside a dispatcher |
| `orchestrator` exports | new `DecisionPlannerSelector` — the planner choice asked as a typed choice over the candidate menu — and `DecisionPlannerSelector::with_order(Option<ChoiceOrder>)`, which sends a measured ranking with every decision it makes. `LlmPlannerSelector` is unchanged, so a chat chain keeps working | where a decision model is available, wire `DecisionPlannerSelector::new(registry, "<Decision chain>")` in place of the text selector; add `.with_order(...)` once you have a ranking, and `with_order(None)` when a resolver is unavailable |
| Expand failures | `NodeFailed` messages raised by an `Expand` now pass the configured `Redactor` before the durable write — the same rule gates and model output already followed. This includes the selector's `non-candidate` refusal, which quotes the model's answer | none; a secret-shaped answer now journals as `[REDACTED]` |
| `RoutingPreferences` | new optional `ranking: Option<Ranking>` — a **measured** try-order with provenance (`category`, `preferred` refs, `source`). Applied by the same stable re-rank as `order`, after the strategy; it never filters and never resurrects a gated candidate. `None` is the previous behaviour, byte for byte. Sending `ranking` **and** `order` is `InvalidRequest` | add `..Default::default()` to exhaustive `RoutingPreferences` literals; send one ordering, not two |
| `RoutingDecision` | new optional `ranking: Option<RankingApplied>` — `category`, `source`, `matched` (refs an admitted candidate answered) and `unmatched` (refs nobody answered) | add `ranking: None` to exhaustive literals; read it to explain why a call ordered as it did |

## 0.11.x → 0.12.0 (SP-DEC-3 — Laya System One, `InputRejected`)

**Breaking:** `GatewayError` is not `#[non_exhaustive]` and gains a variant, so exhaustive
matches (including torii's) must add an arm. The routing call path is otherwise unchanged.

| Area | Change | Action |
|---|---|---|
| `GatewayError` | new variant `InputRejected { adapter, message }` — "this candidate cannot serve this request's input; the endpoint is healthy"; stream error code `"input_rejected"` | add an arm to any exhaustive `match` |
| Engine fallback | `InputRejected` falls back **whatever `fallback_triggers` holds, even empty**; it is never retryable (`with_max_transient_attempts` never repeats it) and never recorded by the circuit breaker, lockout, cooldown or performance recorders. Neutral to `AllGated`: a chain whose other candidates are gated still pauses on those gates; only rejections give `AllAttemptsFailed { retryable: false }`; beside a hard failure the exhaustion stays retryable | none; do not add a trigger for it, and do not expect it to count toward the breaker |
| Facade (`FacadeBuilder::build`) | auto-registers `laya` (`SystemOneAdapter`, decision-only) for a local `laya-coreml-serve` | if you registered your own decision adapter under `laya`, it is now replaced; rename yours |
| Image refusals | id `laya`: a decision with `images` fails before sending; an unrecognisable image (not PNG / JPEG / WebP / GIF) on every data-URL host (`SystemOneAdapter`, `CloudflareAdapter`) — both are `InputRejected` (the latter was a `ProviderError` in 0.11) | callers that matched `ProviderError` for these must match `InputRejected`; route image decisions to a vision-capable host |
| Truncation | `SystemOneAdapter`, `OllamaAdapter`, `CloudflareAdapter` (every decision host): a 200 whose `usage.truncated` is `true` is an `InputRejected` (status-less), not a success; a `truncated` that is present but not a bool (e.g. `null`) fails the parse as a `ProviderError`. Only Laya sends the field today | none; the chain falls back without any trigger. A call truncated on a hosted provider was dispatched but is not metered (no usage on `InputRejected`) |
| Collapsed options | every decision host: a 200 whose `usage.options` has an entry with `distinct < total` is an `InputRejected`. Only Laya sends it | use fewer or shorter options |
| Laya head budget (D6) | id `laya` only, before sending: a question whose estimated head (`<type> question: <instructions>` + options) exceeds the checkpoint budget (`english` 192 tokens; `multilingual` / `typed-decisions` 256; any other name 192, after Laya's aliases; the bundle id `convaiinnovations/laya` gets 192), or whose options exceed `budget - 16`, is an `InputRejected`. The estimate is conservative: about 1.7x high on English (about 300 instruction chars fit on `english`), with margins of 2 tokens per option and 1 on the head, 2-7x on non-Latin scripts | shorten instructions/options or chain a second decision router. A `LAYA_EXTRA_MODELS` checkpoint with `head_max_len` below 192 is not known and can still be cut silently |
| Laya re-routed checkpoint (D7) | Laya auto-routes an unknown model name and answers 200; a response whose `routing.model` differs from the requested model (both canonicalised) is now a `ProviderError` naming both. The check runs first (a response both re-routed and truncated is this `ProviderError`); the bundle id skips it | fix a misspelled `api_model_id`; valid names are `english`, `multilingual`, `typed-decisions`, their aliases, the `convaiinnovations/laya-*` ids, or the server's `LAYA_EXTRA_MODELS` keys (`/health` `loaded` shows only resident checkpoints) |
| Laya 413 / 422 | still `ProviderError` (too many questions/options; CoreML caps at 32 options), so they count toward the breaker | none |
| Security | `laya-coreml-serve` defaults to `LAYA_HOST=0.0.0.0` with no auth unless `LAYA_API_KEY` is set | keep `LAYA_HOST=127.0.0.1`, or set a key and the router's `api_key_env` |

## 0.10.x → 0.11.0 (agentic phase 1 — HITL hooks, wake retry, money budget, tool policy)

The routing call path is unchanged. Everything here is in the orchestrator crates; the one
gateway addition is `Gateway::worst_case_pricing`. Several public types gained fields or
variants, so **exhaustive matches and struct literals break** — the table says what to add.

| Area | Change | Action |
|---|---|---|
| `JournalEvent` | new variants `DecisionHookFired { node, decision, effect_id }` (written only when hooks are wired), `MoneyBudgetRaised`, `ToolConfirmAwaited`, `ToolConfirmDecided`, `AgentEscalated`; `RunStarted` gains `money_budget`. `FORMAT_VERSION` stays 1; every new field is serde-defaulted and skipped when unset, so a run that uses none of it journals byte-identically | add arms / `money_budget: None`; readers that decide what a run waits on should ignore `DecisionHookFired`; a reader must upgrade before it loads journals a 0.11 executor wrote |
| `TokenUsage`, `Snapshot` | `TokenUsage.cost_micro_usd`; `Snapshot.spent_micro_usd`, `Snapshot.money_budget_micro_usd` | add the fields to literals, or `..Default::default()` |
| `AgentDefinition` | `tool_limits`, `confirm_tools`, `confirm_timeout`, `escalate_to` (frontmatter keys of the same names); `Registry::validate` rejects malformed policy | add the fields to literals |
| `OrchestratorError` | new `SpendUnrecorded { node, source }`: a paid model call whose spend could not be journaled. `Scheduler` never retries it — the run is filed `Failed` for an operator to reconcile provider-side spend before re-driving | handle the variant in exhaustive matches |
| `OrchestratorHooks` | 12 new HITL callbacks, all with no-op defaults: `on_signal_awaited/received`, `on_gate_awaited/decided`, `on_agent_awaited/answered`, `on_loop_gate_awaited/decided/settled`, `on_tool_confirm_awaited/decided`, `on_agent_escalated` — each fires once per occurrence, never on replay, with redacted arguments | none; implement the ones you observe and wire hooks on every drive |
| `SchedulerStore` | new default methods `begin_wake_attempt` and `record_wake_failed` (+ `WakeAttempt`); `claim_due` reclaims a stale `waking` row only past its lease **and** past its armed retry | durable stores: implement both and the new `claim_due` predicate — the extended `orchestrator_testkit::scheduler()` now fails a store that does not |
| `Scheduler` | a retryable drive error (journal backend / store) backs off with deterministic jitter and stops at `max_attempts` instead of crash-looping; `Scheduler::with_wake_retry(WakeRetryPolicy)` | none (defaults apply); tune if needed |
| Money budget | new `MoneyBudget`, `RunBudget`, `MICRO_USD_PER_USD`, `Executor::run_with_budget`, `Scheduler::submit_with_budget`, `money_spend_of`; `run_budgeted`/`submit_budgeted` unchanged. Under a money cap a model with `pricing: None` is **refused** | give free/local models an explicit zero price on chains a money-capped run uses |
| Tool policy | per-agent call ceilings (`call_limit_reached`), confirm-before-run (`not_confirmed`, pauses on a `tool_confirm:` reason until a `ToolConfirmDecided`), escalation of an expired human-backed question along `escalate_to` | append `ToolConfirmDecided` then `force_wake` to answer a confirmation |
| Planner discovery | `ListAgents`/`ListSkills`/`ListTools`/`ListChains`/`ValidatePlan` are composed per run from the pinned registry | none |
| `orchestrator-testkit` | `journal` round-trips the money fields, the AG-15 events and `DecisionHookFired`; `scheduler` adds the wake-attempt clause | re-run it against your stores |

## 0.9.x → 0.10.0 (torii move, done — the gateway carries no persistence)

**Breaking: crates and a feature are removed.** Persistence belongs to torii (torii
`docs/DECISIONS.md` §11), and it now lives there: tenant-scoped Postgres stores, their schema and
the `torii` operator CLI are in [sensei-hq/torii](https://github.com/sensei-hq/torii). The routing
engine, the executor, the persistence traits, the in-memory stores and the conformance suite are
unchanged.

| Area | Change | Action |
|---|---|---|
| `sensei-torii` (`crates/torii`, binary `torii`) | **removed** | use torii's `crates/cli` (`torii-cli`, binary `torii`): it needs `TORII_TENANT`, and on Postgres its gateway config is torii's catalog (`--gateway-config` only with `TORII_BACKEND=memory`) |
| `orchestrator-store`'s `postgres` feature (`PostgresJournal`, `PostgresContentStore`, `PostgresContextStore`, `PostgresSchedulerStore`, `PostgresConfigSource`, `connect`) | **removed**, with its `test-support` feature and `test_guard` | implement the `orchestrator_core` traits over your database, or use torii's tenant-scoped `PgJournal`/`PgContentStore`/`PgContextStore`/`PgSchedulerStore`/`PgConfigStore`; hold them to `sensei-orchestrator-testkit` |
| `sensei-orchestrator`'s `postgres-tests` feature | **removed** | none — durable cross-process tests run in torii |
| `database/` (the `orchestrator.*` schema) | **removed** | torii's schema is `registry.*` + `runs.*`, per tenant |
| `orchestrator-store` | now the in-memory stores and `FilesystemConfigSource` only; no `sqlx` | none |

## 0.8.x → 0.9.0 (torii move, phase 1 — persistence behind traits)

Groundwork for moving persistence into torii (torii `docs/DECISIONS.md` §11: the gateway is a
library; torii owns persistence). The routing engine is untouched. Changes are confined to the
orchestrator crates and the `torii` CLI.

| Area | Change | Action |
|---|---|---|
| `PostgresConfigSource::store_and_bump` / `store_and_bump_if` | moved from inherent methods onto the new `orchestrator_core::ConfigStore` trait (same signatures and semantics) | add `use orchestrator_core::ConfigStore;` where you call them |
| New: `ConfigStore` | the write side of `ConfigSource` (`store_and_bump`, `store_and_bump_if`); `orchestrator_store::InMemoryConfigStore` implements it, versioned | none |
| New crate: `sensei-orchestrator-testkit` | the store conformance suite — `journal`, `content`, `context`, `scheduler`, `config_store`, each over a trait object | run it against any store you implement |
| New: `Registry::chain_bindings()` | iterates `(area, kind, chain)` | none |
| `torii` boot | now **always** refuses to start when a registry agent, phase or binding names a chain the gateway config lacks, naming each missing id and who names it (previously only `config push` checked, and only when given `--gateway-config`; a mismatch surfaced at run time as a `NodeFailed`) | define the chain, or fix the binding, before upgrading |
| `torii` backend | `TORII_BACKEND=postgres` (default, unchanged: `DATABASE_URL` required) or `memory` (no database; the registry is seeded from `TORII_REGISTRY_DIR`) | none |
| `sensei-torii` library API | `boot::heavy` takes `&dyn GatewayConfigSource` (`FileGatewayConfigSource::new(path)` keeps the old behaviour); `LightDeps` holds trait objects; `EnvConfig` carries a `Backend` instead of a bare database URL; `cmd::config` takes `&dyn ConfigStore` | only if you drive the CLI's library directly |

## 0.7.x → 0.8.0 (SP-DEC-2 — more System One routes)

More System One decision routes: **Cloudflare Workers AI** (`clef`, `clef-flash`) and
**self-hosted** llama.cpp and SGLang servers. No public type changes —
`RouterConfig` / `DecisionRequest` are untouched and the new surface is additive —
but runtime behaviour changes in two places: decision images on the generic adapter, and
error messages from every adapter that parses errors through `base::http_json`.

| Area | Change | Action |
|---|---|---|
| Decision `images` on `SystemOneAdapter` (`openrouter`, `typesafe`, `llamacpp`, `sglang`, any custom id) | now sent as `data:<mime>;base64,…` with the mime sniffed from the magic bytes (PNG / JPEG / WebP / GIF); previously the bare base64 was sent. A value already starting `data:` passes through. An image that is none of the four is a `ProviderError` **before any request is sent** (an `InputRejected` since 0.12.0, which falls back whatever the triggers) | keep passing bare base64; make sure every image is PNG, JPEG, WebP or GIF. If a chain lists `ProviderError` as a trigger, an unrecognisable image falls back instead of reaching the host (from 0.12.0 it falls back regardless) |
| `OllamaAdapter` decision images | unchanged — still bare base64 (Ollama rejects data URLs) | none |
| Error messages | `base::extract_error_message` now also reads a Cloudflare `{errors:[{message}]}` array, a flat `{message}` and a FastAPI `{detail:[{loc,msg}]}` list (a body that matched an older shape yields the same message). It is shared: besides the decision hosts, **every adapter whose non-streaming errors go through `base::http_json`** — the OpenAI-compatible chat/embed core used by `openai` (and ids built on it, e.g. `openrouter`), `ollama`, `grok`, `huggingface` and `together` — now reports the extracted message where it used to report the raw JSON body for those three shapes | re-check anything asserting on the raw JSON text of a provider error |
| Facade (`FacadeBuilder::build`) | now auto-registers `cloudflare` (`CloudflareAdapter`), `llamacpp` and `sglang` (`SystemOneAdapter`), all decision-only | if you registered your own **decision** adapter under one of those ids **before** `build()`, register it **after** instead — `build()` now replaces it. A **chat** adapter under the same id (e.g. an OpenAI-compatible `llamacpp`) is untouched |
| New adapter | `cloud_providers::cloudflare::CloudflareAdapter` (`gateway::adapters::cloudflare`): `new()` / `from_config(&RouterConfig)`; `url = https://api.cloudflare.com/client/v4/accounts/<account_id>/ai`, a Workers AI token (Read + Edit) in `api_key` / `api_key_env` | none unless you want Cloudflare — seed `context_window: 65_536` (it truncates long state silently) |

There is no `vllm` id: vLLM has no upstream `/v1/systemone`. See
[recipes § decision](recipes.md#ask-a-decision-system-one) for Cloudflare and
`llama-server` router configs.

## 0.6.x → 0.7.0 (SP-DEC-1 — decision / System One)

A new **`Decision` capability** (gh#72): typed choice / yes-no / score questions
about one shared `state`, answered with probabilities, over Ollama ≥ 0.35's
`/v1/systemone`, OpenRouter and TypeSafe. The chat/embed call path is
unchanged; the breaks are all *additions to exhaustive public types*.

| Area | Change | Action |
|---|---|---|
| `Capability` | new variant `Decision` | add an arm to any exhaustive `match` (or mirror list — sensei's `gateway_routers`) |
| `Payload` | new variant `Decision { state, questions, images, keep_alive }` | add an arm to any exhaustive `match` |
| `InferenceResponse` | new field `decisions: Option<DecisionAnswers>` | **only if you build the struct literally**: add `decisions: None` |
| `GatewayError` | new variant `InvalidRequest { message }` — terminal, never a fallback trigger, not retryable | add an arm to any exhaustive `match` |
| `AdapterRegistry` / `NoopAdapter` | gain a `decision` map; a custom adapter registering everywhere can add `register_decision` | none unless you want decisions |
| Facade (`FacadeBuilder::build`) | now auto-registers `openrouter` (OpenAI-wire chat + System One decisions) and `typesafe` (decisions only) | if you registered your own adapter under `openrouter` **before** `build()`, register it **after** instead — `build()` now replaces it |
| `OllamaAdapter` | now also registers into the decision map; new `probe_decision_model` | none |

`confidence` on a decision answer measures **probability concentration, not
correctness** — do not surface it as accuracy or gate on it as if it were.

## 0.6.0 → 0.6.1

`sensei-local-providers` now requires `llama-cpp-2 >= 0.1.158` (gh#73): older
versions fail to build against OpenSSL 4 or against the vocab API the adapter
now uses. Run `cargo update -p llama-cpp-2` if your lockfile pins an older one.
No source changes.

## 0.5.1 → 0.6.0 (SP-ROUTE-1 / SP-ROUTE-1.1 / SP-ROUTE-1.2)

Per-request **provider routing preferences** land (`sort` / `only` / `ignore` /
`order`, plus a price-weighted default within equal-priority groups). The call
path is source-compatible: `routing` is `Option` and serde-defaulted, so an
absent field routes and serializes exactly as before.

| Area | Change | Action |
|---|---|---|
| `InferenceRequest` | new field `routing: Option<RoutingPreferences>` | **only if you build the struct literally** (no `Default`): add `routing: None` |
| `InferenceResponse` / `ExecutionTrace` | new field `routing: Option<RoutingDecision>` | same: add `routing: None` to literals |
| `SelectionCriteria` | new field `preferences: Option<RoutingPreferences>` | add `preferences: None` to literals |
| `SelectionResult` | new field `decision: Option<RoutingDecision>` | add `decision: None` to literals |
| `AttemptOutcome` | new fields `duration_ms: u64`, `output_tokens: Option<u32>`, `phase: AttemptPhase` | add all three to literals; a non-streaming attempt is `AttemptPhase::Complete` |
| `ResilienceConfig` | now `#[non_exhaustive]`, and gains `min_samples: u32`, `perf_samples: usize`, `perf_window: Duration` | `let mut c = ResilienceConfig::default();` then assign — **`..Default::default()` does NOT work** (below) |
| `RoutingStrategy` | `order` gains a `ctx` parameter **and** a return type, **and** `fn name()` is now required | three edits per implementor, not one (below) |
| `GatewayError::NoCandidates` | now `{ capability, skipped: Vec<String> }`, and `Display` gained a trailing skipped clause | add `skipped` to any literal / destructuring `match`; re-check anything asserting on the message text |
| Chains with **tied** `priority` | those entries are now load-balanced rather than kept in authoring order | give entries distinct priorities unless you want a pool |
| Mid-stream failures | now count toward the circuit breaker, connection cooldown and model lockout | none, but a repeatedly-failing stream can now gate its endpoint |
| A **failed** attempt | no longer contributes a latency observation (it still casts its verdict) | none — `sort: latency` stops preferring the endpoint that fails fastest |
| Throughput | now output tokens ÷ **total attempt wall time** on both paths | none, unless you read `AttemptOutcome::duration_ms` for `StreamCompleted` — it now means the whole attempt span, not generation time |
| `ModelPricing` (SP-ROUTE-1.1) | a non-finite or **negative** value no longer deserializes — a config **file** carrying one now fails to load | audit your config for negative prices; there is no opt-out (below) |
| `StreamEvent::Done` (SP-ROUTE-1.2) | new field `routing: Option<RoutingDecision>` | add `..` to an exhaustive destructuring, `routing: None` to a literal (below) |
| A **streamed** request (SP-ROUTE-1.2) | is now always metered — the `InferenceCall` write moved above `yield Done` | none in your code; expect **more** `inference_calls` rows than before (below) |
| `InferenceCall::duration_ms` for a **streamed** call (SP-ROUTE-1.2) | now the **total attempt span**, not generation time alone | none to compile; analytics spanning the upgrade sees a one-time step change (below) |

### A config file with a bad price now fails to load — the one breaking change

**This is the only change in this section that can break a deployment that
compiles.** `ModelPricing` is now validated at the deserialization boundary:
`input_per_1k`, `output_per_1k` and `per_request` (when present) must each be
**finite and non-negative**.

Before, this loaded and routed:

```jsonc
// before: accepted silently, and WON the cheapest slot under `sort: price`
{
  "models": {
    "gpt-4o": {
      "id": "gpt-4o",
      "provider": "openai",
      "capabilities": ["text_chat"],
      "context_window": 128000,
      "max_output_tokens": 4096,
      "pricing": { "input_per_1k": -0.005, "output_per_1k": 0.015 }
    }
  }
}
```

Now the load fails, and the error names the field and the value:

```text
input_per_1k must not be negative, got -0.005
```

Fix the number — that is the whole migration:

```jsonc
// after
"pricing": { "input_per_1k": 0.005, "output_per_1k": 0.015 }
```

**Why it is an error rather than a warning.** A price that cannot be compared is
not a price. A `NaN` makes the routing comparator intransitive, which Rust's
`sort_by` *panics* on, and a negative number sorts **first** under `sort: price`
— the cheapest slot won by a figure that is not a cost. Containing that at the
routing layer (which SP-ROUTE-1 did) stops the panic but leaves a
silently-mis-routed model; a load-time rejection is where an operator can act.

**Two values are deliberately still accepted**, so neither looks like an
oversight:

- **`0.0`** — an explicit free price, distinct from `"pricing": null`, and the
  two deliberately tie under `sort: price`.
- **A large finite magnitude** such as `1e300` — any cap would be an invented
  threshold, and a prohibitive price is a legitimate way to park a model at the
  back of a chain.

**If you assemble `ModelPricing` in code** you bypass deserialization, and the
behaviour differs by entry point:

| Entry point | Behaviour |
|---|---|
| `Gateway::try_new` / `try_update_config` / `GatewayBuilder::build` | `GatewayError::InvalidConfig`, listing `model '<id>' has unusable pricing: <reason>` |
| `Facade::build` | **drops** that model, logs at `warn`; **the signature is unchanged** (still `-> Facade`, not `Result`) and construction still succeeds — it simply builds with fewer models |
| `Gateway::new` / `update_config` | unchanged: unchecked by documented design |

A chain entry still naming a dropped model skips as `ModelNotFound`, which
surfaces in the selection diagnostics. The facade **drops** rather than nulling
the price on purpose: `pricing: None` means *free* and free sorts **first**, so
"repairing" a broken price would hand it the cheapest slot.

### `ResilienceConfig` is `#[non_exhaustive]` — `..Default::default()` is not the escape hatch

`#[non_exhaustive]` forbids **every** struct expression outside the defining
crate, functional-update syntax included. An earlier version of this table told
you to build from `..Default::default()`; that does not compile:

```text
error[E0639]: cannot create non-exhaustive struct using struct expression
```

Build the value, then assign:

```rust
use gateway::resilience::ResilienceConfig;

let mut resilience = ResilienceConfig::default();
resilience.min_samples = 5;
let gateway = Gateway::new(config, adapters, cb).with_resilience(resilience);
```

### `RoutingStrategy` changed in three ways, not one

Only relevant if you implement the trait yourself. Before and after:

```rust
// before
fn order(&self, admitted: &mut Vec<SelectedModel>);

// after
fn order(&self, admitted: &mut Vec<SelectedModel>, ctx: &StrategyCtx<'_>) -> OrderingReport;
fn name(&self) -> &'static str;
```

So: **add the `ctx` parameter** (E0050 if you don't), **add the return value**
(E0308 — `OrderingReport::default()` is correct for a strategy that consults no
sample counts and weighs nothing), **and add `name()`**. `ctx` carries the
performance read port, the random source and `min_samples`; `OrderingReport`
carries `degraded` plus the per-candidate weights the trace reports.

`name()` is un-defaulted on purpose: the alternative is a second `match` on
`SortKey` at the trace site, which agrees on the day it is written and then
drifts — and a default would reintroduce the same failure one step along, with a
new strategy silently tracing as whatever the default said. All of these breaks
are right for a pre-1.0 crate.

The **"Mid-stream failures"** row is the one to read twice. A single mid-stream
429 now locks the endpoint for the rate-limit base duration, so on a
single-candidate chain the *next* request returns
`AllGated { resume_after: Some(t) }` rather than a stream — previously it
retried immediately. This was a correctness fix: the streaming path reported a
stream that died halfway as a **success** to every health recorder.

### `StreamEvent::Done` gained a field (SP-ROUTE-1.2)

`Done` now carries the routing explanation, so a streaming caller can ask the
same question a non-streaming one already could:

```rust
// before
Done { model: String, tokens: TokenUsage, cost: f64 }

// after
Done { model: String, tokens: TokenUsage, cost: f64,
       routing: Option<RoutingDecision> }
```

This is a public enum change, so it breaks two shapes and only two:

- **An exhaustive destructuring** — `StreamEvent::Done { model, tokens, cost }`
  is now `E0027` (pattern does not mention field `routing`). Add `..`:

  ```rust
  StreamEvent::Done { model, tokens, cost, .. } => …
  ```

  A pattern that already ends in `..` — `Done { .. }`, `Done { model, .. }` —
  needs nothing.
- **A `Done` literal** you construct yourself (a test double, a re-emitting
  proxy) is now `E0063`. Add `routing: None`, which is what the variant means
  when no strategy ordered anything.

Both were measured across this workspace rather than estimated: of every
`StreamEvent::Done` site, exactly one destructuring and one literal needed an
edit. Expect the same ratio in yours — most matches already end in `..`.

`routing` is the decision the selection **actually produced**, moved onto the
event, not re-derived at the yield site. It is `None` under exactly the same
condition as `InferenceResponse::routing`: a direct router+model request names
its one candidate and orders nothing. See
`docs/features/routing/provider-preferences.md` for how to read a
`RoutingDecision` — in particular that a `null` `reliability` means "unmeasured
*or* not consulted by this strategy", never `0.0`.

### A streamed request is now always metered (SP-ROUTE-1.2)

This is a **billing-correctness fix**, not a code move. The `InferenceCall`
write in the streaming path sat *after* `yield StreamEvent::Done`, and in an
`async_stream` generator, code after a `yield` runs only on the **next poll**.
A consumer that stops polling when it sees the terminal event — which is the
normal shape for an SSE handler — never resumed the generator, so **no metering
row was ever written**. A streamed request was billed only if its caller
happened to over-poll; a non-streaming request always was.

The write now precedes the `yield`, exactly as the health-verdict dispatch
beside it already did.

**Streamed failures are now metered too**, which was a second and separate gap:
neither streaming failure path wrote a row at all — not for any consumer,
however thoroughly it polled — while `execute` wrote a `CallStatus::Failed` row
for the analogous exhaustion. A stream that died mid-generation after the
provider had generated real tokens, and a stream whose every candidate failed at
setup, both recorded nothing. Both now write one `Failed` row ahead of their
terminal `StreamEvent::Error`, mirroring `execute`. The mid-generation row
carries the usage the provider reported before dying, because those tokens are
billed; the setup-exhaustion row carries `output_tokens: None`, exactly as
`execute` does.

**What to expect after upgrading:** more rows in `inference_calls` — across
successes *and* failures — and a spend/usage total for streamed traffic higher
than the pre-upgrade figure, because the pre-upgrade figure was missing calls
that really happened. Anything that counts requests by counting rows will step
up. Nothing is back-filled: rows that were never written cannot be recovered.

If you reconcile gateway metering against a provider invoice, the post-upgrade
numbers are the ones that can agree — with one caveat you should read before
trusting a reconciliation, below.

**Metering is best-effort in latency as well as in success, and the streaming
write is now time-bounded.** A store error is logged at `warn` and never
surfaces to the caller. Because the write sits *ahead* of the terminal event, it
also runs under a **2-second ceiling**: without one, a saturated pool or an
unreachable database would hold the terminal event open indefinitely, and a
consumer with an ordinary per-event timeout would get the full content and then
**no terminal event** — losing the tokens, the cost and the new routing
decision, and cancelling the in-flight write so no row landed either. That would
turn "delivered but unbilled" into "not delivered and unbilled". Exceeding the
ceiling drops the row and logs loudly; there is no knob to raise it, because it
is a liveness guarantee rather than a tuning parameter.

**So an absent row is not proof a call did not happen.** A persistent shortfall
on streamed traffic means your store is too slow to meet the ceiling — grep your
logs for the budget warning before concluding the calls were not made.

### The `duration_ms` discontinuity, accepted deliberately (SP-ROUTE-1.2)

`InferenceCall::duration_ms` for a **streamed** call was measured from the
moment the stream was obtained — generation time only, excluding acquisition —
while `execute` wrote the same column with the whole attempt's wall time. The
`inference_calls` table therefore mixed two different quantities under one name,
with nothing in a row to say which one it carried. Both paths now record the
**total attempt span**.

**The cost of the fix, stated plainly:** streamed rows written *before* this
change carry generation-only durations; streamed rows written *after* carry the
total. Any analytics that spans the upgrade — a p95 latency chart, a
duration-weighted cost model, an SLO computed over `inference_calls` — will see
a **step change** at the boundary, upward, by roughly the acquisition time of
your providers.

**This is deliberate.** It ends an ongoing wrongness at the cost of a one-time
one. Leaving it means every future row stays incomparable with every `execute`
row beside it, forever; taking it means one discontinuity at a known date. The
column is analytics data, not a fence or an idempotency key, so a step change
degrades a chart rather than breaking a mechanism.

**It is not back-filled, and cannot be.** The acquisition span of a call that
already happened was never recorded anywhere, so there is no value to migrate
from — a backfill could only invent one. If you chart this column, annotate your
upgrade date and compare like with like on either side of it. Non-streamed rows
are unaffected: `execute` already recorded the total span and still does.

See `docs/features/routing/provider-preferences.md` for the full surface.

## 0.4.x → 0.5.x

Small breaking change to the **`sensei-vault`** OAuth API (a maintainability refactor —
behaviour is unchanged). `store_oauth` now takes a struct instead of a long positional
list:

| Before | After |
|---|---|
| `Vault::store_oauth(tenant, router, access_token, refresh_token, expires_at_ms, scopes, client_id, actor)` | `Vault::store_oauth(tenant, router, &OAuthCredential { access_token, refresh_token, expires_at_ms, scopes, client_id }, actor)` |
| `TenantKeyCache::store_oauth(…same…)` | `TenantKeyCache::store_oauth(tenant, router, &OAuthCredential { … }, actor)` |
| `VaultStore::store_oauth(tenant, router, sealed, expires_at_ms, scopes, client_id, actor)` | `VaultStore::store_oauth(tenant, router, SealedOAuth { sealed, expires_at_ms, scopes, client_id }, actor)` |

`OAuthCredential` and `SealedOAuth` are re-exported from the crate root. **Action:** if you
implement `VaultStore` (e.g. sensei's own store adapter), update the `store_oauth`
signature; if you only call the vault, update the call sites. Nothing else in the vault
API changed.

## 0.3.x → 0.4.x

Re-pinning from a `v0.3.x` tag to **`v0.4.x`**. This is the release where the workspace
**re-layers**: the old two-crate layout (`gateway` + `gateway-embedded`) becomes five
single-responsibility crates, and the async **provisioning supervisor** + **chain
pruning** + a `ModelNotReady` degradation signal land on top. From **v0.4.1** you can
also collapse to a **single `sensei-gateway` dependency**.

### TL;DR

| Area | Change | Action |
|---|---|---|
| Crate layout | `gateway-embedded` **retired** → split into `local-providers` + `local-engine`; shared types → `kernel`; cloud adapters → `cloud-providers` (behind gateway's `cloud` feature) | re-pin deps + rename `gateway_embedded::…` imports |
| `gateway::…` routing paths | **preserved** via re-exports (`gateway::types`, `gateway::adapters`, `gateway::GatewayError`, `gateway::Gateway`, …) | none |
| `Gateway::execute` / `InferenceResponse` | **unchanged** signature + fields | none |
| `GatewayError` | new terminal variant `ModelNotReady { model, phase }` (enum is **not** `#[non_exhaustive]`) | add a match arm *if you match it exhaustively* |
| Model vocab (`ModelEntry`/`ModelResolver`/…) | moved to `kernel::registry` (also `gateway::registry`) | update import path *if used* |
| Local adapters / resolvers / pull | moved to `local-providers` / `local-engine` (or `gateway::local` in the single-dep form) | update import path *if used* |
| Async provisioning, pruning, facade | **new, opt-in** | adopt if you want them |
| Transitive CVEs | `Cargo.lock` is gitignored | `cargo update` as needed |

Everything on the routing call path compiles and behaves as before once the dependency
rename and the one new error variant are addressed.

### 1. Re-pin the dependency

**v0.3.x (before)** — two crates:
```toml
gateway          = { package = "sensei-gateway", git = "https://github.com/sensei-hq/gateway", tag = "v0.3.1" }
gateway-embedded = { package = "gateway-embedded", git = "https://github.com/sensei-hq/gateway", tag = "v0.3.1" }
```

**v0.4.x (after)** — `gateway-embedded` is gone; use the split crates you need:
```toml
gateway         = { package = "sensei-gateway",         git = "https://github.com/sensei-hq/gateway", tag = "v0.4.1" }
# only if you use local models:
local-engine    = { package = "sensei-local-engine",    git = "https://github.com/sensei-hq/gateway", tag = "v0.4.1", features = ["hf-download", "fastembed"] }
local-providers = { package = "sensei-local-providers", git = "https://github.com/sensei-hq/gateway", tag = "v0.4.1", features = ["fastembed"] }
```

**Or (v0.4.1+) collapse to one dependency** — gateway re-exports the whole local surface
under `gateway::local` and forwards the engine features:
```toml
gateway = { package = "sensei-gateway", git = "https://github.com/sensei-hq/gateway", tag = "v0.4.1",
            features = ["local", "local-fastembed"] }   # + local-llama-cpp / local-ort / local-hf-download
```
Cloud providers ride on the default `cloud` feature; a `--no-default-features` build sheds
the AWS SDK entirely (the kernel split made this possible).

### 2. Rename `gateway_embedded::…` imports

The routing-side `gateway::…` paths are preserved by re-exports, so most code is
untouched. Only the local-inference imports move:

| v0.3.x | v0.4.x (multi-crate) | v0.4.x (single-dep) |
|---|---|---|
| `gateway_embedded::adapters::{LlamaCppAdapter, EmbeddedLlamaAdapter, FastembedAdapter, OrtAdapter}` | `local_providers::adapters::…` | `gateway::local::…` |
| `gateway_embedded::math` | `local_providers::math` | `local_providers::math` |
| `gateway_embedded::registry::{ManagedResolver, OllamaResolver, ExternalResolver, ChainedResolver, HfHubPuller, PullSpec, PullingResolver, …}` | `local_engine::registry::…` | `gateway::local::…` |
| `ModelEntry` / `ModelSource` / `ModelFormat` / `ModelResolver` / `ResolveError` | `kernel::registry::…` | `gateway::registry::…` |

Cloud adapters keep their historical facade path: `gateway::adapters::<provider>` (feature `cloud`).

### 3. Handle the new `ModelNotReady` variant

`kernel::GatewayError` gained a terminal variant for a model that's still provisioning:
```rust
GatewayError::ModelNotReady { model: String, phase: ProvisionPhase }
```
The enum is **not** `#[non_exhaustive]`, so any exhaustive `match` on `GatewayError` must
add an arm. It never triggers fallback; treat it as a retry-later terminal:
```rust
GatewayError::ModelNotReady { model, phase } => {
    // e.g. surface "still provisioning" + the phase; retry once ready
}
```
If you only `?`/propagate errors, no change.

### 4. What's new (all opt-in)

- **Async provisioning supervisor** — `gateway::local::ProvisioningSupervisor` resolves /
  pulls / coldboots / registers local models in the background and streams
  `ProvisionEvent`s. Wire it in with `gateway.with_readiness(Arc::new(supervisor))`; chain
  exhaustion then degrades a still-provisioning model to `ModelNotReady` instead of the
  generic `AllAttemptsFailed`.
- **Chain pruning** — `gateway.prune_unavailable(judge)` drops permanently-unavailable
  chain candidates (disabled/unknown router, unknown model, or a caller `judge` verdict
  like "no API key") and returns a `Vec<ChainWarning>`; provisioning candidates are kept.
- **Facade builder** — `gateway::FacadeBuilder::new(config).plans(…).build().await` composes
  a gateway with cloud providers registered + the supervisor wired, over one shared
  `AdapterRegistry`.
- **`pull_with_progress`** — the HF pull now emits byte progress (bridged to
  `Downloading { done, total }`).

### 5. What did NOT change

- `Gateway::execute(&InferenceRequest) -> Result<InferenceResponse>` — same signature.
- `InferenceResponse`, `RouterConfig`, `GatewayConfig`, `GatewayStore` — unchanged.
- Serde wire format — additive; 0.3 ↔ 0.4 JSON round-trips.

### 6. Verify

```sh
cargo build
cargo test
```

A clean build + green tests means the migration is complete. If you adopted the supervisor,
also exercise the `wait=false` path (fire-and-forget provisioning → `ModelNotReady` while
the model comes up) and confirm your error handling surfaces it.

## 0.2.x → 0.3.x

Re-pinning from a `v0.2.x` tag to **`v0.3.x`**. 0.3.0 bundles the capability-trait refactor,
the Hugging Face adapter + model download, per-call cost + streaming, and
subscription/quota metering. Local inference still ships as the single `gateway-embedded`
crate throughout 0.3.x — the split into `local-providers` + `local-engine` (and the
extraction of shared types into `kernel`) landed in **v0.4.0** (see the section above).

### TL;DR

| Area | Change | Action |
|---|---|---|
| `Gateway::execute` | **Unchanged** signature + `InferenceResponse` fields | none |
| JSON wire format | New fields are `serde(default)` | none — old ↔ new JSON round-trips |
| Adapter registration | `registry.register(adapter)` **kept** (now generic) | none for concrete `Arc<Adapter>` |
| Custom adapters | fat `InferenceAdapter` **removed** → capability traits | required *if you wrote any* |
| `GatewayStore` impls | new required `get_usage_since` | required *if you implement the trait* |
| `InferenceRequest {…}` literals | new `auth` field | add `auth: None` |
| `GatewayConfig {…}` literals | new `constraints` field | add `constraints: Default::default()` |
| Local inference crate | still one `gateway-embedded` crate in 0.3.x (splits in v0.4.0) | none in 0.3.x |
| Transitive CVEs | Cargo.lock is gitignored | `cargo update` (below) |

Everything else is **additive/opt-in** (see the last subsection). The main call path —
build a request, `gateway.execute(&req).await`, read `InferenceResponse` — compiles and
behaves exactly as before once the items above are addressed.

### 1. Re-pin the dependency

```toml
# Cargo.toml
gateway          = { package = "sensei-gateway", git = "https://github.com/sensei-hq/gateway", tag = "v0.3.1" }
# Local inference (only if you use it) — still one crate in 0.3.x:
gateway-embedded = { package = "gateway-embedded", git = "https://github.com/sensei-hq/gateway", tag = "v0.3.1" }
```

Then, because `Cargo.lock` is gitignored in the gateway repo, apply the security updates
locally (3 RUSTSEC advisories fixed during 0.3):

```sh
cargo update -p anyhow -p quinn-proto -p crossbeam-epoch
```

### 2. Adapter registration: `register()` is preserved

Under the hood the registry now has **one map per capability** (`ChatModel`, `EmbedModel`,
`SttModel`, `TtsModel`, `ImageModel`, `VideoModel`) instead of one fat `InferenceAdapter`
map. But `AdapterRegistry::register` is kept as the entry point — it's now generic and
delegates to the adapter's `RegisterInto` impl — so the common call is **unchanged**:

```rust
// 0.2.x AND 0.3.0 — same line:
registry.register(Arc::new(OpenAiAdapter::from_config(&cfg)?)).await;
```

A chat+embed adapter now lands in both capability maps automatically. The only thing that
breaks here is if you stored an adapter as the **fat trait object**
(`Arc<dyn InferenceAdapter>`) — that trait is gone; hold a concrete `Arc<SomeAdapter>` (or
`Arc<dyn ChatModel>` etc.) instead.

Need finer control? The per-capability methods are public too:
`registry.register_chat(a.clone()).await; registry.register_embed(a).await;`.

### 3. Custom adapters (only if you wrote your own)

The fat `InferenceAdapter` trait is removed. A custom adapter now implements `Model` (for
`id()`), the capability trait(s) it supports, and `RegisterInto`:

```rust
use gateway::adapters::{Model, ChatModel, RegisterInto, AdapterRegistry};

impl Model for MyAdapter { fn id(&self) -> &str { "my" } }

#[async_trait::async_trait]
impl ChatModel for MyAdapter {
    async fn chat(&self, cfg: &RouterConfig, req: &ChatRequest)
        -> Result<ChatResponse, GatewayError> { /* … */ }
    async fn chat_stream(&self, cfg: &RouterConfig, req: &ChatRequest)
        -> Result<ChunkStream, GatewayError> { /* … */ }
}

#[async_trait::async_trait]
impl RegisterInto for MyAdapter {
    async fn register_into(self: std::sync::Arc<Self>, reg: &AdapterRegistry) {
        reg.register_chat(self).await;               // + register_embed(...) etc.
    }
}
```

Adapters now take typed capability requests/responses (`ChatRequest`/`ChatResponse`,
`EmbedRequest`/`EmbedResponse`, …) instead of the old fat `InferenceRequest`. The gateway
translates at the boundary, so the **public** `execute` facade is unchanged. See
`docs/design/adapter-capability-traits.md`.

### 4. `GatewayStore` implementations: add `get_usage_since`

If you implement the `GatewayStore` trait (e.g. a Postgres-backed store), add the one new
required method — it aggregates a subject's usage over a window for quota enforcement:

```rust
async fn get_usage_since(&self, subject_id: Uuid, since: DateTime<Utc>)
    -> Result<UsageTotals, GatewayError>;
```

`UsageTotals { requests, input_tokens, output_tokens, total_tokens, cost_usd_millis }` (all
`u64`; dollars are integer milli-USD). Backing SQL:

```sql
SELECT count(*)                        AS requests,
       coalesce(sum(input_tokens),0)   AS input_tokens,
       coalesce(sum(output_tokens),0)  AS output_tokens,
       coalesce(sum(input_tokens+output_tokens),0) AS total_tokens,
       coalesce(sum(round(cost_usd*1000)),0)        AS cost_usd_millis
FROM inference_calls
WHERE subject_id = $1 AND recorded_at >= $2;
```

`InferenceCall` also gained `subject_id: Option<Uuid>` and `tier: Option<String>` (persist
them if you store the row). If you only *call* the store, no change.

Don't need quotas yet? A correct stub is fine — return `UsageTotals::default()`; enforcement
never triggers unless the request carries `auth` **and** the config has matching
`constraints`.

### 5. Struct-literal fields

Two config/request structs gained a field. Both are `serde(default)`, so **anything loaded
from JSON/config is unaffected** — only hand-built struct literals need a fix.

```rust
// InferenceRequest { … } literals:
let req = InferenceRequest { /* …existing… */, budget: None, auth: None };

// GatewayConfig { … } literals:
let cfg = GatewayConfig { routers, models, chains, constraints: Default::default() };
```

### 6. What did NOT change

- `Gateway::execute(&InferenceRequest) -> Result<InferenceResponse>` — same signature.
- `InferenceResponse` — identical fields; reading responses is source-compatible.
- `RouterConfig` — unchanged.
- Serde wire format — new fields serialize only when set, so 0.2 ↔ 0.3 JSON is compatible in
  both directions.

### 7. What you gain in 0.3 (all opt-in, non-breaking)

- **Persistence + burn-rate:** `gateway.with_store(Arc::new(store))` — the engine now records
  every call; `get_spend_since` / `get_usage_since` have data.
- **Streaming:** `gateway.execute_stream(&req).await` → a stream of `StreamEvent`.
- **Hugging Face Inference adapter** (`huggingface`) — OpenAI-compatible router, bearer HF
  token; base URL overridable for Inference Endpoints.
- **HF model download** (`local-engine`, opt-in `hf-download` feature) — pull GGUF/ONNX from
  the HF Hub into the managed store, with an in-`pull` RAM/disk fit guard.
- **Subscription / quota metering** — operator-configured tier limits in
  `GatewayConfig.constraints` + `AuthContext` on `request.auth`; enforced pre-flight as a
  hard stop. See `docs/features/subscription-quota.md`.
- **Accurate per-call cost**, structured failure traces, and hardened config (adapters honor
  `config.headers`/`config.url`; redacting `Debug` on `RouterConfig`).

### 8. Verify

```sh
cargo update -p anyhow -p quinn-proto -p crossbeam-epoch
cargo build
cargo test
```

A clean build + green tests means the migration is complete.
