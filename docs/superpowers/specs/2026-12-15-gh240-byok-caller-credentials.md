# Spec: BYOK per-caller provider key injection (gateway#240)

- **Base:** `sensei-hq/gateway` `origin/main` @ `e374e4b`. Line references are to that commit.
- **Evidence:** code reading only, re-derived during this revision; nothing was run or modified. The stream/bearer divergence, the cross-caller lockout, the async-job adapters' 401 mapping and the malformed-key cooldown are unreproduced, so the first step of their slices is a failing test.
- **Revision 2:** resolves the review findings. Findings that were not adopted as written are in the "Rejected findings" appendix.
- **Where to commit this file:** `docs/superpowers/specs/2026-12-15-gh240-byok-per-caller-credentials-design.md`. Do not put it under `docs/design/`: `scripts/docs-paths-check.py` scans that folder and this spec cites files that do not exist until S1 and S3 land.

## 1. Problem and scope

### What exists and is reused

The injection point already exists: `InferenceRequest.credentials: HashMap<String, String>` (router name to plaintext key, `crates/kernel/src/types/request.rs:746-752`). The consumer vaults keys, resolves the caller's key per request and fills this map. Unary dispatch clones the candidate's `RouterConfig` per attempt and never mutates shared config (`crates/gateway/src/engine/execute.rs:434-452`). Adapters hold no key state and read the key from the per-call config (`crates/cloud-providers/src/base.rs:180-191`).

This spec treats that channel as the issue's "gateway resolves one from platform-provided material per request" branch and hardens it. It adds no second channel.

### Gaps closed (in scope)

| # | Gap | Evidence |
|---|---|---|
| G1 | Streaming writes the per-request key only to `api_key`. On a bearer-marked router `resolve_api_key` prefers `bearer_token`, so the operator's token is sent. A streamed 401 on a bearer router also locks out instead of surfacing `TokenExpired`. | `engine/stream.rs:265-277` vs `engine/execute.rs:440-452, 481` |
| G2 | No fail-closed mode. When the caller's entry is absent (revoked or never set), dispatch silently uses the operator's key. After a caller-key 401 the walk falls over to other routers on the operator's key. | `execute.rs:451`, `stream.rs:275`, `execute.rs:628-680` |
| G3 | A per-request credential is silently ignored by adapters that do not read `RouterConfig` keys: Bedrock (ambient AWS chain), every in-process adapter in `crates/local-providers/src/adapters`, and the in-library `NoopAdapter`. An empty credential value is sent as an empty bearer. | `cloud-providers/src/bedrock/mod.rs:9, 196`; `gateway/src/adapters/noop.rs:44-80` |
| G4 | Provider error bodies pass unmodified into `GatewayError` messages, then into `Attempt.error`, `AllAttemptsFailed`, `WireError`, stream events, tracing and the persisted trace and ledger row. A provider that echoes the key leaks it. | `base.rs:282-302, 326-336, 352-375, 403-408`; `execute.rs:648-666`; `stream.rs:477, 498, 741` |
| G5 | `InferenceRequest` derives `Serialize` and emits `credentials` in plaintext when non-empty. Any journal of a serialized request persists the key. | `request.rs:714, 751-752`; `kernel/src/types/wire.rs:23-27` |
| G6 | Health state has no credential dimension. One caller's 401 terminally locks `router:model` for every caller. Their 401 or 429 also ticks the breaker and reliability. An operator-key lock blocks a caller who brought their own key. | `gates/lockout.rs:36-50, 395-432, 454-475`; `gates/circuit_breaker_gate.rs:44-61`; `gates/performance.rs:207-246` |
| G7 | Nothing records whether the caller's key or the operator's key served an attempt, so a platform cannot bind a call to a wallet (the issue's "so platform can bind keys to wallets"). | `kernel/src/types/trace.rs:32-51`; `gateway/src/store.rs:25-68` |
| G8 | Addressed consensus builds every leg with empty credentials, so a caller's BYOK request is served on the operator key. | `engine/consensus.rs:65, 77-83, 90-96, 103-105, 152-169`; `consensus.rs:62-96` |
| G9 | Five async-job adapters never produce `Authentication` or `RateLimit`. `replicate`, `kling` and `fal` map every non-success submit status to `ProviderError { status: Some(code) }`; `runway` and `luma` do the same through `post_json_bearer`; every poll leg (`flux` included) returns `ProviderError { status: None }`. `classify` therefore returns `None` for their 401 and 429: no dead-router skip, no bearer downgrade, no lockout, a reliability failure vote, and for poll legs a breaker vote. | `replicate.rs:122-128`, `kling.rs:145-151`, `fal.rs:141-147`, `base.rs:383-408, 419-447`, `flux.rs:163-169`; `gates/lockout.rs:36-50` |
| G10 | A caller value that is not a valid HTTP header value (a pasted key with a trailing newline) makes reqwest return a builder error. `From<reqwest::Error>` maps it to `Network`, which cools the whole router for every caller and never falls back. | `kernel/src/types/error.rs:267-279, 351`; `gates/cooldown.rs:213-235` |

Two corrections to the grounding map:

- Connection cooldown is written only for `Network` and `Timeout` (`gates/cooldown.rs:213-218`). A caller's 429 does not cool the router; it writes a timed model lockout and a breaker vote.
- Consensus and purpose legs are already recorded when a store is wired (`record_call` runs for every terminal attempt, `execute.rs:305-336, 580-605`). What they lack is a subject (`subject_id` and `tier` are `None`) and a quota check (`reserve_quota` returns `Ok(None)` without `auth`, `engine/mod.rs:1042-1044`).

### Explicitly out of scope

| Item | Why |
|---|---|
| A key-reference type and a `CredentialResolver` port in the gateway | The issue offers it as an alternative ("or"). The plaintext per-request channel satisfies the other branch. See Q1. |
| Orchestrator model calls (`orchestrator/src/executor/support.rs:685-720`, `dispatch.rs:1302, 1467`) | A run has no caller identity today (`Executor::start(run, graph)`), so nothing is silently dropped. Runs keep operator keys. Belongs with #241. |
| `execute_consensus(spec, input)` and `execute_purpose(gateway, purpose, input)` | Neither takes a request, so no supplied credential is dropped. They run on operator keys, unchanged. A wallet-bound BYOK consumer must not use them; new entry points wait for a consumer request (Q12). |
| Caller `auth`, `budget`, `session_id`, `project_id`, `correlation_id`, `timeout_ms` and `routing` on consensus legs | Still dropped, as today. Legs stay unattributed to a subject, not quota-checked, uncapped by the caller's `budget`, and unreadable by session. A cap split across concurrent legs needs a design; that is #241. |
| Vault crate changes (user dimension, TTL, zeroized `TenantKeyCache`) | The requesting consumer vaults platform-side. `TenantKeyCache` is tenant-keyed, process-local and has no TTL (`crates/vault/src/cache.rs:24-31, 79-82`), so a consumer using it does not get cross-instance revocation. Tracked as a follow-up issue filed in S9; needs sign-off (Q13). |
| Cancelling an in-flight call on revocation | A key is captured for the life of one call: a stream holds a clone of the request (`stream.rs:163`), and async-job adapters poll with it for up to `RouterConfig.timeout_ms` (fallback 300 s, `async_job.rs:7-48`). The supported cancel is dropping the future or the stream. Needs sign-off (Q13). |
| Operator credentials carried in `RouterConfig.headers` | Adapters append `cfg.headers` after the auth header (`base.rs:268-270`, `anthropic/mod.rs:85-93`). The engine cannot tell which headers are credentials. Such a router is incompatible with per-request credentials; documented, not enforced (Q14). |
| A typed remedy on a terminal `StreamEvent::Error` | The variant has only `code`, `message` and `resume_after` (`request.rs:1006-1014`). Adding a field breaks every consumer match (Q7). |
| Scrubbing response content and stream chunks | See I5. Adapters place the credential only in a request header, so a provider's output can contain it only if the caller put it in the payload. The existing `StreamRedactor` hook is the consumer's tool for that. |
| A zeroizing secret type for `credentials` values | It would change the map's value type and break every consumer, while `RouterConfig.api_key` and reqwest header copies stay plain `String`. |
| `oauth:`-prefixed value sent to a non-OAuth adapter | A consumer mapping error that fails loudly with a 401, and is health-isolated after S7. |
| `refresh_router_keys` erasing a literal key when the resolver returns `None` | Operator-key rotation, unrelated to per-caller keys. |
| Per-caller budget caps and cost attribution beyond "which key served" | #241. |

## 2. Public API changes

New types are `#[non_exhaustive]`. Existing types grow fields or variants the way this repo already does it: serde-defaulted, listed in `docs/llms/upgrading.md` as source-breaking for exhaustive literals and matches. There is no builder or `Default` for `InferenceRequest`, so the literal break in 2.2 cannot be avoided; it is one line per site.

New consumer-facing paths are reached through `gateway::types::...` and `gateway::selection::...`, not new crate-root re-exports. Each slice that introduces a path adds it to `crates/gateway/tests/reexport_paths.rs`.

### 2.1 `crates/kernel/src/types/credential.rs` (re-export both at the kernel root beside `OAUTH_PREFIX`)

```rust
/// What the engine does when the request carries no credential for a candidate's router.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CredentialPolicy {
    /// Use the router's own configured credential (the behaviour before gh#240).
    #[default]
    OperatorFallback,
    /// Only candidates whose router has an entry in `InferenceRequest.credentials`
    /// are eligible. The operator's key slots are never presented for this request.
    CallerOnly,
}

impl CredentialPolicy {
    pub fn is_operator_fallback(&self) -> bool { matches!(self, Self::OperatorFallback) }
}

/// Whose credential an attempt was configured to present.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CredentialSource {
    /// The router's own configuration: literal key, env key, ambient chain, or none.
    Operator,
    /// The request's `credentials` entry for this router.
    Caller,
}
```

Consumer path: `gateway::types::credential::{CredentialPolicy, CredentialSource}`.

### 2.2 `InferenceRequest` (`crates/kernel/src/types/request.rs`)

```rust
/// Per-call provider credentials (router id -> key), opaque to the engine. An entry
/// for the dispatched router replaces that router's own credential for that attempt:
/// it lands in the bearer slot on a bearer-marked router, else the api-key slot.
/// Refuses to serialize when non-empty (gh#240).
#[serde(
    default,
    skip_serializing_if = "HashMap::is_empty",
    serialize_with = "refuse_to_serialize_credentials"   // added in S6
)]
pub credentials: HashMap<String, String>,

/// What to do for a candidate whose router has no entry in `credentials`.
#[serde(default, skip_serializing_if = "CredentialPolicy::is_operator_fallback")]
pub credential_policy: CredentialPolicy,
```

```rust
impl InferenceRequest {
    /// Copy `credentials` and `credential_policy` from `caller` onto a request the
    /// library builds on that caller's behalf. Copies nothing else.
    pub fn inherit_caller_credentials(&mut self, caller: &InferenceRequest);
}
```

- `refuse_to_serialize_credentials` returns `Err(S::Error::custom("InferenceRequest.credentials is never serialized (gh#240)"))`. The message names the field and never a key or router.
- Deserialization is unchanged, so the sidecar still accepts `credentials{}`. Empty-map JSON is byte-identical to today. `PROTOCOL_VERSION` stays 1: no field is added, removed or renamed on the wire, and a non-Rust client is unaffected. What changes is that Rust-side serialization of a v1 request is no longer total.
- **Breaking (source):** every `InferenceRequest { .. }` literal needs `credential_policy: Default::default()`. Find sites with `rg -n "credentials: (Default::default\(\)|HashMap::new\(\))" crates docs -g '!target' -g '!docs/superpowers/**'`. At `e374e4b` the unfiltered pattern matches 30 files and 64 sites; seven files under `docs/superpowers/` are frozen records and are not edited. The live docs with a literal are `docs/llms/quickstart.md`, `docs/llms/recipes.md` and `docs/features/inference/capabilities-and-adapters.md`; `crates/gateway/examples/quickstart.rs` is among the crate sites.
- **Breaking (runtime):** serializing a request with non-empty `credentials` now errors (S6, gated on Q4).
- The hand-written `Debug` gains `.field("credential_policy", ..)`. The field-enumeration guard test at `request.rs:1068-1125` must list it.
- S1 corrects two stale doc comments that say the value is injected as `RouterConfig.api_key`: the field doc at `request.rs:746-750` and the module doc at `kernel/src/types/credential.rs:3`.

### 2.3 Attribution

```rust
// kernel::types::trace::Attempt
/// `None` on rows written before gh#240 and on attempts refused before a credential
/// was resolved.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub credential_source: Option<CredentialSource>,

// gateway::store::InferenceCall
/// The serving attempt's source; for a failed terminal row, the last attempt's.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub credential_source: Option<CredentialSource>,
```

Breaking for exhaustive literals of both; old payloads still decode. A consumer store that does not add a column drops the field silently; the upgrading row says so.

Streamed calls build no `Attempt` and write no `StoredTrace` (`record_trace` is called only at `execute.rs:202, 337`), so stream attribution exists only on ledger rows.

### 2.4 Typed fail-closed signal

No new `GatewayError` variant. Two existing enums grow one variant each (breaking for exhaustive matches; neither is `#[non_exhaustive]`):

```rust
// kernel::types::error::HumanAction
/// The request requires a caller credential and none was supplied for a candidate's router.
ProvideCredential,   // Display: "supply the caller's provider credential"

// gateway::skip_reason::SkipReason
/// `CredentialPolicy::CallerOnly` and the request carries no credential for this router.
CallerCredentialRequired,
// Display: "request requires a caller credential; none supplied for this router"
// gate_status(): GateStatus::Terminal(HumanAction::ProvideCredential)
```

### 2.5 Selection and health plumbing (public structs in `gateway`; read by custom gates and recorders)

```rust
// gateway::selection
#[derive(Debug, Clone, Default)]
pub struct CallerCredentialScope {
    /// Keys of `InferenceRequest.credentials`.
    pub routers: std::collections::HashSet<String>,
    pub policy: CredentialPolicy,
}
// SelectionCriteria gains:  pub caller_credentials: CallerCredentialScope,
// gates::SelectionCtx gains: pub caller_credentials: &'a CallerCredentialScope,
// gates::AttemptOutcome gains:
/// The attempt presented the caller's per-request credential, not the router's own.
pub caller_credential: bool,
```

Breaking for code that builds these literals. Production literal sites in-repo:

| Type | Sites |
|---|---|
| `SelectionCriteria` | `selection_criteria_for` (`engine/mod.rs:223`); the rest are tests in `selection.rs` |
| `SelectionCtx` | `admit` (`selection.rs:409`) |
| `AttemptOutcome` | `execute.rs:521, 619`; `stream.rs:310, 377, 537, 652` |

### 2.6 Adapter capability (`crates/kernel/src/adapters/capability.rs`)

```rust
pub trait Model: Send + Sync {
    fn id(&self) -> &str;
    /// Whether this adapter authenticates with the key on the per-call `RouterConfig`
    /// (resolved from `bearer_token`, then `api_key`, then `api_key_env`). The engine
    /// hands a per-request credential only to adapters that return `true`, and refuses
    /// it for every other adapter instead of dropping it. Defaults to `false`: an
    /// adapter that authenticates another way, or not at all, needs no override.
    fn uses_router_credential(&self) -> bool { false }
}
```

Source-compatible. The default is deliberately fail-closed: an adapter that ignores the config key and forgets to override can never serve a `CallerOnly` request on its own ambient auth. **Behaviour break for custom adapters:** a consumer adapter that reads the per-call key must override to `true`, or a request carrying a credential for its router gets `InputRejected` on that attempt. A wrapper adapter must forward the inner adapter's answer.

### 2.7 Compound entry points (`gateway`)

No new entry points. `execute_consensus_addressed(request)` now passes `request`'s `credentials` and `credential_policy` to every leg (3.4). `execute_consensus` and `execute_purpose` keep their signatures and behaviour.

### 2.8 Engine-internal seam (not public): new `crates/gateway/src/engine/credential.rs`

```rust
/// The RouterConfig one attempt dispatches with, and where its credential came from.
/// The only producer of a dispatch config in the engine.
pub(super) struct AttemptAuth<'a> {
    cfg: Cow<'a, RouterConfig>,
    source: CredentialSource,
    /// The candidate's own config, for scrub secrets and the bearer-kind marker.
    operator: &'a RouterConfig,
    /// The caller's value for this router, when the source is `Caller`.
    caller: Option<&'a str>,
}

impl<'a> AttemptAuth<'a> {
    pub(super) fn resolve(
        request: &'a InferenceRequest,
        candidate: &'a SelectedModel,
    ) -> Result<Self, GatewayError>;
    pub(super) fn source(&self) -> CredentialSource;
    /// The only way to read the config out.
    pub(super) fn for_adapter<M: Model + ?Sized>(
        &self,
        adapter: &M,
    ) -> Result<&RouterConfig, GatewayError>;
    /// Applied to every error an adapter returns for this attempt, before anything
    /// records, logs or returns it.
    pub(super) fn sanitize(&self, err: GatewayError) -> GatewayError;
}

/// Caller-attempt errors that say nothing about the endpoint (S7).
pub(super) fn is_caller_fault(err: &GatewayError) -> bool;
```

There are exactly two adapter call sites in the engine, both in `engine/dispatch.rs`, both taking `&AttemptAuth`:

- `dispatch_capability` (`dispatch.rs:12`, eight capability arms) takes `&AttemptAuth<'_>` instead of `&RouterConfig`.
- A new free function `dispatch_chat_stream(adapter, auth, &chat_req)` replaces the inline `m.chat_stream(cfg, &chat_req)` at `stream.rs:277`. It is a free function because the stream body is `'static` and holds no `&self`.

Both obtain the config through `for_adapter` and pass the adapter's error through `sanitize` before returning.

What this does and does not enforce:

- **Type-enforced:** code holding an `AttemptAuth` cannot read its config except through `for_adapter`.
- **Not type-enforced:** `SelectedModel.router_config` is a public field (`selection.rs:126-129`) and every capability method takes a plain `&RouterConfig` (`kernel/src/adapters/capability.rs:27-45`), so nothing stops new code passing `&candidate.router_config` to an adapter. That is guarded by the S1 acceptance grep and the S3 tests.

## 3. Behaviour

### 3.1 Per attempt (unary: all eight capabilities; stream: chat capabilities only, `stream.rs:61-70`)

Before selection, a new `engine::util::validate_credentials(request, &config)` runs beside `validate_routing` in both `execute` and `execute_stream`. For every entry whose key names a configured router, the value (after stripping a leading `oauth:`) must be non-empty, have no leading or trailing whitespace, and consist only of bytes `0x20..=0x7E`. Anything else is `InvalidRequest { message: "credentials['<router>'] is not a usable credential value" }`. The message names the router only.

- The rule is a strict subset of what reqwest accepts as a header value, so a caller value can never produce a pre-wire builder error.
- Values are rejected, not trimmed. Silently altering a secret hides a consumer bug.
- Entries naming no configured router are ignored and not validated, because consumers pass a tenant's whole map (Q9).

`AttemptAuth::resolve` then behaves as follows.

| Request has `credentials[router]` | Policy | Result |
|---|---|---|
| yes | any | Clone the candidate config. On a bearer-marked router (`bearer_token.is_some()`) write the value to `bearer_token` and clear `api_key` and `api_key_env`. Otherwise write it to `api_key` and clear `api_key_env`. `headers` are untouched. Source is `Caller`. |
| no | `OperatorFallback` | Borrow the candidate config untouched. Source is `Operator`. |
| no | `CallerOnly` | `Err(InputRejected)`. Selection normally skips this candidate first (3.2); this is the structural guard. |

Clearing the unused slots means an adapter that reads `cfg.api_key` directly, rather than through `resolve_api_key`, still cannot present the operator's key on a caller attempt. The bearer-kind marker survives because the caller value sits in `bearer_token`.

`for_adapter` returns `Err(InputRejected)` when the source is `Caller` and `adapter.uses_router_credential()` is `false`. The message names the adapter and never the key.

### 3.2 Selection

- A new `CallerCredentialGate` (`gates/credential.rs`) goes in the pipeline at `selection.rs:230-237` immediately after `CapabilityGate`, ahead of the three health gates. `ContextWindowGate` stays last.
- Under `CallerOnly` it skips any candidate whose router is not in `caller_credentials.routers`, with `SkipReason::CallerCredentialRequired`. Under `OperatorFallback` it admits everything.
- **This placement is a deliberate exception** to the rule written at `selection.rs:238-272`, which puts Terminal gates after the health gates so a multiply-gated candidate reports the self-clearing Timed reason. That rule exists because a breaker closes by itself and the candidate then becomes servable. A candidate without a caller credential never becomes servable by waiting, so reporting a timed pause for it would wake the caller for nothing. The registration comment in `ModelSelectionService::new` is updated in the same commit to say so, and `the_caller_credential_gate_reports_ahead_of_the_health_gates` pins it. The existing pin `a_health_skip_is_reported_ahead_of_the_window_for_the_same_candidate` (`selection.rs:1936`) is unaffected: the new gate admits everything under the default policy.
- `ModelLockoutGate` admits a candidate whose router is in `caller_credentials.routers`, under either policy. A lockout describes the operator's credential. The cooldown and breaker gates still apply: they describe the endpoint.

### 3.3 Per adapter

Keyed by adapter struct, with the facade kinds that build it (`crates/gateway/src/facade.rs:284-381`).

| Adapter struct (facade kinds) | Reads the per-call key | Caller credential supplied | No caller credential, `OperatorFallback` | No caller credential, `CallerOnly` |
|---|---|---|---|---|
| `OpenAIAdapter` (`openai`, and any router id with `adapter = "openai"`), `GrokAdapter`, `TogetherAdapter`, `HuggingFaceAdapter`, `OllamaAdapter`, `GeminiAdapter`, `CloudflareAdapter`, `StabilityAdapter`, `RecraftAdapter` | yes; override to `true` | Presented in that provider's auth header for that call only | Operator key, as today | Skipped at selection |
| `SystemOneAdapter` (`openrouter`, `typesafe`, and the self-hosted HTTP kinds `llamacpp` / `sglang` / `laya`) | yes (`systemone/mod.rs:347`); override to `true` | Presented as bearer | Operator key if any; keyless servers send none | Skipped |
| `AnthropicAdapter` | yes; override to `true` | Same. An `oauth:` value is sent as `Authorization: Bearer` (unchanged, `anthropic/mod.rs:57-96`). | As today | Skipped |
| `FalAdapter`, `FluxAdapter`, `ReplicateAdapter`, `RunwayAdapter`, `LumaAdapter`, `KlingAdapter` (async job) | yes; override to `true` | Presented on submit and on that job's poll loop | As today | Skipped |
| `BedrockAdapter` | no; inherits `false` | `InputRejected`, falls back, nothing sent | Ambient AWS chain, as today | Skipped, so Bedrock is never served under `CallerOnly` |
| In-process `LlamaCppAdapter`, `EmbeddedLlamaAdapter`, `FastembedAdapter`, `OrtAdapter`, `KokoroAdapter` (`local-providers`) | no; inherit `false` | `InputRejected`, falls back | Served locally, as today | Skipped, so local engines are never served under `CallerOnly` (Q3) |
| `NoopAdapter` (`gateway/src/adapters/noop.rs`) | no; inherits `false` | `InputRejected`; the degraded placeholder never "serves" a caller-keyed attempt | Placeholder, as today | Skipped |
| Consumer adapters | default `false` | `InputRejected` until the adapter overrides to `true` | As today | Skipped |

- The HTTP kind `llamacpp` (a `SystemOneAdapter` talking to a llama-server) and the in-process `LlamaCppAdapter` are different adapters with opposite behaviour here.
- An operator-configured `api_key` on a Bedrock or local router is still ignored, as today. The refusal applies only when the source is `Caller`.
- Error variants per adapter after S0: every listed HTTP adapter maps 401 to `Authentication`, 429 to `RateLimit` and any other non-success to `ProviderError { status: Some(code) }`, on submit and on poll. Before S0 the async-job row does not (G9).
- Not verifiable from this repo: Google's API is reported to answer an invalid key with HTTP 400, which `error_from_response` maps to `ProviderError { status: Some(400) }` (`gemini.rs:631-633`). Section 4 gives that case its own row.

### 3.4 Compound paths

- **Panels:** already clone the request (`engine/panel.rs:33-41`), so credentials and policy propagate. Pinned by a new test.
- **Addressed consensus:** the debate request, the synthesizer request, the judge request and the quorum request each call `inherit_caller_credentials(request)`. The debate and quorum panels then propagate by the clone above.
- **Not inherited, unchanged from today:** `auth`, `budget`, `session_id`, `project_id`, `correlation_id`, `timeout_ms`, `routing`. Compound-path ledger rows therefore still carry no subject, cannot be read by session, and cannot be joined by correlation id. The changelog says so.
- **Unaddressed consensus and purposes:** unchanged; operator keys only.

### 3.5 Revocation

- The gateway keeps no credential between calls: no cache, no adapter key state, and shared config is never written by the per-request path.
- The consumer revokes by not supplying the key on the next request. Under `CallerOnly` that request fails closed with `ProvideCredential`. Under `OperatorFallback` it runs on the operator key by definition.
- A key revoked at the provider returns 401, handled per section 4, and poisons no other caller (S7).
- **Residual, stated rather than reinterpreted:** "immediate effect" holds for the next request through the engine. A call already in flight keeps presenting the key it captured until it ends, up to the router's `timeout_ms` for async-job polls. A consumer that needs a hard cut drops the future or the stream. A consumer-side key cache is the consumer's to invalidate. Sign-off on this reading is Q13.

## 4. Error model

| Situation | Error returned | Falls back? | Health recorders | Notes |
|---|---|---|---|---|
| Unusable credential value (empty, surrounding whitespace, control or non-ASCII byte) | `InvalidRequest` | No, pre-selection | none | Unary returns it; `execute_stream` returns it as `Err` before any stream exists. Nothing reaches the wire. |
| `CallerOnly`, no candidate has a caller credential | `Err(AllGated { resume_after: None, human_action: Some(ProvideCredential), skipped })` from both `execute` and `execute_stream` | n/a | none | No stream is created and no `StreamEvent` is yielded (`stream.rs:96-100`). No adapter is called. |
| `CallerOnly`, some candidates have one | Served from those only | Among eligible candidates only | normal | |
| Structural guard hit, or adapter cannot present a per-request credential | `InputRejected` on that attempt | Always (existing SP-DEC-3 D5 rule) | none (existing filter in `dispatch_outcome`) | Never retryable. Alone it exhausts as `AllAttemptsFailed { retryable: false }`. |
| Caller key 401, non-bearer router | `Authentication` with a fixed message | Same-router candidates are skipped for this walk; other eligible routers are tried (gh#196) | none | Exhausts as `AllGated { human_action: Some(RotateCredential) }`; see precedence below |
| Caller key 401, bearer router (unary and now stream) | `TokenExpired` with a fixed message | No | none | Stream code `token_expired`; exhaustion shape unchanged from gh#36 |
| Caller key 402, or 403 classified as credits | `ProviderError` with a fixed message | Same as 401 non-bearer | none | `human_action: Some(TopUpCredits)` |
| Caller key 403 classified as plain forbidden | `ProviderError` with a fixed message | Same as 401 non-bearer | none | `human_action: Some(RotateCredential)` |
| Caller key 429, or 403 classified as quota | `RateLimit` / `ProviderError` | Yes, within this request | none; no lock is written | Contributes an advisory deadline (below). Alone it exhausts as `AllGated { resume_after: Some(t), .. }`. |
| Caller key, other 4xx (400, 404, 422, and Gemini's reported invalid-key 400) | `ProviderError { status: Some(4xx) }`, body kept, exact key scrubbed | Per `fallback_triggers` | none | Exhausts as `AllAttemptsFailed { retryable: true }`. An invalid key reported as 400 is indistinguishable from a bad request, so it carries no `RotateCredential`. |
| Caller key, 5xx or timeout | Unchanged variants | Per `fallback_triggers` | recorded as today | An endpoint fault, whatever the key |
| Caller key, `Network` (transport) | `Network` | Never (`error.rs:351`) | recorded as today: cools the router | A real transport fault |
| Caller key, `Network` that is a reqwest builder error | `Network` | Never | none | Never touched the wire. Unreachable for the caller value after `validate_credentials`; kept as defence in depth. |
| Un-normalised custom adapter returning `ProviderError { status: Some(401 or 429) }` on a caller key | As returned; a 401 gets the fixed message | Per `fallback_triggers`; no dead-router skip | none | `classify` is `None`, so it exhausts as `AllAttemptsFailed { retryable: true }`. `docs/llms/custom-adapters.md` tells authors to map 401 and 429 to their variants. |
| In-walk exhaustion on a stream | Terminal `StreamEvent::Error { code: "all_gated", message, resume_after }` (`stream.rs:767-775, 804-811`) | n/a | per the rows above | The remedy is in `message` as prose only. A stream consumer cannot read `human_action`; accepted for #240 (Q7). |
| Operator-key attempts | Unchanged | Unchanged | Unchanged | Only changes: the exact key value is scrubbed from messages; async-job adapters now return the normalised variants (S0) |
| Serializing a request with credentials | `serde` error | n/a | n/a | Not a `GatewayError` (S6) |

**Remedy precedence.** `all_gated_error` aggregates selection skips before attempt contributions and keeps the first terminal remedy (`exhaustion.rs:91-131`). Under `CallerOnly` with a mixed chain, the routers without a caller key are selection skips carrying `ProvideCredential`, so a later caller-key 401 would be reported as `ProvideCredential` and the caller would never learn its key was rejected. S3c changes the aggregation narrowly: `ProvideCredential` never displaces another remedy and is displaced by any other remedy. Every other ordering, including the `RaiseBudget`-first judgement pinned by `a_budget_skip_is_reported_ahead_of_the_window`, is unchanged.

**Advisory deadline for a caller-key recoverable limit.** S7 writes no lock for a caller attempt, which would leave `contribution_for` on its `HardFailure` branch (`exhaustion.rs:57-65`) and hand the consumer `AllAttemptsFailed { retryable: true }` with no typed deadline. Instead `dispatch_outcome` returns `ModelLockoutPolicy::advisory_deadline(err, now)` for a caller fault: `now + Retry-After` when the 429 carried one, else `now + rate_limit_base` or `now + quota_default` from the operator's policy, with no escalation and no jitter. Nothing is stored and no observer fires. `contribution_for` then yields `Timed(deadline)` unchanged, and its "always a deadline" comment stays true.

**`sanitize` runs these steps in order.**

1. **Bearer downgrade:** `Authentication` becomes `TokenExpired` when the operator's router is bearer-marked (moved from `execute.rs:737-751`).
2. **Caller credential refusals:** if the source is `Caller`, replace the provider's body with a fixed message. Provider refusal bodies are where masked key fragments appear.
   - `Authentication`, `TokenExpired`, or `ProviderError { status: Some(401) }`: `"provider rejected the caller credential"`.
   - `ProviderError { status: Some(402) }`: `"provider refused the caller credential: credits exhausted"`.
   - `ProviderError { status: Some(403) }`: classify the original body first, then use `"...: credits exhausted"`, `"...: quota exhausted"` or `"...: forbidden"`. These three strings classify identically under `classify_403_body` (`lockout.rs:56-73`), so classification is preserved.
3. **Exact-value scrub:** attempt secrets are the caller value (and its bare token when `oauth:`-prefixed) plus the operator config's `bearer_token`, `api_key` and the value of the `api_key_env` variable, taken from the original candidate config. In every string field, a secret of 8 bytes or more is replaced with `[REDACTED]`. If a non-empty secret shorter than 8 bytes occurs in a message, the whole message is replaced with `"[provider message withheld: it contained a credential]"`. Variant and `status` are preserved.
4. **Transport errors:** if a `Network` error's URL contains a secret, replace it with `Network(e.without_url())`. The variant is preserved, so fallback, cooldown and the `network` error code are unchanged. No in-repo adapter puts the key in a URL (Gemini sends `x-goog-api-key` as a header, `gemini.rs:624, 847`); this step covers a custom adapter that does.

**Residual:** a masked key fragment in a body that is not a 401, 402 or 403 survives, because only exact values are scrubbed.

## 5. Security and integrity invariants

| # | Invariant | Enforcement | Pinned by |
|---|---|---|---|
| I1 | A per-request key is presented only for its router, only for that attempt, and never reaches shared config | Per-attempt `Cow` clone inside `AttemptAuth`; the stored config is never written. Single seam (two call sites in `dispatch.rs`); guarded by the S1 grep, not by the type. | S1 unit tests; S3c revocation tests |
| I2 | Under `CallerOnly` no attempt on any engine path presents the operator's `bearer_token`, `api_key` or `api_key_env` | Selection gate; `resolve` refusal; slot clearing on the clone; fail-closed `uses_router_credential` default. Does not cover operator credentials in `headers` (Q14). | S1b header-set capture; S3b, S3c (unary, stream, direct router+model, panel, post-401 fallback); S8 (addressed consensus) |
| I3 | Revocation takes effect on the next request through the engine | No credential state outlives a call. In-flight calls are the stated residual (3.5). | S3c `a_credential_absent_from_the_next_request_is_not_reused` |
| I4 | The key is never logged | `#[instrument(skip(request..))]` and redacting `Debug` (existing); `sanitize` runs inside the seam, before the `error = %err` sites | S5 tracing-capture tests (stub and one real HTTP adapter) |
| I5 | The key is never echoed or persisted in errors, attempts, wire errors, stream events, ledger rows or traces | `sanitize` at three sites: inside `dispatch_capability`, inside `dispatch_chat_stream`, and the mid-stream chunk error (`stream.rs:361`). Response content is not scrubbed: adapters send the credential only in a request header, never in a body or URL. | S5 end-to-end tests with `RecordingStore` |
| I6 | `InferenceRequest` and `WireRequest` refuse to serialize non-empty `credentials` | `serialize_with` refusal. The per-attempt `RouterConfig` still derives `Serialize` and would emit its key (`kernel/src/types/config.rs:11, 28-46`); it stays private inside `AttemptAuth` and must never be serialized or stored. Making `RouterConfig` refuse is a non-goal: operators serialize config. | S6 |
| I7 | A caller's credential failure, malformed key or rejected request degrades no other caller, and an operator-key lock does not block a caller-keyed request | `validate_credentials`; `AttemptOutcome.caller_credential`; the source-based filter in `dispatch_outcome`; lockout sink and gate bypass | S3d; S7 |
| I8 | A supplied credential is never silently dropped on a path that accepts one | `validate_credentials`; `for_adapter` refusal with a fail-closed default; addressed-consensus inheritance | S3d, S4, S8 |
| I9 | Attribution is truthful | `credential_source` set from `AttemptAuth::source()` at every site that builds an `Attempt` or `InferenceCall` (listed in S2) | S2 |

The former I10 ("compound calls cannot bypass the caller's quota") is withdrawn. #240 does not change quota or budget behaviour on compound paths; that is #241 (section 1, out of scope).

Test fixtures assemble secret-shaped values at runtime (`format!("sk-{}", "caller-0123456789abcdef")`). This is a style choice driven by the author's local tooling, not a repository gate: there is no Semgrep configuration in the tree and existing tests use literals (`request.rs:1056`, `engine/tests.rs:2245`). Secrets in tests are at least 8 bytes unless the test is about short secrets.

## 6. Library and consumer boundary

**The library owns:**

- injecting the per-request key for one attempt, and clearing the operator's key slots on that attempt's config;
- rejecting unusable credential values before the wire;
- fail-closed gating under `CallerOnly`;
- refusing credentials an adapter does not declare it can present;
- sanitising adapter errors;
- keeping caller-key outcomes out of shared credential health state;
- attributing each attempt and ledger row;
- propagating credentials and policy through panels and addressed consensus.

**The consumer owns:**

- Storing, encrypting and scoping keys by user or wallet. The gateway never sees a wallet or user id for credentials.
- Resolving the caller's keys per request, filling `credentials`, and setting `credential_policy: CallerOnly` for wallet-bound BYOK calls.
- Never serializing a request that carries credentials. Rebuild it after any transport hop.
- Revoking by not supplying the key, and ending in-flight calls by dropping the future or stream when a hard cut is required. Any cache of decrypted keys and its cross-instance invalidation is the consumer's.
- **Stopping use of a rejected key.** After S7 the gateway applies no lock, breaker vote or backoff to a caller key the provider rejected. After `RotateCredential` or `TokenExpired` the consumer must stop supplying that key; after an `AllGated { resume_after: Some(t) }` from a caller-key limit it must wait until `t` itself, because the next request is not gated.
- **Identifying which key was rejected.** `AllGated` carries selection skips only, not attempts. The consumer reads the rejected attempt from what it already persists: for a unary call, the `StoredTrace` passed to `GatewayStore` and `ExecutionObserver`, whose `attempts[]` carry `adapter`, `credential_source` and the fixed caller-refusal message; for a stream, the failed ledger row's `adapter`, `credential_source` and `error_type`. Join by `correlation_id`.
- Mapping no caller credential to a router whose operator credential lives in `headers` (Q14).
- Persisting ledger rows and traces through the existing `GatewayStore` trait. `InferenceCall.credential_source` is the new field to store if wallet binding needs it.
- In custom adapters: overriding `uses_router_credential` to `true` when the adapter reads the per-call key, mapping 401 and 429 to `Authentication` and `RateLimit`, and never placing the key in a URL or body.

**New consumer trait in this issue:** none. The only new extension point is `Model::uses_router_credential`.

## 7. Ordered slices

Rules for every slice:

- **Two commits per slice, both through the tracked hook; no `--no-verify`.** `.githooks/pre-commit` runs `make lint` (`cargo fmt --all --check` and `cargo clippy --workspace --all-targets -- -D warnings`) on every commit, so every commit must compile.
  - **Red commit:** the minimal skeleton (types, fields, variants, function signatures with behaviour-preserving bodies) plus the failing tests. It compiles and is lint-clean; the new tests fail at runtime on their assertions. A skeleton item not yet called from production code carries `#[expect(dead_code, reason = "wired in the next commit")]`. Run the new tests, confirm each fails for the stated reason, and name them in the commit body.
  - **Green commit:** the implementation. It removes every `#[expect]` from the red commit; an unfulfilled `expect` is itself a warning, so the hook enforces the removal.
- Before each green commit run `make lint`, `cargo test --workspace --locked`, `cargo test -p sensei-gateway --no-default-features --locked` and `cargo test -p sensei-gateway --features local --locked`.
- Engine tests go in `crates/gateway/src/engine/tests.rs` beside the existing per-call credential tests (`cap_config` at 3010, `Capturing` at 3073, `CapturingStreamer` at 3124, `collect_stream` at 4124).
- Assertions on persisted rows and traces use `RecordingStore` (`engine/tests.rs:7917-7931`). `InMemoryStore` cannot serve them: its only whole-row read is by `session_id`, which consensus legs and most test requests do not carry.
- Overwrite `docs/CHECKPOINT.md` after each commit.

### S0. Async-job adapters return the normalised variants (G9; prerequisite)

**Failing tests first** (wiremock, in each adapter's test module, one table per adapter over 400, 401, 402, 403, 429 and 500):

- `replicate_submit_maps_status_like_every_other_adapter`, and the same for `kling`, `fal`, `runway`, `luma`: 401 is `Authentication`, 429 is `RateLimit` carrying `Retry-After`, the rest are `ProviderError { status: Some(code) }`.
- `<adapter>_poll_maps_status_like_submit` for `replicate`, `kling`, `fal`, `flux`, `runway`, `luma`.
- `base.rs`: `post_json_bearer_maps_401_and_429_to_their_variants`, `get_json_bearer_carries_the_status`.
- `fal_result_maps_status_like_submit`: fal has a third leg, the result fetch, which is the same request with the same key and is mapped with the other two.
- Amended after the S0 review, `async_job.rs`: `a_throttled_poll_is_waited_out_and_the_job_completes`, `a_throttled_poll_waits_as_long_as_the_provider_asked`, `a_throttle_that_never_clears_ends_as_the_rate_limit_not_a_timeout`, `a_throttle_longer_than_the_budget_is_returned_at_once`, `only_a_throttle_is_waited_out`, and three for `retry_while_throttled`. `fal_mock.rs`: `fal_waits_out_a_throttled_poll_and_returns_the_job`, `fal_waits_out_a_throttled_result_fetch_and_returns_the_finished_job`.

**Files:** `cloud-providers/src/base.rs` (`post_json_bearer`, `get_json_bearer` route non-success through `error_from_response`), `replicate.rs`, `kling.rs`, `fal.rs`, `flux.rs`, `async_job.rs`. Job-terminal failures and parse failures keep `status: None`.

**A throttled poll is waited out (amended after the S0 review).** The mapping above made a poll-leg 429 a `RateLimit`, which the engine answers with a timed lock and a fallover whatever `fallback_triggers` holds (`execute.rs`, `lockout::classify`). On a poll the job has already been accepted, and on fal's result fetch it has finished, so returning the first 429 abandoned a billed job and started a second on the next candidate. `poll_until_complete` now treats a `RateLimit` from the status closure as "still running": it sleeps `max(poll_interval, Retry-After)` and polls again, and returns the `RateLimit` only when that wait does not fit in what is left of `max_wait` (`RouterConfig.timeout_ms`). A poll throttled until the budget is spent ends as that `RateLimit`, not as `Timeout`. `retry_while_throttled` gives fal's result fetch the same wait under the same budget. 401, 402, 403 and 5xx still end the job on the first answer. The 429 row of each `<adapter>_poll_maps_status_like_submit` table still holds: the fixture's `Retry-After` (7s) is longer than its `timeout_ms` (5s), which `tests/common/mod.rs` asserts at compile time.

**Accept when:** the tables pass. Behaviour change for operator keys, listed in the changelog: a 401 or 429 from these adapters now locks out, dead-routers and falls over like every other adapter, so a request no other candidate serves ends in `AllGated` where it ended in `AllAttemptsFailed { retryable: true }`. Breaker votes, corrected after the S0 review (`circuit_breaker_gate.rs`, `is_client_error`, exempts only `InputRejected`, `InvalidRequest` and a `ProviderError` with a 4xx status): a 401 or 429 counts as a failure on a poll, as it did when it was `status: None`, and now on a submit too, where as `ProviderError { status: Some(401 | 429) }` it cast none; any other 4xx on a poll leg (400, 402, 403, 404) no longer casts a vote. `engine/async_job_tests.rs` pins the terminal error, the lock and the vote for 400, 401, 402 and 429 on both legs through a real `ReplicateAdapter`.

### S1. One credential seam for unary and stream (fixes G1)

**Failing tests first:**

- `a_streamed_per_call_credential_lands_in_the_bearer_slot_on_a_bearer_router`: router configured with an operator `bearer_token`; the streamer captures `cfg.bearer_token`. Asserts it equals the caller value and the operator token was never seen. Red today.
- `a_streamed_401_on_a_bearer_router_is_token_expired_and_locks_nothing`: asserts terminal `StreamEvent::Error.code == "token_expired"`, no `ProviderSwitch` to a second router, and `gw.model_lockout.get(endpoint)` is `None`. Red today.
- Unit tests in `engine/credential.rs`:
  - `resolve_puts_a_caller_key_in_the_api_key_slot`
  - `resolve_puts_a_caller_key_in_the_bearer_slot_on_a_bearer_router`
  - `resolve_borrows_the_router_config_when_the_request_carries_no_credential`
  - `resolve_never_mutates_the_candidate_config`

**Files:** new `engine/credential.rs`; `engine/mod.rs`; `engine/execute.rs` (remove the inline override and `downgrade_for_bearer`); `engine/stream.rs` (remove the inline override; call `dispatch_chat_stream`); `engine/dispatch.rs` (signature change; each of the eight arms obtains the config via `for_adapter`; new `dispatch_chat_stream`); the two stale doc comments named in 2.2.

In this slice `for_adapter` always returns `Ok`, `sanitize` does the bearer downgrade only, and `resolve` has only the first two rows of the 3.1 table without slot clearing.

**Accept when:**

- Both stream tests pass.
- `rg -n "router_config" crates/gateway/src/engine -g '!*tests*'` matches only `credential.rs` and code inside `#[cfg(test)]` modules. Today it also matches `execute.rs:442, 451` and `stream.rs:270, 275`.
- `rg -n "credentials" crates/gateway/src/engine -g '!*tests*'` shows no read of `request.credentials` outside `credential.rs`.
- Existing tests are unchanged and green: `per_call_credential_reaches_the_adapter`, `per_call_credential_reaches_the_stream_adapter`, `a_401_on_a_bearer_router_is_a_refresh_signal_not_a_lockout`, `a_401_on_a_byok_router_still_locks_out`.
- If #239 has changed `dispatch_capability`'s signature or arms by then, rebase onto it first; the `&AttemptAuth` parameter is mechanical.

### S1b. A caller attempt carries no operator key slot (I2)

**Failing tests first:**

- `engine/credential.rs`:
  - `a_caller_attempt_clears_the_operators_env_key_on_an_api_key_router`
  - `a_caller_attempt_clears_the_operators_api_key_and_env_key_on_a_bearer_router`
  - `a_caller_attempt_on_a_bearer_router_is_still_bearer_kind`: a 401 still downgrades to `TokenExpired`.
- Engine, real `OpenAIAdapter` against wiremock: `a_caller_attempt_sends_the_callers_key_and_no_operator_key_slot` captures the full header set and asserts the operator's key value appears in no header.
- `operator_headers_are_sent_unchanged_on_a_caller_attempt`: pins the documented `headers` limitation (Q14) so it cannot change by accident.

**Files:** `engine/credential.rs`.

**Accept when:** the tests pass.

### S2. Attribution (G7)

**Failing tests first:**

- Kernel:
  - `credential_source_serializes_snake_case`
  - `an_attempt_without_a_credential_source_decodes_and_omits_the_field`
- Store: `a_ledger_row_without_a_credential_source_decodes`
- Engine, with `RecordingStore`:
  - `a_served_attempt_names_the_caller_credential_it_presented`
  - `an_attempt_on_the_routers_own_key_is_attributed_to_the_operator`
  - `a_fallback_from_a_caller_key_to_an_operator_key_is_visible_per_attempt`: chain `[A with credential, fails 500 with a trigger; B without]`; attempts read `[Caller, Operator]`.
  - `the_ledger_row_records_which_credential_served`: unary success and failed terminal row.
  - `a_streamed_ledger_row_records_which_credential_served`: served, mid-stream failure and exhausted rows. Streamed calls have no `Attempt` or `StoredTrace` to assert on.

**Sites that must be set (a missed one is an unattributed row):**

| Literal | Sites |
|---|---|
| `Attempt {` | `execute.rs:493` (no adapter), `:560` (success), `:659` (failure) |
| `InferenceCall {` | `execute.rs:305, 580`; `stream.rs:433, 566, 726` |

**Files:** `kernel/src/types/credential.rs`, `trace.rs`, `lib.rs`; `gateway/src/store.rs`; `engine/execute.rs`; `engine/stream.rs`; every other `Attempt {` and `InferenceCall {` literal in the workspace (`rg -n "Attempt \{|InferenceCall \{" crates -g '*.rs'`); `tests/reexport_paths.rs`.

**Accept when:** the tests pass, and JSON for a row with `None` is byte-identical to before.

### S3a. Policy types and the defaulted request field (no behaviour)

**Failing tests first** (kernel):

- `credential_policy_defaults_to_operator_fallback_and_is_absent_from_the_wire`
- `caller_only_round_trips_as_snake_case`
- The `Debug` field-enumeration guard, extended with `credential_policy`
- A `HumanAction::ProvideCredential` Display assertion with exact text
- `skip_reason.rs`: `a_missing_caller_credential_is_terminal_and_names_the_remedy` (exact Display, `Terminal(ProvideCredential)`)

**Files:** `kernel` `credential.rs`, `request.rs`, `error.rs`, `lib.rs`; `gateway/src/skip_reason.rs`; every `InferenceRequest` literal (mechanical; sweep command in 2.2); the three live docs with a literal; `tests/reexport_paths.rs`.

**Accept when:** the tests pass and the whole existing suite is green with no edit other than the added literal field. Nothing reads the policy yet.

### S3b. The selection gate (G2)

**Failing tests first:**

- `gates/credential.rs`:
  - `caller_only_skips_a_router_without_a_caller_credential`
  - `caller_only_admits_a_router_with_one`
  - `operator_fallback_admits_everything`
- `selection.rs`: `the_caller_credential_gate_reports_ahead_of_the_health_gates`: a candidate that is circuit-open and has no caller credential reports `CallerCredentialRequired`. The existing pins at `selection.rs:1936` and `:1979` stay green.

**Files:** new `gates/credential.rs`; `gates/mod.rs` (`SelectionCtx`); `selection.rs` (`CallerCredentialScope`, `SelectionCriteria`, `admit` at `:409`, gate registration and its comment); `engine/mod.rs` (`selection_criteria_for`); every `SelectionCriteria` and `SelectionCtx` literal; `tests/reexport_paths.rs`.

**Accept when:** the tests pass and default-policy behaviour is unchanged.

### S3c. Engine guard, remedy precedence, revocation (G2, I2, I3)

**Failing tests first:**

- `engine/credential.rs`: `resolve_refuses_caller_only_without_a_credential`
- `engine/exhaustion.rs`:
  - `provide_credential_is_reported_when_it_is_the_only_remedy`
  - `a_missing_caller_credential_yields_to_a_remedy_from_another_candidate`: skip with `ProvideCredential` plus contribution `Terminal(RotateCredential)` gives `RotateCredential`, in either order.
- Engine. Each test counts adapter invocations and gives the router an operator `api_key`:
  - `caller_only_never_dispatches_on_the_operator_key`: asserts `AllGated { resume_after: None, human_action: Some(ProvideCredential), .. }`, a `skipped` entry naming the candidate, and zero calls.
  - `caller_only_serves_only_candidates_the_caller_has_a_key_for`
  - `caller_only_does_not_fall_back_to_an_operator_keyed_router_after_a_caller_401`: chain `[A with caller key, 401; B without]`. Asserts `AllGated { resume_after: None, human_action: Some(RotateCredential), .. }`, `skipped` names B with the caller-credential reason, and B's adapter saw zero calls.
  - `caller_only_applies_to_a_direct_router_and_model_request`
  - `a_caller_only_stream_never_dispatches_on_the_operator_key`: asserts `gw.execute_stream(&req).await` is `Err(GatewayError::AllGated { resume_after: None, human_action: Some(ProvideCredential), .. })` with zero adapter calls. It must not use `collect_stream`, which panics on `Err` (`tests.rs:4124-4135`).
  - `a_caller_only_stream_whose_only_key_is_rejected_ends_all_gated`: caller key present, 401, no other eligible candidate; the stream starts and its terminal event has `code == "all_gated"` and `resume_after == None`.
  - `a_caller_only_panel_slot_without_a_caller_key_fails_closed`
  - `a_credential_absent_from_the_next_request_is_not_reused`: call 1 with a key succeeds; call 2 `CallerOnly` without it is `AllGated`; the adapter saw exactly one call.
  - `a_credential_absent_from_the_next_request_uses_the_operator_key_only_under_operator_fallback`
  - Keyless router (a router with no operator key; Q11), with a stub that returns the missing-key `Authentication` when its config has no key:
    - `a_keyless_router_without_a_caller_key_is_skipped_under_caller_only`: `ProvideCredential`, zero calls, no lock.
    - `a_keyless_router_without_a_caller_key_fails_as_before_under_operator_fallback`: missing-key `Authentication`, source `Operator`, terminal lock written. Pins existing behaviour.

**Files:** `engine/credential.rs`, `engine/exhaustion.rs` (aggregation and its comment), `selection.rs` (the "keeps the FIRST terminal remedy" comment), `engine/execute.rs`, `engine/stream.rs`.

**Accept when:** the tests pass, and `a_budget_skip_is_reported_ahead_of_the_window` is unchanged and green.

### S3d. Unusable credential values are rejected before the wire (G3, G10, I7)

**Failing tests first:**

- `engine/util.rs`: a table test `validate_credentials_rejects_unusable_values` over empty, whitespace-only, leading space, trailing newline, embedded `\r`, embedded NUL, DEL, non-ASCII, and `oauth:` followed by each of those; and `validate_credentials_ignores_entries_for_unconfigured_routers`.
- Engine:
  - `an_empty_per_call_credential_is_an_invalid_request`: unary and stream.
  - `a_per_call_credential_with_a_control_character_is_an_invalid_request`: unary and stream; the message names the router and not the value.
  - `a_malformed_per_call_credential_never_reaches_the_wire_or_cools_the_router`: real `OpenAIAdapter` against wiremock with a key ending in `\n`. Asserts `InvalidRequest`, zero requests received, no cooldown entry for the router, breaker closed.

**Files:** `engine/util.rs`, `engine/execute.rs`, `engine/stream.rs`.

**Accept when:** the tests pass.

### S4. Only adapters that declare it receive a per-request credential (G3, I8)

**Failing tests first:**

- Kernel: `a_model_does_not_present_router_credentials_unless_it_says_so`
- `engine/credential.rs`:
  - `a_caller_credential_for_an_adapter_that_does_not_declare_it_is_rejected`: `InputRejected`; the message names the adapter and not the key.
  - `an_operator_configured_key_on_such_an_adapter_is_left_alone`
- Engine, with a stub adapter that does not override:
  - `a_per_call_credential_for_an_undeclared_adapter_falls_back_and_casts_no_health_vote`: served by the next candidate, stub never invoked, breaker closed, no lock.
  - The stream equivalent.
  - `caller_only_never_serves_from_an_adapter_that_ignores_the_key`: `CallerOnly`, the only candidate is the stub with a caller entry; result is `AllAttemptsFailed { retryable: false }` and zero calls.
- `gateway/src/adapters/noop.rs`: `the_noop_adapter_does_not_present_router_credentials`
- `cloud-providers`:
  - `bedrock_does_not_present_router_credentials`, constructed as that module's existing tests construct the adapter.
  - One `<adapter>_presents_router_credentials` per overriding struct in the first four rows of 3.3.
- `gateway` (feature `cloud`): `every_adapter_the_facade_builds_presents_router_credentials`: one router per kind the facade builds (`facade.rs:284-381`); asserts `uses_router_credential()` for each registered adapter. This catches a key-reading adapter that was missed, including any generated by the `openai_compat` macro (`openai_compat/mod.rs:277-298`).

**Files:** `kernel/src/adapters/capability.rs`; `engine/credential.rs`; one `fn uses_router_credential(&self) -> bool { true }` in each of `cloud-providers/src/{openai, grok, together, huggingface, ollama, gemini, cloudflare, stability, recraft, fal, flux, replicate, runway, luma, kling}.rs`, `systemone/mod.rs` and `anthropic/mod.rs`; the engine test stubs that capture a per-call credential (`Capturing`, `CapturingStreamer` and any later ones), which gain the same one-line override without a change to any test body.

No file in `local-providers` changes: the in-process adapters, `BedrockAdapter` and `NoopAdapter` inherit `false`. That matters because none of the local adapter modules is compiled by the per-slice commands (they sit behind `llama-cpp`, `ort`, `kokoro` and the uncompilable `fastembed` placeholder, `local-providers/src/adapters/mod.rs:8-36`), so an override there could not have been tested.

**Accept when:** the tests pass under the default feature set, `--no-default-features` and `--features local`.

### S5. Sanitise adapter errors (G4, I4, I5)

**Failing tests first:**

- `engine/credential.rs`:
  - `sanitize_removes_the_exact_credential_from_every_message_field`: table over `Authentication`, `TokenExpired`, `ProviderError`, `InputRejected`, `Unsupported`, `InvalidRequest`, `InvalidConfig`, `ModelUnavailable`, `Timeout`.
  - `sanitize_preserves_variant_and_status`
  - `sanitize_replaces_a_caller_refusal_body_with_a_fixed_message`: table over `Authentication`, `TokenExpired`, `ProviderError` 401, 402 and 403.
  - `sanitize_preserves_the_classification_of_a_caller_403`: for a credits, a quota and a plain-forbidden body, `classify(sanitize(e)) == classify(e)`.
  - `sanitize_keeps_a_caller_400_body_but_scrubs_the_key`
  - `sanitize_keeps_an_operator_401_body_but_scrubs_the_key`
  - `sanitize_scrubs_the_bare_token_of_an_oauth_credential`
  - `sanitize_scrubs_a_key_resolved_from_api_key_env`
  - `sanitize_scrubs_the_operators_key_on_a_caller_attempt`: secrets come from the original candidate config, not the cleared clone.
  - `sanitize_withholds_a_message_containing_a_short_secret`
  - `sanitize_strips_the_url_from_a_network_error_that_carries_the_key_and_keeps_the_variant`: a connection-refused request to a closed local port with the secret in the query; asserts the result is still `Network`, its `Display` lacks the secret, and `should_trigger_fallback` and the stream error code are unchanged.
- Engine, with a stub that echoes the presented key in its error and `RecordingStore` wired:
  - `a_provider_echoing_the_per_call_credential_never_reaches_the_caller_the_ledger_or_the_trace`: asserts the secret is absent from `err.to_string()`, `format!("{err:?}")`, the JSON of `attempts_detail`, the JSON of `WireError::from_gateway`, and the JSON of every recorded `InferenceCall` and `StoredTrace`.
  - `a_streamed_setup_error_echoing_the_credential_is_scrubbed`: all events and the ledger rows.
  - `a_mid_stream_error_echoing_the_credential_is_scrubbed`
  - `a_provider_echoing_the_operator_key_is_scrubbed_too`
  - `a_scrubbed_network_fault_still_cools_the_router`
  - `a_rejected_caller_key_is_identifiable_from_the_stored_trace`: under `OperatorFallback`, walk `[A caller key 401; B operator key 401]`. The trace's attempt for A has `credential_source: Caller` and the fixed message; B's has `Operator` and the provider body. The stream variant asserts the same on the failed ledger row.
  - `a_per_call_credential_never_appears_in_any_span_or_event`: extend the `SpanCapture` subscriber at `tests.rs:10078` to record event fields; run a success, a failure and an exhaustion. Run it once with the stub and once with a real `OpenAIAdapter` against a wiremock server that echoes the key in a 500 body.

**Files:** `engine/credential.rs`; `engine/dispatch.rs` (the `sanitize` call inside both dispatch functions); `engine/stream.rs` (the mid-stream error at `:361`).

**Accept when:** the tests pass; `rg -n "\.sanitize\(" crates/gateway/src/engine -g '!*tests*'` shows exactly three call sites; and `rg -n "api_key|bearer_token" crates/cloud-providers/src` has been read to confirm no adapter writes the key into a URL or request body.

### S6. Credentials are never serialized (G5, I6)

**Precondition (Q4):** confirm with both consumers (torii, smith-platform) that no hop serializes a credential-bearing `InferenceRequest` or `WireRequest`. This could not be checked from the gateway checkout. No in-repo code journals a serialized request (the orchestrator builds requests from its own payload, `orchestrator/src/executor/support.rs:685-720`), so in-repo the change is preventive. If a consumer does serialize, stop and bring that fact back before building this slice; no other slice depends on it.

**Failing tests first** (kernel `request.rs` and `wire.rs`):

- `a_request_carrying_credentials_refuses_to_serialize`: asserts the exact error text.
- `the_refusal_does_not_echo_the_credential`
- `a_request_without_credentials_serializes_byte_identically`
- `credentials_still_deserialize_from_the_wire`
- `a_wire_request_carrying_credentials_refuses_to_serialize`
- Engine: `a_wire_request_with_credentials_still_deserializes_and_executes`: JSON in, the adapter captures the caller key.

**Files:** `kernel/src/types/request.rs`; `kernel/src/types/wire.rs` (module doc: the JSON is byte-identical to what Rust callers serialize, except that `credentials` is accept-only and a Rust caller cannot serialize a request that carries it).

**Accept when:** the tests pass and the existing round-trip tests are unchanged.

### S7. Health isolation for caller-key attempts (G6, I7)

**Failing tests first:**

- `engine/credential.rs`: `is_caller_fault_covers_every_4xx_class_error`: table over `Authentication`, `TokenExpired`, `RateLimit`, `ProviderError` 400, 401, 402, 403, 404, 422, 429, `InvalidRequest`, and a reqwest builder error (built offline with an invalid header value); and false for `ProviderError` 500, `ProviderError { status: None }`, `Timeout`, and a real transport error.
- `gates/lockout.rs`:
  - `the_lockout_sink_ignores_caller_credential_outcomes`: a failure writes no entry; a success does not clear an existing terminal lock.
  - `the_lockout_gate_admits_a_locked_endpoint_for_a_caller_credential`
  - `the_advisory_deadline_honours_retry_after_and_falls_back_to_the_policy_base`, `the_advisory_deadline_is_none_for_a_terminal_reason`
- `engine/mod.rs` (`dispatch_outcome`):
  - `a_caller_fault_on_a_caller_key_reaches_no_recorder`: the table above, with a counting recorder.
  - `a_caller_key_limit_returns_an_advisory_deadline_without_a_recorder`
  - `a_server_fault_on_a_caller_key_still_reaches_the_recorders`: 500, timeout, transport.
  - `a_caller_fault_on_the_operator_key_still_reaches_the_recorders`
- Engine:
  - `one_callers_rejected_key_does_not_lock_the_endpoint_for_the_next_caller`: A gets a 401; B with a different key is dispatched to the same endpoint first and succeeds; no lock; breaker closed with zero failures; no failed reliability sample.
  - `caller_key_client_errors_leave_no_health_trace`: real `OpenAIAdapter` against wiremock, table over 400, 401, 402, 403 and 429. After each: no lock, breaker closed, `performance_stats` shows no failure, no cooldown.
  - The same table through one async-job adapter (`ReplicateAdapter`), which is only green because of S0.
  - `an_operator_key_lockout_does_not_block_a_caller_with_their_own_key`
  - `a_caller_with_a_key_is_served_by_a_keyless_router_that_is_locked` (Q11)
  - `a_caller_key_rate_limit_pauses_the_caller_and_writes_no_lock`: asserts `AllGated { resume_after: Some(t), .. }` with `t` derived from the 429's `Retry-After`, and an empty lockout store.
  - `a_caller_key_success_does_not_clear_an_operator_lock`: unary and stream. This is the test that fails if a success site hard-codes `caller_credential: false`.
  - `a_streamed_401_on_a_caller_key_locks_nothing`
  - `a_mid_stream_failure_on_a_caller_key_writes_no_lock`

**Implementation:**

- `is_caller_fault(err)` in `engine/credential.rs`: `classify(err).is_some()`, or `TokenExpired`, or `ProviderError { status: Some(400..=499) }`, or `InvalidRequest`, or `Network(e)` with `e.is_builder()`. The rule is by source and status class, not by variant, so it holds for an adapter that never returns `Authentication`.
- `ModelLockoutPolicy::advisory_deadline(err, now)` in `gates/lockout.rs`. The `Gateway` keeps the policy value it already builds the sink from (`engine/mod.rs:1363`) and the stream clones it beside `recorders`.
- `dispatch_outcome` gains the policy. When `outcome.caller_credential` and the error is a caller fault it calls no recorder and returns the advisory deadline.
- `ModelLockoutSink::on_outcome` returns `None` when `o.caller_credential`. That covers the outcomes that still reach recorders: a caller-key success must not clear an operator lock. A caller-key success still reaches the breaker and the performance recorder; it is evidence about the endpoint.
- `ModelLockoutGate::evaluate` admits when the router is in `x.caller_credentials.routers`.
- Set `caller_credential` from `AttemptAuth::source()` at all six sites: `execute.rs:521, 619` and `stream.rs:310, 377, 537, 652`. A missed site is a health-vote leak.

**Files:** `gates/mod.rs`, `gates/lockout.rs`, `engine/credential.rs`, `engine/mod.rs`, `engine/execute.rs`, `engine/stream.rs`, and every `AttemptOutcome {` literal.

**Accept when:** the tests pass, and `a_401_on_a_byok_router_still_locks_out` (operator-key path) is unchanged and green.

### S8. Addressed consensus carries the caller's credentials (G8)

**Failing tests first:**

- Kernel: `inherit_caller_credentials_copies_credentials_and_policy_and_nothing_else`
- Consensus, with `RecordingStore` where rows are asserted:
  - `an_addressed_consensus_presents_the_callers_credentials_on_every_leg`: debate, synthesizer, judge and quorum adapters each capture the caller key.
  - `a_caller_only_consensus_never_dispatches_a_leg_on_the_operator_key`
  - `consensus_legs_are_attributed_to_the_caller_credential`: each leg's ledger row has `credential_source: Caller`.
  - `execute_consensus_without_a_caller_behaves_as_before`
- Panel: `a_panel_presents_the_callers_credentials_in_every_slot`

**Files:** `kernel/src/types/request.rs`; `gateway/src/engine/consensus.rs` (the body of `execute_consensus` moves to a private function taking `Option<&InferenceRequest>`; `execute_consensus_addressed` passes `Some(request)`). No `lib.rs` change and no new entry point.

**Accept when:** the tests pass and the existing consensus, panel and purpose tests are unchanged.

### S9. Docs, changelog, site, follow-ups

See section 8. File the vault follow-up issue (TTL and user-keyed scoping for `TenantKeyCache`) and record its number in this spec and in `docs/features/vault/byok-vault.md`.

**Accept when** all of these pass, quoted as CI runs them (`.github/workflows/ci.yml:260-282, 377-384, 413`):

- `python3 scripts/docs-paths-check.py`
- `cargo test -p sensei-gateway --test docs_sync --test docs_sync_capabilities --locked`
- `RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps --locked`
- `bun run check && bun run test && bun run build` in `site/` (`bun test` is Bun's own runner and is not the same thing)
- `cargo llvm-cov -p sensei-gateway --lcov --output-path target/lcov.info --fail-under-lines 80`

## 8. Docs, changelog and CI gates

| Surface | Change |
|---|---|
| `docs/CHANGELOG.md` (Unreleased) | One entry per slice. Call out the source breaks in 2.2 to 2.5 and these behaviour changes: async-job adapters return `Authentication` and `RateLimit` (S0); a streamed per-call credential lands in the bearer slot and a streamed bearer 401 is `TokenExpired` (S1); unusable credential values are `InvalidRequest` (S3d); a per-request credential for Bedrock, a local engine, `noop` or an undeclared custom adapter is `InputRejected` (S4); fixed caller-refusal messages and key scrubbing (S5); serialize refusal (S6); caller-key attempts neither write nor are gated by lockouts, and a router named in `credentials` bypasses the lockout gate (S7); addressed consensus legs present the caller's credentials (S8). State what compound paths still do not inherit (3.4). |
| `docs/llms/upgrading.md` ("develop (unreleased)") | A row, each stating the action, for: `InferenceRequest.credential_policy`; `Attempt` and `InferenceCall.credential_source` (add a store column or the field is dropped); `HumanAction::ProvideCredential`; `SkipReason::CallerCredentialRequired`; `SelectionCriteria`, `SelectionCtx` and `AttemptOutcome` fields; `Model::uses_router_credential` (custom adapters that read the per-call key must return `true`); the serialize refusal, labelled a runtime break with the exact error text; the three behaviour changes under the default policy (S1 stream slot, S4 `InputRejected`, S7 lockout bypass). |
| `docs/features/vault/byok-vault.md`, `docs/features/vault/README.md`, `crates/vault/README.md` | The two policies; a `CallerOnly` scenario beside the existing "empty means platform keys" one; revocation semantics including the in-flight residual and cancel-by-drop; the caveat that `TenantKeyCache` is tenant-keyed, process-local and has no TTL, with the follow-up issue number; keyless BYOK routers (Q11). |
| `docs/features/routing/model-lockout.md` (line 36 and the scenario at 218-221) | Caller-credential attempts neither write nor are gated by lockouts; the advisory deadline. Replace the "one gateway entity per tenant" statement for the BYOK case. |
| `docs/features/routing/circuit-breaker.md` | A 4xx-class failure on a caller key casts no vote. |
| `docs/features/routing/fallback-chains.md`, `routing-and-selection.md` | The new gate, its position and why it sits ahead of the health gates; the `SelectionCriteria` block at `routing-and-selection.md:117-127` gains `caller_credentials`; `InputRejected` for an undeclared adapter; no fallback onto operator keys under `CallerOnly`; the `ProvideCredential` precedence rule. No new `GatewayError` variant, so the variant-row gate in `docs_sync_capabilities.rs` is unaffected. |
| `docs/features/inference/capabilities-and-adapters.md` | Add `credential_policy` to its `InferenceRequest` literal; document `uses_router_credential`. |
| `docs/features/catalog/configuration.md:56-74`, `docs/features/inference/providers.md:43-48` | Fix the stale precedence to `bearer_token > api_key > api_key_env`; describe the per-request override and slot clearing; state that an operator credential in `headers` is incompatible with per-request credentials; mark Bedrock, local engines and `noop` as refusing them. |
| `docs/llms/README.md`, `configuration.md`, `custom-adapters.md`, `quickstart.md`, `recipes.md` | Add `credential_policy` to the literals. For adapter authors: `uses_router_credential`, map 401 and 429 to their variants, never put the key in a URL or body. The site copies these at prebuild; do not edit the site copies. |
| `docs/skills/using-gateway/SKILL.md` section 7 | Policy, attribution, the never-serialized rule, the consumer duties in section 6. |
| `docs/non-rust-surface.md:55-57` | Add `credential_policy?`; state that `credentials` is accept-only: the sidecar reads it, and Rust types refuse to serialize it. Stream consumers read the remedy from `message` only. |
| `README.md`, `site/src/lib/data.ts:98`, `site/src/routes/llms.txt/+server.ts:15` | Update the BYOK blurbs only if their wording becomes inaccurate. |
| `docs/CHECKPOINT.md` | Overwritten per commit. |

No release is cut by this work. Versions move only through `make bump`.

**Coordination with sibling issues (predictions, not facts):**

- #239's text names no files. If #239 changes `dispatch_capability`'s signature or arms, whichever lands second rebases; the `&AttemptAuth` parameter is mechanical.
- #241 should consume `credential_source`, and extend `inherit_caller_credentials` into a caller-context helper covering `auth`, `budget` and the session fields rather than add a second propagation path. It also inherits these open items: quota and budget on consensus legs, and BYOK for unaddressed consensus, purposes and orchestrator runs.

## 9. Open questions

Q4 gates S6 only. Q13 and Q14 need the issue owner's sign-off before S9 documents them as the contract. No other question blocks the build; each has a recommended default.

| # | Question | Default |
|---|---|---|
| Q1 | Add a key-reference field and a `CredentialResolver` port so the gateway resolves keys per attempt? | No, not in #240. Revisit when orchestrator runs need BYOK: a durable run cannot carry plaintext, so a resolver is the right shape there. |
| Q2 | Should `CallerOnly` be the default policy? | No. `OperatorFallback` stays the default so existing consumers are unchanged. The requesting platform sets `CallerOnly` explicitly. |
| Q3 | Under `CallerOnly`, may keyless local routers serve? | No. They are skipped like any router without a caller credential. A consumer wanting local fallback sends a separate `OperatorFallback` request. |
| Q4 | Refuse to serialize non-empty `credentials`, or silently skip the field? **Does any consumer hop serialize a credential-bearing request?** | Refuse, once both consumers confirm no hop does. A silent skip turns a round-tripped BYOK request into an operator-key request under the default policy. |
| Q5 | Replace the provider's body for caller-key 401, 402 and 403? | Yes. The cost is losing the provider's prose for BYOK refusals; variant and classification are kept. Operator-key refusals keep their body with exact-value scrub only. |
| Q6 | A secret shorter than 8 bytes? | Withhold the whole message when it occurs. Short shared tokens are normal for self-hosted servers (`--api-key` on sglang and llama-server), and replacing a short substring would mangle unrelated text. |
| Q7 | Add `credential_source` to `StreamEvent::Done`, or `human_action` to `StreamEvent::Error`? | No. Adding a field to a struct variant breaks every consumer match. Stream consumers read the source from the ledger row and the remedy from `message`. Let #241 decide. |
| Q8 | Inherit `auth` (and so quota) onto consensus legs in #240? | No. It would introduce N reservations per consensus and partial spend on a mid-consensus refusal, while the caller's `budget` would still be silently ignored and concurrent legs would all pass the same delta-0 check (`engine/mod.rs:1020-1035`, `panel.rs:33-43`). That needs #241's design. |
| Q9 | Reject `credentials` keys that name no configured router? | No. Consumers pass a tenant's whole map. Under `CallerOnly` a typo fails closed anyway. |
| Q10 | Express `CallerOnly` through `RoutingPreferences.only.routers` instead of a new field (no literal break)? | No. That is consumer discipline, yields an untyped `NoCandidates`, and collides with the user's own routing preferences. |
| Q11 | Is a configuration-only design enough: a second router id on the same adapter kind with no operator key (gh#201, `config.rs:13-24`), with no `CredentialPolicy`? | No, but keyless routers are supported and recommended alongside `CallerOnly`. Alone, a keyless router fails a keyless request with the untyped missing-key `Authentication` (`base.rs:204-209`), which today writes a terminal lock on the endpoint for every caller (`lockout.rs:39, 411-425`), and it does nothing for chains that mix keyless and operator-keyed routers. The trade-off accepted is the `CredentialPolicy` surface in exchange for a typed `ProvideCredential`, no lock, and fail-closed across a whole chain. Behaviour is pinned in S3c and S7. |
| Q12 | Add `execute_consensus_as_caller` and `execute_purpose_as_caller`? | No. No consumer has asked, and neither entry point drops a credential today. Add them with #241's caller-context helper if a consumer needs wallet-bound purposes. |
| Q13 | Is "revocable with immediate effect" satisfied by next-request revocation, with in-flight calls ending only by drop or timeout, and with the vault cache TTL tracked as a follow-up? | Yes, subject to sign-off. The alternative is a cancellation token threaded through every adapter poll loop, which is a larger change than the rest of #240. |
| Q14 | Enforce the `headers` limitation? An operator credential in `RouterConfig.headers` is sent alongside a caller's key and the call is attributed `Caller`. | Document only, subject to sign-off, because this touches budget integrity. The engine cannot tell which headers are credentials. The enforcing alternative is an operator-declared list of credential header names dropped on caller attempts: new config surface, deferred until an operator actually carries a key in `headers`. |
| Q15 | Accept the fail-closed `uses_router_credential` default, which makes consumer adapters that read the per-call key return `InputRejected` until they add a one-line override? | Yes. The opposite default serves a `CallerOnly` request on ambient auth whenever an adapter author forgets. |

## Appendix: Rejected findings

Findings not listed here were adopted as written. These were adopted in part, superseded by another finding, or corrected against the code.

| Finding | Disposition |
|---|---|
| Add `NoopAdapter` and the five local adapters to S4 with an override to `false`; add heavy-feature clippy commands so the local overrides compile | Superseded by the finding that inverts the default. With `uses_router_credential` defaulting to `false`, `NoopAdapter`, Bedrock and every local adapter need no edit, so there is no uncompiled override to verify and the `fastembed` placeholder (gh#7) is not touched. `NoopAdapter` still gets a test. |
| Move `credential_source` attribution (S2) to #241 | Rejected. Issue #240 asks for scoping "so platform can bind keys to wallets"; which credential served is the minimum fact for that, and the spec's own out-of-scope row excludes only attribution beyond "which key served". S7 and the rejected-key lookup also read the source. The store-column cost is now stated in 2.3 and the upgrading row. |
| Include failed-attempt router ids and sources in `AllGated` diagnostics | Not adopted; the finding offered the trace lookup as an alternative and that is what section 6 specifies. `AllGated.skipped` is a list of prose strings, so it would not give the consumer a programmatic answer, while the `StoredTrace` and ledger row already do. Pinned by `a_rejected_caller_key_is_identifiable_from_the_stored_trace`. |
| For sanitize step 4, decide classification on the original error before converting `Network` to `ProviderError`, or drop the step | Superseded. Step 4 now uses `reqwest::Error::without_url()`, which keeps the `Network` variant, so nothing is reclassified. |
| Add an operator-config way to mark auth headers, or clear them on caller attempts | Not adopted; the finding's other option (restrict I2 to the three key slots and document) is taken, with the enforcing design recorded as Q14 for sign-off. |
| Give `TenantKeyCache` a bounded TTL in this work | Not adopted; the finding's other option (a tracked follow-up issue, filed in S9) is taken. The requesting consumer vaults platform-side. |
| Scrub the exact credential from response content and stream chunks | Not adopted; the finding's other option (a justification) is taken in I5 and backed by the S5 acceptance check that no adapter writes the key into a URL or body. |
| Apply the fixed-message replacement to "any caller-source 401/403 regardless of variant", and treat Gemini's invalid-key 400 like a 401 | Adopted for 401, 402 and 403. Not for 400: a 400 is indistinguishable from a malformed request, and replacing every 400 body would discard validation errors the caller needs. Gemini's 400 behaviour is also not verifiable from this repository. A caller-key 400 reaches no recorder (the source-based rule) and keeps its body with the exact value scrubbed; the residual is stated in section 4. |
| "Six of the adapters never produce those variants" | Corrected: five never do. `flux` maps its submit leg through `error_from_response` (`flux.rs:138-140`); only its poll leg returns `ProviderError { status: None }` (`flux.rs:163-169`). S0 covers all six poll legs. |
| `AttemptOutcome` stream sites at `stream.rs:308, 375, 535, 650` | Corrected: the literals are at `stream.rs:310, 377, 537, 652` (the other numbers are the enclosing call lines). Both reviewers agree on four stream sites and two unary sites. |
| "Six" frozen files under `docs/superpowers/` match the literal sweep | Corrected: seven match at `e374e4b` (one spec and six plans). The total of 30 files and 64 sites is confirmed. |
| Keep `auth` inheritance and reject a consensus that sets `budget` | Not adopted; the finding's other option (narrow S8 to credentials and policy, withdraw I10, move `auth` and budget semantics to #241) is taken. |
