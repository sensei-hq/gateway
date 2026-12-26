# Changelog — sensei gateway

One entry per workspace release (v0.1.0 … v0.18.0). The workspace version is
tracked in `Cargo.toml`; every crate inherits it, and `site/package.json`
carries its own copy, so bump both together.

## 0.18.0 (2026-12-26) — dependency refresh (dependabot batch)

### Changed

- **Dependency sweep:** all workspace dependencies bumped to current releases
  (tokio, serde, sqlx, reqwest, arrow stack, tracing, rustls stack, and the
  GitHub Actions in CI). No API changes for consumers beyond the entries below.

### Fixed

### Fixed

- **`RouterConfig.plane` (gh#237):** a router can declare its plane (`"local"` for
  on-device engines). Direct-dispatch attempts (no chain entry) now record the
  router's declared plane instead of always recording Cloud; a chain entry's own
  `plane` still wins. Configs without the field parse unchanged (Cloud).

- **Skill frontmatter `activate_semantic` (gh#238):** `activate_semantic: 0.7`
  parses to `Activation::OnSemantic { threshold }`, so semantically activated
  skills round-trip through markdown files. The key is mutually exclusive with
  `activate_on`; out-of-range, non-numeric, non-finite, and list values are loud
  parse errors naming the key.
- **Sandbox hardening (gh#157):** sandboxed children no longer inherit the daemon
  environment (only `PATH` + egress-proxy steering survive); captured output is
  bounded by the new `ResourceCaps::output_bytes` (truncation flagged in the shell
  result); reads are confined on both backends to the workspace + system prefixes
  a binary needs to start + the argv0 file; on Linux a delegated cgroup-v2 root
  adds `memory.max` accounting (explicit `SENSEI_SANDBOX_CGROUP_ROOT` unwritable
  refuses loud; otherwise rlimits-only fallback).
- **Shell crash reconciler + workspace cwd (gh#158):** the `shell` tool writes a
  completion marker per effect (`<base>/.shell-markers/<idempotency_key>.json`);
  register `ShellReconciler` under `"shell"` and an in-doubt resume confirms from
  the marker instead of pausing — still no blind re-run without one. Child cwd is
  now the per-run workspace.

## 0.17.0 (2026-12-18) — #239, #240, #241, #242

### Breaking

- **A request without a `router` may not set both `chain` and `model`** — refused with
  `GatewayError::InvalidRequest` before selection. A direct request now sends the model's
  resolved `api_model_id`, never the registry id from `request.model`.
- **`UsageTotals.cost_usd_millis` is renamed `cost_usd_micros`** and aggregates are the sum
  of each row's `charged_usd_micros` (sub-milli calls now accumulate instead of rounding
  away per call). Self-built `InferenceCall` rows gain `cost_basis`, `charged_usd_micros`,
  `caller_id` and `reservations`; SQL stores add the nullable columns and sum
  `coalesce(charged_usd_micros, ceil(cost_usd * 1e6))`.
- **`InferenceResponse` gains `attribution`** — exhaustive literals must add it.
  `StreamEvent::Done` loses `tokens`/`cost` and gains `attribution`; `StreamEvent::Error`
  gains `attribution`.
- **`AllAttemptsFailed` gains `attribution`; `AllGated` gains `attempts_detail` and
  `attribution`** — patterns and constructors must add the fields.
- **`QuotaExceeded` gains `subject` and `requested`** (the key refused and the delta
  refused). **`InputRejected` gains `usage`** (`None` on constructors).
- **New error surface:** `GatewayError::WorkflowAborted { source, served_attributions }`
  and `HumanAction::DeclarePricing` — exhaustive matches must add arms.
- **`AuthContext` gains `caller`** (`Option<CallerCaps>`) — literals must add `caller`.
- **`ModelPricing` gains `cache_write_per_1k`** — literals must add it (`None`).
- **Dollar caps and per-caller caps refuse to engage on a store that does not hold
  reservations**: `Gateway::try_new_with_store` rejects the pairing at build and every
  request fails closed (`InvalidConfig`) until the store returns `true` from
  `enforces_hard_caps` (the hard-cap contract; `gateway::store_conformance` checks it).

### Behaviour changes

- Dollar caps hold before dispatch (the dearest candidate's worst case), skip unpriced
  candidates, and are refused on a store that does not enforce hard caps.
- Flat-priced calls report a cost without usage.
- A usage-less streamed success records `None` tokens instead of `Some(0)`. A token-priced
  model with a `per_request` fee whose stream reports no usage records `cost_usd: 0.0` with
  `cost_basis: unmetered` instead of the fee.
- A mid-stream failure, a timeout and an abandoned call are `Presumed` and charged the
  candidate's presumption against dollar caps.
- Cache writes are priced (`cache_write_per_1k`). Gemini `output_tokens` includes thinking.
  Streamed Anthropic usage includes input tokens.
- Reservations are not committed when the row write fails. A row ends the holds it names.
- Consensus and purpose legs inherit the caller. A `QuotaExceeded` or `InvalidRequest` from
  a leg aborts the consensus. A failure after a served leg is `WorkflowAborted`.
- A streamed agent turn's failure reason is rendered as `all N attempts failed: …`.
- `ceil_micro` saturates on NaN and negative input.

### Gate, signal and human-turn authorization (#193, engine half of torii#47)

- Approver lists, the run issuer, and identity-checked answers. `AwaitSignal`,
  `HumanGate`, `Agent`, `GateSpec::Human` and `GateSpec::HumanOnce` carry an
  optional `approvers` list: absent is open (any answer accepted, today's
  behavior exactly); present admits only principals matching an entry exactly
  on id and role, plus the run's issuer (by id) — so `Some(vec![])` admits
  only the issuer. `RunStarted.issuer` records who submitted the run
  (`Executor::with_issuer`). The engine-owned `answer_gate` / `answer_signal`
  (+ keyed) / `answer_agent` / `answer_loop_gate` / `answer_loop_once` /
  `answer_tool_confirm` APIs authorize the principal before journaling
  anything — with an optional `Authorizer` port (`with_authorizer`) for
  identity validation — and record the principal's id as `actor`; a refusal
  is `OrchestratorError::NotAuthorized` and appends nothing. Additive only:
  `FORMAT_VERSION` stays 1.
- #193-followup: the journal now records who decided a signal. `SignalReceived`
  and `SignalReceivedKey` carry `actor: Option<String>` (`#[serde(default)]`)
  — `Some(principal-id)` when the answer came through the engine-owned
  `answer_signal` / `answer_signal_key`, `None` for machine or internal
  signals. Old journals without the field load as `None`; `FORMAT_VERSION`
  stays 1.

### Request checks (foundation for #239, #240 and #241)

- **Behaviour change: `execute_stream` refuses a malformed decision payload up front.** A
  `Payload::Decision` that fails `validate_decision` is `GatewayError::InvalidRequest` from
  `execute_stream`, before selection and before a stream exists, as it always was from
  `execute`. It used to open a stream that walked the candidates and ended in
  `Error { code: "provider_error" }` ("expected chat payload for this capability"). Only a
  decision payload sent under a chat capability reaches the check: `Capability::Decision` is
  still `Unsupported` on a stream. A well-formed decision payload under a chat capability is
  refused too, by the next entry.
- **Behaviour change: a payload of the wrong kind for the capability is refused up front.**
  Each capability takes one kind of payload (`TextChat` and `TextComplete` take `chat`,
  `TextEmbed` takes `embed`, and so on). A request whose `payload` is another kind is
  `GatewayError::InvalidRequest` from `execute` and `execute_stream`, before selection and
  before a stream exists. It used to be tried on every candidate and fail there as a provider
  error with no status ("expected chat payload for this capability"), which ended in
  `AllAttemptsFailed { retryable: true }` or a stream `Error { code: "provider_error" }`
  and, worse, counted as a failure against each candidate's circuit breaker: one caller
  repeating a malformed request could open the breakers of a whole chain for every other
  caller. No attempt is made, nothing is recorded and no breaker is touched now.

### Structured output (#239)

### BYOK caller credentials (#240)

- **Behaviour change: the async-job adapters report a refused request like every other
  adapter.** `replicate`, `kling`, `fal`, `runway` and `luma` returned
  `ProviderError { status: Some(code) }` for every refused submit, and they and `flux`
  returned `ProviderError { status: None }` for every refused poll, so the gateway never saw
  a 401 or a 429 from them for what it was. On the submit, the poll and fal's result fetch a
  401 is now `Authentication`, a 429 is `RateLimit` carrying `Retry-After`, and every other
  code is a `ProviderError` carrying its status, with the response body as the message as
  before. `base::post_json_bearer` and `base::get_json_bearer` map the same way. Those
  variants, and the wire codes `authentication` and `rate_limit`, are what a caller of the
  adapter traits or of the `base` helpers gets. `Gateway::execute` never returns one
  attempt's error: it classifies it and ends the walk in `AllGated` or `AllAttemptsFailed`.
  What changes there, for a router on the operator's key:
  - a 401 locks the endpoint until the key is fixed, skips the same router's remaining
    candidates and tries the other routers. It used to lock nothing and fall over only
    under `FallbackTrigger::ProviderError`. On a bearer-marked router it is `TokenExpired`,
    with no lock and no fallover, and the request still ends in `AllAttemptsFailed`;
  - a 429 writes a timed lock that honours `Retry-After` and falls over on that request
    whatever `fallback_triggers` holds. It used to write no lock and fall over only under
    `FallbackTrigger::ProviderError`;
  - a 402 or 403 on a poll locks the endpoint as one on a submit already did;
  - a request that no other candidate serves ends in `AllGated` (wire code `all_gated`)
    where it ended in `AllAttemptsFailed { retryable: true }` (wire code
    `all_attempts_failed`). After a 401 it carries `human_action: RotateCredential` and no
    `resume_after`; after a 429 it carries a `resume_after` taken from `Retry-After`; after
    a 402 or 403 on a poll it carries what a submit's already did. `is_retryable()` is false
    for `AllGated`, so a caller that retried `AllAttemptsFailed` now reads `resume_after`
    and `human_action` to learn when, or whether, to call again;
  - a 401 or a 429 counts as a failure against the endpoint's circuit breaker. On a poll it
    always did. On a submit it is new: a `ProviderError` with a 4xx status casts no breaker
    vote, and that is what a submit's 401 or 429 used to be. Any other 4xx on a poll (400,
    402, 403, 404 and so on) no longer counts, because it was a `ProviderError` with no
    status, which does. A 5xx counts on both, as before.

  A 429 on a poll, or on fal's result fetch, is waited out before it is returned. The
  provider has accepted the job and bills for it, and the gateway answers a `RateLimit` by
  moving to its next candidate, which would start a second one. The adapter waits for
  `Retry-After` (never less than the poll interval) and asks again, inside the router's
  `timeout_ms`. It returns the `RateLimit` only when that wait does not fit in what is left
  of `timeout_ms`, and a poll throttled until then ends as that `RateLimit`, not as a
  `Timeout`. An adapter of your own built on `cloud_providers::async_job::poll_until_complete`
  gets the same wait, and the new `async_job::retry_while_throttled` gives it to one request
  of an accepted job. Every other refused poll (a 401, 402, 403 or 5xx) ends the job on the
  first answer, as it always has. A job given up this way is not cancelled at the provider,
  and a candidate the walk moves on to submits it again.

  A job that ends in a failure state, and a poll body that cannot be parsed, are not HTTP
  failures: they are still a `ProviderError` with no status.
- **Fix, with a behaviour change: a stream presents a per-request credential the way a
  unary call does.** `execute_stream` wrote an entry of `InferenceRequest.credentials` to
  the attempt's `api_key` whatever the router, and never read a 401 as a stale bearer. On a
  bearer-marked router (one with `RouterConfig.bearer_token` set, gh#36) that went wrong
  twice, and `execute` already did both correctly:
  - the caller's credential was not the one sent. An adapter reads `bearer_token` ahead of
    `api_key`, so the stream went out on the operator's bearer while the caller's sat unused
    in `api_key`. The credential is now written to `bearer_token`, so it is what is sent;
  - a 401 before the first chunk was treated as a rejected key. It locked the endpoint until
    `Gateway::clear_lockout`, skipped that router's other candidates, and switched the
    stream to the next router or ended it in `Error { code: "all_gated" }`. It is now
    `TokenExpired`: the stream ends in `Error { code: "token_expired" }`, nothing is locked
    and no other candidate is tried. The consumer refreshes its bearer and calls again.

  A router with no `bearer_token` streams as before, and nothing changes on `execute`. A
  401 that arrives in a chunk after the stream has started is not covered: it still ends
  the stream in `Error { code: "authentication" }` and locks the endpoint.
- **Behaviour change for adapters of your own: an attempt on a caller's credential is
  handed none of the operator's key slots.** When a request carries an entry in
  `InferenceRequest.credentials` for the router, the `RouterConfig` the adapter is called
  with for that attempt, on `execute` and `execute_stream`, holds the caller's value and no
  operator key: `api_key_env` is `None`, and on a bearer-marked router, where the caller's
  value is in `bearer_token`, `api_key` is `None` too. Those slots used to keep what the
  operator configured. The shipped adapters send what they sent before: each reads the
  slots through `cloud_providers::base::resolve_api_key`, in the order `bearer_token`,
  `api_key`, `api_key_env`, which already stopped at the caller's value. An adapter that
  reads `config.api_key` or `config.api_key_env` itself finds them empty on such an attempt
  and can no longer send the operator's key with a caller's request. The router's own
  config is not changed, and an attempt with no entry for its router is handed it as it
  stands. `RouterConfig.headers` are passed as configured: a credential an operator keeps
  in a router's `headers` is still sent on a caller's attempt.

### Cost attribution and caller caps (#241)

- **Breaking: a request without a `router` may not set both `chain` and `model`.** `execute`
  and `execute_stream` refuse the pair with `GatewayError::InvalidRequest`, before selection
  and before any provider call. It used to walk the chain, price and record the chain's
  candidate, and send `request.model` to the provider, so the model billed was not the model
  asked for. Use `routing.only.models` to restrict a chain to some of its models. A request
  that also sets a `router` is unchanged: it is a direct `router` + `model` call and the
  chain is not read.
- **Behaviour change: a direct request sends the model's `api_model_id`.** The provider is
  now asked for the selected candidate's resolved `api_model_id` on every path. A direct
  request used to send the registry id from `request.model`. Nothing changes for a model
  whose `api_model_id` is unset or equal to its id, and `InferenceResponse.model` still
  reports the registry id.
- Cost helpers, additive, no behaviour change. `Cost::flat(fee)` is a cost that is the fee
  alone, `Cost::request_fee()` reads the flat part back out of a cost (rounded to the
  nano-dollar, never negative), and `Cost::from_pricing(&usage, &pricing)` prices usage from
  a `ModelPricing` with the same arithmetic as `Cost::from_usage_with_fee_and_cached`.
  `ModelPricing::is_flat()` is true when every token rate is zero, so the cost is the
  `per_request` fee and needs no usage.
- Attribution vocabulary, additive. `gateway::types::cost` gains `Attribution` (one call's
  itemized bill: `call_id`, `router`, `model`, `api_model_id`, `usage`, `cost`, `cost_basis`,
  `cost_estimated`, `charged_usd_micros`) and `CostBasis` (`priced`, `unpriced`, `unmetered`,
  `presumed`, `unbilled` on the wire), plus `ceil_micros` and `usd_to_micros_ceil`, which round
  a figure up to whole micro-dollars without charging float noise. Every terminal call now
  carries one (see below).
- **Behaviour change: micro-dollar rounding saturates on a figure it cannot trust.** The
  orchestrator's `ceil_micro` now uses the kernel's `ceil_micros`, so a NaN or negative
  micro-dollar figure rounds to `u64::MAX` instead of 0. Validated prices cannot produce
  either. A negative or NaN input rate or `per_request` fee built in code, skipping
  validation, used to reserve nothing under a run's money cap, so the call was dispatched;
  the run now pauses before dispatch.
- **Attribution on every surface.** Unary responses carry `attribution`; `StreamEvent::Done`
  carries it (the `tokens`/`cost` fields are gone, the billed figure is
  `attribution.charged_usd_micros`); stream `Error` events and the exhaustion errors
  (`AllAttemptsFailed`, `AllGated`) carry the failed call's attribution when a row was
  built. Ledger rows carry `cost_basis` and `charged_usd_micros` beside `cost_usd`.
- **One costing rule.** The engine prices what the adapter reported: reported usage is
  `Priced` (a flat `per_request` fee prices with no usage at all); served-but-unmetered is
  `Unmetered` and caps are charged the serving candidate's presumption, never zero;
  unpriced is `Unpriced` with `cost: None` (never reported as zero) and is skipped under a
  dollar cap. Timeouts, mid-stream faults and abandoned calls are `Presumed`. Cache writes
  are priced when `cache_write_per_1k` is set; Gemini output includes thinking tokens;
  streamed Anthropic usage includes input tokens.
- **Dollar holds.** A `cost_usd_millis` limit (subject or caller) holds the dearest
  attemptable candidate's worst case — pessimistic input estimate plus the request's
  `max_tokens` (else the model's own ceiling) at that candidate's rates, plus any
  `per_request` fee — before dispatch, and settles at actuals when the row lands.
  Unpriced candidates are withheld under a dollar cap; if none priced remains the call
  ends `AllGated { human_action: DeclarePricing }`. Holds count until a row naming them
  lands, a commit/release ends them, their window passes, or the store's hold TTL does.
- **Per-caller caps.** `AuthContext.caller` (`CallerCaps { id, limits }`) folds usage
  under the caller's own key and reserves the caller's limits alongside the subject's
  tier quota. `ConstraintsConfig.require_auth` refuses anonymous requests (identity, not
  a cap) on every path — unary, streamed, panel, consensus, purpose and orchestrator
  dispatch. `QuotaExceeded` names the key refused (`subject`) and the delta refused
  (`requested`).
- **Hard-cap contract + conformance suite.** A store returns `true` from
  `enforces_hard_caps` only under the contract (atomic reserve, caller-key fold,
  row-ends-hold, idempotent settlement, refusal shape). `gateway::store_conformance`
  (feature `conformance`) checks a store against it — `usage_accounting`, `hard_caps`,
  `holds_expire` — and the in-memory store passes all three in this repo's own suite.
- **Workflows charge their caller.** Consensus debaters, synthesizer and judge, and every
  purpose step, inherit the origin's auth, session, project and credentials. A
  `QuotaExceeded`/`InvalidRequest` from any debater, or any failure after served legs,
  aborts the workflow as `GatewayError::WorkflowAborted { source, served_attributions }`
  naming every paid leg (the bare source when nothing was served).
- **Orchestrator runs carry their caller.** `Executor::with_caller_resolver` stamps each
  run's `AuthContext` at both gateway call sites; a dollar-capped caller's turns are
  hold-bounded (`max_tokens` sized from the chain's worst-case pricing, never widening a
  caller's own). A streamed agent turn's failure reason now renders the exhaustion text
  (`all N attempts failed: …`).

## 0.16.0 (2026-12-14) — AG-8 (#135–#166), #199, #200

### Breaking for store implementors

- `RunStatus` is `#[non_exhaustive]` and gains `RunStatus::ALL` (#200). A `match` on it
  outside this workspace needs a wildcard arm; derive status lists from `ALL` and
  `is_terminal()` instead of naming variants. Two statuses were added since 0.15.0 and each
  needs a value in an external store's schema: `rejected` (#137) and `pending` (#162).
- The store conformance suite is stricter (#199, #200). `orchestrator_testkit::journal` now
  fails a journal that does not call `JournalEvent::check_caps` before a write (an over-cap
  signal payload must be refused with `PayloadTooLarge` and write nothing) or that drops
  `Snapshot.state` / `Snapshot.version`. `orchestrator_testkit::scheduler` now fails a store
  that cannot read back every status, including `pending` from `enqueue_pending`.
- `SchedulerStore` gained defaulted wake/lease methods (#164, #165): `subscribe()` (wake
  hints — a Postgres store overrides it with LISTEN/NOTIFY) and `renew_lease()` (lease
  renewal while a batch drives). They compile without overrides — a hint-driven or long-drive
  consumer degrades until they are overridden — but the testkit now fails a store that
  doesn't override them, so adopt both on the first re-pin. `enqueue_pending` (#162) likewise
  defaults to `enqueue`: without the override a store keeps working but never surfaces
  `Pending`. A resume across a moved registry generation now re-pins (new
  `JournalEvent::RunRePinned`, #163) instead of fencing.

### New scheduler surface

- `Scheduler::submit_detached` with a real `Pending` status (#162); `Scheduler::wait_for_wake`
  and `Scheduler::run_forever` with `SupervisorPolicy` (#164, #166).

### New embedding surface

- Per-step `ExecutionLocation` on every `Attempt` (gh#37) and a real `VaultCredentialBroker`
  over sensei-vault (#160) — both already depended on post-tag; this release makes them
  pinnable.

## 0.15.0 (2026-12-09) — Issues #23, #39, #96, #97, #99–#113

- gh#99: provider timeouts surface as `GatewayError::Timeout` with a 120s
  default on every adapter client; fallback triggers. (No behavior change for
  sized requests; unbounded clients are now bounded.)
- gh#97: `Payload::Chat` structured output (`response_format`), `tool_choice`,
  and sampling (`top_p`/`stop`/`seed`); translated by OpenAI-compat, Anthropic,
  Gemini, Bedrock; capability gate skips models that cannot honor them.
- gh#103: streamed tool calls + `finish_reason` on `StreamEvent::Chunk`;
  `Unsupported` falls back; `include_usage` on OpenAI streams; llama.cpp
  rejects tools/vision/schema explicitly.
- gh#100: tool arguments validated against `input_schema` before execution;
  actionable errors; bounded repair loop; `llm_retry_on_failure` feeds
  validation failures back to the model.
- gh#101: async tool execution (`call_async`) with timeout and cooperative
  cancellation; executor dispatches tools asynchronously.
- gh#102: ReAct transcript compaction (query + recent turns kept, stale
  turns dropped with a marker); `ContextCut` surfacing unchanged.
- gh#107: unpriced models sort last and fail budgeted admission (unknown ≠
  free); estimator counts tool schemas + attachments; budget prices the
  request's `max_tokens` and per-request fees; `actual_cost` includes fees.
- gh#108: client errors (4xx) do not count against breakers; half-open probe
  budget; eviction cap on breaker state.
- gh#113: Purpose `ModelHint` tiers route via `sort`; `transcribe_and_summarize`
  builds an Stt payload; facade `skipped` reporting + `strict`/`try_build`.
- gh#104: quickstart dependency fixed (v0.14.0 + package rename); FastEmbed
  qualified as deferred everywhere; crate map covers all 12 crates; feature
  tables reconciled (orchestrator Implemented).
- gh#112: compiled `quickstart` example mirroring `docs/llms/quickstart.md`;
  this changelog; per-crate READMEs (see each crate).
- gh#96: `InferenceRequest::timeout_ms` per-request deadline per attempt
  (overrun ends as `GatewayError::Timeout`, walks the chain); streaming
  attempts out of scope.
- gh#39: complexity findings re-verified — the engine/convert/streaming
  splits already landed; remaining hot-path complexity accepted with
  rationale comments (dispatch, execute, consensus, panel).
- gh#23: Kokoro TTS verified fully implemented (engine, adapter, providers,
  supervisor, docs); G2P licensing decision recorded (GPL-free default).
