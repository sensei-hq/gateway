# Spec: gateway #239 — structured output for verdict calls (validated replies, typed failures)

Repository root for every path below: `/Users/Jerry/Developer/gateway-239-241` (origin/main, `e374e4b`). Nothing here has been built or run. Claims about existing code come from reading it in this pass, and where a slice rests on a read-but-unreproduced claim, its red test is the check. Two things are blocked on input this phase could not supply: live provider credentials (S0) and two decisions from the user or smith-platform (Q1, Q5 in §9).

---

## 1. Problem and scope

### 1.1 What is already delivered (gh#97, v0.15.0) — reuse, do not rebuild

- Request surface: `ResponseFormat::{JsonSchema{name,schema,strict}, JsonObject}` and `ToolChoice::{Auto,None,Required,Specific}` on `Payload::Chat` and `ChatRequest`, carried unchanged by `to_chat_request` on unary and streaming paths.
- Wire translation: the OpenAI-compatible core (openai, grok, together, ollama, huggingface) and Gemini translate both fields.
- Chain handling: `ModelConfig.supports_structured_output` + `CapabilityGate` skip, and `GatewayError::Unsupported` always falls back (`error.rs:306-316`).
- Model used: `InferenceResponse.model` (registry id of the winning candidate), `attempts[].adapter` / `api_model_id`, `StreamEvent::Done{model}`. This is incomplete for a caller-pinned model on a chain walk (G10).

### 1.2 The real gaps this spec closes

| # | Gap | Slice |
|---|---|---|
| G1 | No typed error for a malformed or schema-violating reply; it returns `Ok(success:true, content)` | S1, S5 |
| G2 | The gateway never parses or validates a reply against the requested schema | S3, S4, S5 |
| G3 | A paid-but-invalid reply has no accounting home on the unary path, and no surface carries its cost to the caller | S2, S5, S7, S10 |
| G4 | Anthropic has no `response_format` path at all | S8 |
| G5 | Gemini receives the schema as `responseSchema`, an OpenAPI-3.0 subset, while the request type documents it as JSON Schema | S0, S9 |
| G6 | Streaming has no validation, and an invalid reply would be delivered before it could be rejected | S7 |
| G7 | `execute_panel` reports a bad schema once per slot; `execute_consensus_addressed` silently drops `response_format` and `tool_choice` | S10 |
| G8 | The orchestrator would retry a billed rejection uncharged (`stream_error_to_gateway` maps unknown codes to a retryable `ProviderError`) | S11 |
| G9 | No engine-level tests for this surface; docs absent or stale | every slice, S12 |
| G10 | The recorded `api_model_id` is the candidate's, not the model sent, when the caller pins `request.model` on a chain walk (`execute.rs:428-432` vs `:564`) | S6 |

### 1.3 Explicitly out of scope

Each item below is a deliberate cut, not an omission. The first five were slices in the previous draft and are to be filed as their own issues, each with its own breaking note.

| # | Deferred item | Why it is not in #239 |
|---|---|---|
| F1 | `Unsupported` is health-neutral and non-retryable (was S4). Read, not reproduced: `dispatch_outcome` filters only `InputRejected` (`engine/mod.rs:1391-1396`) and `contribution_for` sends everything `classify` does not know to `HardFailure` (`exhaustion.rs:56-66`) | Pre-existing since gh#103; the issue does not ask for it. Until it lands, §3 rule 4 tells operators to flag models rather than rely on attempt-and-fall-back |
| F2 | `tool_choice` consistency check: `Required`/`Specific` without a matching tool is `InvalidRequest`; Bedrock's silent drop on empty `tools` (was S5), plus per-adapter `ToolChoice` mapping pins | A new breaking rejection the issue does not ask for |
| F3 | The `response_format` schema is counted by the cost and window estimators (was S7) | Shifts budget and window gating for every schema request. **Budget-relevant:** the pre-call estimate under-counts a large schema today; actual spend is still recorded from provider usage |
| F4 | Doc repairs unrelated to this change: `request.rs:294` misplaced comment, `docs/non-rust-surface.md` `InferenceResponse` field list, `tool-calling.md` Anthropic streaming claims, `recipes.md` stale `Payload::Chat` literal | Separate concern |
| F5 | Charging a billed rejection inside the orchestrator, and agent/planner output schemas with a bounded repair turn (gh#97 leftover) | Needs a journal record for a failed call's usage (§9 Q6). S11 refuses the request instead |
| F6 | Billed tokens on the terminal event of a mid-stream provider fault; pricing of a caller-pinned model on a chain walk (priced at the candidate's rate today) | Pre-existing accounting gaps found while reading; **budget-relevant**; overlap with gateway #241 |

Also out of scope:

- **Fallback after an invalid reply.** A billed attempt is terminal (§4.2).
- **Chain handling for forced `tool_choice`.** `tool_choice` is forwarded per adapter exactly as gh#97 shipped it. A provider that rejects a forced choice returns its 400, which stops the walk unless `ProviderError` is a listed trigger. This change adds no capability flag for it. The issue asks for structured output "e.g. response_format json_schema / tool_choice"; `response_format` is the mechanism delivered across chains, and the docs steer verdict calls to it (§3 rule 5, Q15).
- Bedrock native structured output; grammar-constrained output on llama.cpp / embedded-llama. Both stay a typed `Unsupported`.
- Structured verdicts for the consensus judge (`RoleSpec` schema).
- Provider-reported model snapshot id on the response (Q5).
- Schema rewriting or dialect translation; lenient parsing (code-fence stripping); an opt-out from validation.
- New `Payload::Chat` / `ChatRequest` / `InferenceResponse` / `ModelConfig` / `FallbackTrigger` fields or variants.
- Wallet caps and general per-request cost attribution. Those belong to gateway #241, which states "attribution even on failed/rejected calls". This spec delivers the minimum that makes a rejected structured reply attributable (§2.3–2.5) and must not be widened into #241.

---

## 2. Public API changes

All in `crates/kernel/src/types/` (`error.rs`, `wire.rs`, `request.rs`). This is the whole public delta.

### 2.1 Failure vocabulary (`error.rs`)

```rust
/// One schema violation, located in the CALLER'S schema. Never carries reply text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SchemaViolation {
    /// JSON Pointer to the schema keyword that failed (`/properties/verdict/enum`).
    /// At most 256 chars, cut on a char boundary.
    pub schema_path: String,
}

/// Why a reply did not satisfy the request's `response_format`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum StructuredOutputFailure {
    /// No text content.
    Empty,
    /// The reply stopped at the token cap (`FinishReason::Length`) and is not a complete JSON document.
    Truncated,
    /// The content is not a JSON document. Position only, never the text.
    NotJson { line: usize, column: usize },
    /// The content parsed as JSON but violates the schema. At most 8 entries; `total` is the full count.
    SchemaMismatch { violations: Vec<SchemaViolation>, total: usize },
}
```

There is deliberately **no instance path**. A JSON Pointer into the reply is built from the reply's own object keys, so under `additionalProperties: {..}` or `patternProperties` it carries model-generated text into every string derived from the error. `schema_path` contains only caller-authored schema text. Both types are `#[non_exhaustive]`, so a sanitised instance location can be added later without a break. `SchemaViolation::new(schema_path)` exists because the gateway crate constructs it across the crate boundary.

`Display for StructuredOutputFailure` is gateway-authored text only, with no paths:

- `empty reply`
- `truncated at the token cap`
- `not valid JSON (line L column C)`
- `schema mismatch (N violations)`

### 2.2 The rejection and its `GatewayError` variant (`error.rs`)

```rust
/// A reply the provider produced, and billed, that the gateway refused.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StructuredOutputRejection {
    /// Router that served the reply.
    pub adapter: String,
    /// Registry model id: the id a success puts on `InferenceResponse.model`.
    pub model: String,
    /// The model id that was sent on the wire (S6).
    pub api_model_id: String,
    pub failure: StructuredOutputFailure,
    /// Normalised finish reason (lets a caller tell `content_filter` from `stop`).
    pub finish_reason: Option<crate::types::io::FinishReason>,
    /// Tokens the provider reported. `None` only when the adapter reported none.
    pub usage: Option<crate::types::cost::TokenUsage>,
    /// Priced cost. `None` when the model has no pricing or no usage.
    pub cost: Option<crate::types::cost::Cost>,
    /// Every step of the walk, ending with the rejected attempt.
    pub attempts_detail: Vec<crate::types::trace::Attempt>,
}
```

```rust
    /// The provider answered and billed, but the reply does not satisfy the
    /// request's `response_format` (gh#239). Raised by the engine, never by an
    /// adapter. Never falls back and is never retryable: every further attempt
    /// is another paid call, and that decision belongs to the caller. A caller
    /// that meters its own budget MUST charge what `billed()` returns.
    #[error("structured output from adapter '{}' model '{}' is invalid: {}", .0.adapter, .0.model, .0.failure)]
    StructuredOutputInvalid(Box<StructuredOutputRejection>),
```

- **Boxed on purpose.** The eight fields inline would roughly triple `GatewayError` and trip `clippy::result_large_err` (128-byte threshold) on every `Result<_, GatewayError>` in this workspace and in every consumer that runs clippy with `-D warnings`. The repo already boxes for this reason (`routing: Option<Box<RoutingDecision>>`, `StepOutcome::Done(Box<..>)`). There is no `clippy.toml` and no `result_large_err` allow anywhere in the tree. S1 adds a kernel test asserting `size_of::<GatewayError>() < 128` so the next variant cannot regress it. The size itself was not re-measured in this pass.
- Keep the four-space variant indentation. `docs_sync_capabilities.rs:108-116` scans for a four-space indent followed by an upper-case identifier and reads the name up to the first non-alphanumeric, so a tuple variant is found.
- `StructuredOutputRejection::new(..)` is provided because the struct is `#[non_exhaustive]` and built in the `gateway` crate.

Classifier answers (exhaustive matches or lists, updated in the same commit):

| Site | Answer |
|---|---|
| `GatewayError::should_trigger_fallback` | `false`, added to the never-fallback arm |
| `GatewayError::is_retryable` | `false` (it is a `matches!` list; no code change, add a test) |
| `error_code` (`wire.rs`) | `"structured_output_invalid"` |
| `stream_error_code` (`crates/gateway/src/engine/util.rs`) | `"structured_output_invalid"` |

### 2.3 One accessor every metering `Err` arm calls (`error.rs`)

```rust
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct BilledFailure<'a> {
    pub adapter: &'a str,
    pub model: &'a str,
    pub api_model_id: &'a str,
    pub usage: Option<&'a TokenUsage>,
    pub cost: Option<&'a Cost>,
}

impl GatewayError {
    /// `Some` when this error describes a call the provider billed. A consumer
    /// that reserves or commits spend outside `GatewayStore` calls this in
    /// EVERY `Err` arm, wildcard arms included, and commits what it returns
    /// instead of releasing its reservation.
    pub fn billed(&self) -> Option<BilledFailure<'_>>;
}
```

`Some` for `StructuredOutputInvalid` only, today. A consumer with a wildcard `Err(e) => release()` arm compiles unchanged after this release. The accessor turns that into one line that stays correct when a later variant also becomes billed. See I3 for what this does and does not guarantee.

### 2.4 `WireError` carries the bill (`wire.rs`)

```rust
pub struct WireError {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
}
```

`WireError::from_gateway` fills both from `billed()`. JSON for every other error is byte-identical. No `WireError { .. }` struct literal exists anywhere in the tree outside its own constructor.

### 2.5 `StreamEvent::Error` carries the bill (`request.rs`)

```rust
    Error {
        code: String,
        message: String,
        resume_after: Option<chrono::DateTime<chrono::Utc>>,
        /// Tokens the provider billed for a reply the gateway refused.
        /// `Some` only for `code == "structured_output_invalid"` in this release.
        tokens: Option<TokenUsage>,
        /// Priced cost of those tokens. `None` when the model has no pricing.
        cost: Option<f64>,
    },
```

`StreamEvent` derives only `Debug, Clone` (`request.rs:973`), so there is no serde attribute to add. Every other `Error` construction passes `None, None`. Sites to edit: six in `engine/stream.rs` (`:496`, `:770`, `:777`, `:785`, `:806`, `:813`), the kernel test at `request.rs:2297`, and the full-field pattern at `crates/orchestrator/src/executor/dispatch.rs:1546`, which gains `..`.

### 2.6 Back-compat

Breaking (source):

- `GatewayError` gains a variant. Exhaustive `match`es in torii and smith-platform need an arm. Same convention as `InputRejected` (0.12.0).
- `StreamEvent::Error` gains two fields. A pattern or constructor that names all fields without `..` stops compiling.
- `WireError` gains two public fields. A struct literal built outside the kernel stops compiling.
- `GatewayError` is **not** marked `#[non_exhaustive]`. The `gateway` crate matches the kernel enum exhaustively on purpose (`stream_error_code`), and the attribute would force wildcard arms there and delete that compile-time gate.

Breaking (behaviour):

- A request with `response_format` whose reply is not conforming JSON returns `Err(StructuredOutputInvalid)` instead of `Ok` with raw content. Requests without `response_format` are byte-identical.
- A `response_format` schema that is not a valid JSON Schema, or that needs an external `$ref` / `$schema`, is `InvalidRequest` before any provider call.
- A streamed request with `response_format` delivers no `Chunk` until the reply has completed and validated (§4.3).
- **Anthropic candidates are now attempted for `JsonSchema`.** Before, every Anthropic candidate returned `Unsupported` and the walk always fell past it. Now a model that cannot honour `output_config.format` returns a provider 400, which stops the walk unless `ProviderError` is a listed trigger. Operator action: set `supports_structured_output: false` on such models, or add the `ProviderError` trigger.
- **Gemini** (only if S0 confirms, see S9): the schema moves from `generationConfig.responseSchema` to `generationConfig.responseJsonSchema`. A caller that sent an OpenAPI-dialect schema (upper-case `type` values, `nullable: true`) must rewrite it as JSON Schema. Upper-case types are refused before any call. `nullable` is not a JSON Schema keyword and is ignored by validation, so a `null` reply to such a field is a billed rejection.
- **`JsonObject` means a JSON object on every provider.** Gemini's mime-type-only mode can return an array; that is now a billed `StructuredOutputInvalid`.
- `execute_panel` with an invalid schema returns `Err(InvalidRequest)` once, instead of `Ok(PanelResponse)` whose every slot holds the same error.
- `execute_consensus_addressed` with `response_format` or `tool_choice` on the payload returns `InvalidRequest` instead of silently dropping them.
- The orchestrator refuses to dispatch a request carrying `response_format` (S11).
- `Attempt.api_model_id` and `InferenceCall.api_model_id` record the model that was sent. They differ from before only when the caller pins `request.model` on a chain walk (S6).

Ledger semantics: on the **unary** path a `CallStatus::Failed` row and a failed `Attempt` can now carry non-zero tokens and cost. Streams already write that for a mid-stream fault (`stream.rs:433-483`). A rejected reply advances token and cost quota counters, not only `Requests`.

No serde change to any other existing type.

---

## 3. Behaviour per adapter / provider

Reply validation is done once, in the engine, for every provider (§4). The table is the request side.

| Adapter | `ResponseFormat::JsonSchema` | `ResponseFormat::JsonObject` | `tool_choice` | Change |
|---|---|---|---|---|
| openai, grok, together, ollama, huggingface (OpenAI-compatible core) | `response_format: {type:"json_schema", json_schema:{name, schema, strict?}}`; `strict` is serialised only when `true` (`openai_compat/convert.rs:83-88`) | `{type:"json_object"}` | `auto`/`none`/`required`/function | None. S8 adds the missing `strict` wire assertions |
| gemini | `responseMimeType=application/json` + **`responseJsonSchema`** (schema verbatim), if S0 confirms; otherwise unchanged `responseSchema` and the row is documented "unverified" | mime type only; the gateway requires an object | `toolConfig.functionCallingConfig` (unchanged) | S9, gated on S0 |
| anthropic | **New:** `output_config: {format: {type:"json_schema", schema}}` on `chat` and `chat_stream`. `name` and `strict` have no wire field and are not sent | `Unsupported{adapter:"anthropic", what:"response_format json_object"}` before any HTTP call | Unchanged mapping | S8 |
| bedrock | `Unsupported{what:"response_format"}`, the first statement of `chat` and `chat_stream` (`bedrock/mod.rs:198`, `:292`) | Same | Unchanged | Tests only (S9) |
| llama.cpp, embedded-llama | `Unsupported{what:"tools/vision/structured output"}` (unchanged) | Same | Same | None |
| noop | Ignores the fields and returns its degraded placeholder (`usage: None`, `degraded: true`). The engine passes it through as `Ok(success: false)`, exactly as today; it is never validated and never described as billed | Same | n/a | None; pinned by an S5 test |

Rules that hold for every row:

1. **No silent degradation of `response_format`.** A provider either receives the constraint or the adapter returns a typed `Unsupported` that falls back. A reply that reaches the caller as `Ok` with `success: true` has been validated. This rule does not cover `tool_choice` (F2).
2. **No schema rewriting.** The caller's schema goes to the provider verbatim. A schema outside a provider's accepted subset is that provider's 400, surfaced as today's `ProviderError{status: Some(400)}`. Subsets to document, not enforce:
   - OpenAI strict and Anthropic require `additionalProperties: false` on every object.
   - Anthropic rejects recursive schemas, `minimum` / `maximum` / `multipleOf`, `minLength` / `maxLength`, and `additionalProperties` set to anything but `false`. `output_config.format` returns 400 when combined with citations. Source: https://platform.claude.com/docs/en/build-with-claude/structured-outputs.
   - Gemini, read from Google's public docs on 2026-12-15 and not exercised: `responseSchema` is "a select subset of an OpenAPI 3.0 schema object"; `responseJsonSchema` takes JSON Schema. The structured-output guide lists `additionalProperties`, `type: ["string","null"]`, `$ref`, `enum`, `required`, `minimum` / `maximum`, and says unenforced constraints (`minLength`, `maxLength`, `uniqueItems`, …) are stripped silently rather than rejected. A Gemini reply can therefore violate a constraint the caller wrote, and gateway validation is what catches it.
3. **No hardcoded versions.** The Anthropic change adds no header, beta flag or version constant. The request goes out under the existing operator-overridable `anthropic-version` (`anthropic/mod.rs:60-64`). An operator who needs a beta flag sets `anthropic-beta` in `RouterConfig.headers`. In API-key mode that value is forwarded as-is. **In OAuth mode it replaces the default OAuth marker rather than adding to it** (`anthropic/mod.rs:68-77`, `:90-92`), so an OAuth router must list both values, comma-separated.
4. **Operator config.** `supports_structured_output` keeps its default of `true`, and the library's own template sets it `true` for every model (`catalog/presets.rs:179`). The default is a claim the operator must verify per model. Set it `false` on:
   - Bedrock and local models;
   - Anthropic models that predate structured outputs, and Claude Fable / Mythos models in an organisation using customer-managed encryption keys (structured outputs are unavailable there);
   - any OpenAI-compatible server that accepts `response_format` on the wire but does not honour it. The OpenAI-compatible core forwards the field to every server on that wire, including the preset groq and deepseek routers.

   Until F1 lands, flagging is preferable to attempt-and-fall-back: an attempted `Unsupported` casts a breaker failure vote on a healthy endpoint (read, not reproduced).
5. **Forced `tool_choice` on Anthropic is model-dependent.** Several current Claude models reject `tool_choice` `any` / `tool` with a 400 (same public documentation). The gateway keeps the mapping and surfaces the provider's 400; there is no chain handling for it (§1.3). Docs steer schema-shaped output to `response_format`.

---

## 4. Error model

### 4.1 When validation runs

A request has an **output contract** when `Payload::Chat.response_format` is `Some`.

- The contract is compiled once per call, before selection and before `reserve_quota`, in `execute`, `execute_stream` and `execute_panel`. A compile failure is `GatewayError::InvalidRequest`: no candidate is tried, no quota is reserved, no ledger row is written.
- The `InvalidRequest` message never contains validator prose, which quotes the offending schema fragment with no size bound. It is one of two fixed shapes:
  - `response_format schema is not a valid JSON Schema (keyword '<kw>' at '<schema pointer, ≤256 chars>')`
  - `response_format schema needs an external reference; external $ref and $schema are disabled`
- `JsonObject` is checked as the schema `{"type":"object"}`, so both variants share one code path. The contract type is JSON Schema; draft selection follows `$schema`, with the validator's default when absent. `format` stays an annotation (the validator's default).
- **Which replies are checked.** A reply is validated unless it is an intermediate tool turn: the request declared at least one tool, **and** `tool_choice` is not `Some(ToolChoice::None)`, **and** the reply carries tool calls. Every other reply to a contract request has its content checked. A tool-call reply to a request that declared no tools is therefore checked, and fails as `Empty` when it has no text.
- A degraded reply (`success: false`, the noop placeholder) is returned as today and is not validated.
- The check is strict: the whole `content`, after trimming ASCII whitespace, must be one JSON document. No code-fence stripping, no prefix or suffix tolerance, no repair.
- Check order:
  1. Content `None` or blank: `Empty`.
  2. Parse fails and `finish_reason == Some(Length)`: `Truncated`.
  3. Parse fails otherwise: `NotJson{line,column}` from the `serde_json` error position.
  4. Schema errors: `SchemaMismatch` with the first 8 schema paths and the total.
- `strict` keeps its meaning (a provider hint). Gateway validation does not depend on it.

### 4.2 What falls back, what is retried

| Error | Falls back down the chain | `is_retryable` | Health recorders | Exhaustion contribution |
|---|---|---|---|---|
| `StructuredOutputInvalid` | **Never**, whatever `fallback_triggers` or `allow_fallback` say | `false` | The attempt is recorded as a **success** (the endpoint answered); the error reaches no recorder | n/a; it is the terminal error |
| `Unsupported` | Always (unchanged) | `false` (unchanged) | Unchanged (F1) | Unchanged (F1) |
| `InvalidRequest` (bad schema) | Never; raised before the walk | `false` | None | n/a |
| Provider 400 on a schema or feature it rejects | Only if `ProviderError` is a listed trigger (unchanged; `error.rs:325-327`) | per existing rules | unchanged | unchanged |

Why an invalid reply is terminal: the ledger writes one `InferenceCall` row per `execute`, attributed to the last attempt. If a billed attempt could be followed by another, its spend would have no row. Making the billed failure the last attempt by construction means the existing single row carries all the spend.

**The way past an endpoint that keeps failing.** Because a rejection is not a health failure, an endpoint that systematically ignores the schema stays the chain primary. Three things address that:

- The caller's retry sets `routing.ignore` (`CandidateSet { routers, models }`) from the error's `adapter` / `model`, and the next `execute` is served by the next candidate. This is tested (S5).
- Every rejection writes a ledger row and a failed `Attempt` whose error string starts with the stable prefix `structured_output_invalid:`, and emits one `tracing::warn!` with `adapter`, `model`, `api_model_id` and `kind`. Operators group rows by `adapter` / `model` to find endpoints to flag `supports_structured_output: false`.
- The generic "all attempts failed" warn (`execute.rs:291-295`) is not emitted for a rejection.

### 4.3 What the caller receives

- **Unary:** `Err(GatewayError::StructuredOutputInvalid(..))` directly, not wrapped in `AllAttemptsFailed`, `AllGated` or `ModelNotReady`. It takes precedence over all three at the end of the walk. `err.billed()` returns the usage and cost.
- **Streaming:** with a contract, `Chunk` events are **held inside the gateway** until the stream completes.
  - On a pass they are released in their original order, then `Done`.
  - On a rejection they are dropped, and the stream ends with `StreamEvent::Error { code: "structured_output_invalid", message, resume_after: None, tokens, cost }`. Rejected content never leaves the gateway.
  - `ProviderSwitch` events are emitted live as today.
  - A consumer sees no bytes between stream open and completion, so idle timeouts must allow for a whole generation.
  - Held memory is bounded by the provider's output cap.
- **Panel:** the slot's `result` is `Err(StructuredOutputInvalid)`; other slots are unaffected; `total_cost` includes the billed rejection.
- **Sidecar wire:** `WireError{code:"structured_output_invalid", message, usage, cost}`.

---

## 5. Security and integrity invariants

| # | Invariant | Structural enforcement | Test |
|---|---|---|---|
| I1 | Every billed reply produces exactly one gateway ledger row with the tokens and cost the provider reported, whether or not the reply is accepted | A rejected reply ends the walk (`StepOutcome::Rejected` breaks the loop), so it is always `attempts.last()`, which the existing failed-row builder reads (`execute.rs:305-334`). The failed `Attempt` carries `tokens` and `cost`. Streaming records the row before the terminal yield | S5 `an_invalid_structured_reply_is_recorded_with_the_tokens_and_cost_the_provider_billed`; S7 `a_streamed_rejection_terminal_carries_the_billed_tokens_and_cost` |
| I2 | A rejected reply's quota reservation is **committed with actuals**, never released and never left held | The `Rejected` path reaches `commit_quota` through the recorded failed row and has no route to `release_quota` when a store is attached | S5 `a_rejected_reply_commits_its_reservation_exactly_once_with_the_provider_actuals` (recording store double); S7 mirror |
| I3 | The bill travels with the failure on every surface. The gateway's own ledger and quota cannot be bypassed by a caller-chosen schema. A consumer's separate ledger is charged only if the consumer reads the bill; the library cannot force that, so it makes it one call | Unary: `GatewayError::billed()`. Stream: `tokens` / `cost` on the terminal `Error`, present with or without a store. Wire: `usage` / `cost` on `WireError`. Rejected stream content is never delivered, so there is no "free answer" to meter | S2 `billed_is_some_only_for_a_billed_variant`; S5 `a_wildcard_error_handler_that_calls_billed_charges_a_rejected_reply`, `a_rejection_carries_its_cost_with_no_store_attached`; S7 `a_streamed_rejection_carries_its_cost_with_no_store_attached`, `a_streamed_invalid_structured_reply_yields_no_content_chunks` |
| I4 | The gateway spends nothing on a request it can prove is malformed | Contract compile runs before selection and before `reserve_quota`; the panel compiles once before fan-out | S5 `an_invalid_schema_is_refused_before_any_provider_call`; S10 `a_panel_with_an_invalid_schema_fails_once_before_any_slot_runs` |
| I5 | No reply text and no unbounded caller text reaches a log, a persisted string or an error message | `StructuredOutputFailure` holds positions and schema pointers only; it has no instance path. `Display`, and therefore `Attempt.error`, `InferenceCall.error_type`, `StreamEvent::Error.message`, `WireError.message` and the `tracing` event, is gateway-authored: kind and count. The compile error reports keyword and a capped schema pointer, never validator prose | S3/S4 sentinel tests with the sentinel as a **property name** under `additionalProperties` and `patternProperties`; S4 `an_invalid_schema_message_does_not_echo_schema_values`; S5 and S7 sentinel-as-key tests over `Debug`, `Display`, `attempts_detail[].error`, row `error_type`, and the stream message |
| I6 | Validating a schema never performs network or filesystem I/O, even when another crate in the consumer's graph unifies `resolve-http` / `resolve-file` back on | The validator is built with an explicit deny-all retriever. The tests run with those features **enabled** through `[dev-dependencies]`, so a missing retriever is red | S4 `an_external_ref_is_refused_with_zero_connections`, `an_external_metaschema_is_refused_with_zero_connections`, `a_file_ref_to_a_readable_schema_is_refused`, `an_id_relative_ref_is_refused` |
| I7 | Fail closed: a reply the gateway could not validate is never returned as `Ok` with `success: true` | The contract is `Option<OutputContract>` compiled from the payload; `Some` is the only state for a `response_format` request, and the `Ok` arm cannot return `Done` without passing `check` or meeting the intermediate-tool-turn rule of §4.1. Consensus refuses the fields it would drop | S5 `a_non_json_reply_to_a_schema_request_is_a_typed_error_not_content`, `a_tool_call_reply_to_a_request_without_tools_is_validated`; S10 `addressed_consensus_refuses_a_response_format_it_cannot_honour` |
| I8 | A size regression of the error type is caught in the kernel | `size_of::<GatewayError>() < 128` | S1 `gateway_error_stays_below_the_large_err_threshold` |
| I9 | The orchestrator cannot retry or under-charge a billed rejection | It refuses to dispatch a request carrying `response_format` on both metered paths; `structured_output_invalid` maps to a non-retryable error | S11 `the_orchestrator_refuses_to_dispatch_a_response_format_request`, stream mirror, `a_structured_rejection_stream_code_is_not_retryable`, and a source scan |
| I10 | Pattern keywords in a caller schema cannot cause catastrophic backtracking on model output | The validator is built with `jsonschema::PatternOptions::regex()`. `fancy-regex` (the backtracking engine) is still compiled into the dependency unconditionally, so this rests entirely on the builder option; the lookaround test is the guard | S4 `a_pattern_keyword_is_validated_with_the_linear_time_engine` |
| I11 | The recorded model is the model that was sent | One `outbound` value feeds `ChatRequest.model`, `Attempt.api_model_id`, the ledger row and the rejection | S6 tests |

Secrets: credentials are untouched by this change. No new error embeds a header, key or provider response body.

---

## 6. Library vs consumer boundary

**The library owns:**

- Translating `response_format` to each provider's wire shape, or returning a typed `Unsupported`.
- Compiling the contract, validating the reply, holding streamed content until it validates, and raising the typed error.
- Building the `InferenceCall` row, `Attempt` list and `ExecutionTrace` with real tokens and cost for a rejected reply, and handing them to the store.
- Ending the quota reservation with `commit` on a recorded row.
- Putting the bill on every failure surface (§2.3–2.5).

**The consumer owns (no new trait method; `GatewayStore` remains the only seam):**

- Persistence of rows and traces. With no store nothing is recorded, as today. The bill is still on the error and on the stream terminal.
- **Its own budget ledger.**
  - A consumer that reserves and commits spend outside `GatewayStore` calls `err.billed()` in every `Err` arm and commits the cost rather than releasing.
  - On streams it reads `tokens` / `cost` from the terminal `Error` exactly as it reads them from `Done`.
  - A consumer that derives spend from `InferenceCall` rows confirms its rollups include `Failed` rows with non-zero `cost_usd`.
  - The streamed row write is bounded at 2 s and dropped beyond that (`record_call_bounded`, `stream.rs:847-860`); the terminal event carries the cost regardless.
- Product policy on who pays. Gateway #241 says rejected generation attempts stay free to the end user; that is the platform absorbing an attributed cost, which this change makes attributable.
- Repair policy: re-prompt, raise `max_tokens` on `Truncated`, or retry with `routing.ignore` naming the model that failed. Each retry is a new `execute` call.
- Authoring a JSON Schema inside the subset of every provider in its chain.
- Operator config: `supports_structured_output: false` where §3 rule 4 says so.

---

## 7. Ordered slices

Conventions for every slice:

- Two commits: the failing test(s) first (a compile failure counts as red; record the red output), then the implementation.
- A characterisation test that is green on arrival is committed in the red commit of the slice that depends on it, never as a slice of its own. Its commit message names the local mutation that turned it red.
- Run `make lint` and the slice's tests before each green commit; run `make check` and `make cov-check` before S12's final commit.
- Tests carry a doc comment naming the defect they redden on.
- Each behaviour-changing slice adds its own line to `docs/CHANGELOG.md` "Unreleased" and its row to the new `docs/llms/upgrading.md` section created in S1.
- Overwrite `docs/CHECKPOINT.md` on the first commit (it still describes the #156 handoff) and keep it current, under 40 lines, after each commit.

### S0 — Live dialect probe (gate for S9 and for the provider table)

No library code. Add `crates/cloud-providers/tests/structured_output_live.rs`: `#[ignore]`d tests that read each provider's key **and model id** from the environment and skip when either is absent, so no model is hardcoded.

Each test sends one reference verdict schema through the real adapter and asserts the provider accepts the request and the reply passes `serde_json` parsing plus a hand check of the required keys:

```json
{"type":"object","additionalProperties":false,
 "required":["verdict","confidence","reasons","note"],
 "properties":{
  "verdict":{"type":"string","enum":["pass","fail","inconclusive"]},
  "confidence":{"type":"number"},
  "reasons":{"type":"array","items":{"type":"object","additionalProperties":false,
    "required":["code","detail"],
    "properties":{"code":{"type":"string"},"detail":{"type":"string"}}}},
  "note":{"type":["string","null"]}}}
```

Probes:

- OpenAI with `strict: true`.
- Anthropic `output_config.format`; this runs after S8 exists, so its row is filled then.
- Gemini with `responseSchema`, and again with `responseJsonSchema`.
- Gemini `JsonObject` with a prompt that invites an array.

Record the matrix (accepted / rejected with status, date, model family) in a new `docs/features/inference/structured-output.md`, provider-table section only.

Pre-committed decision rules, so the build does not stall on the result:

- **Gemini `responseJsonSchema` accepts the reference schema:** S9 switches the field.
- **It does not, and `responseSchema` does:** S9 keeps `responseSchema`; the doc records that Gemini needs the schema inside its OpenAPI subset.
- **Neither accepts it:** stop and report. That is new information that invalidates §3's Gemini row, and the replacement to propose is a typed `Unsupported` for `JsonSchema` on Gemini.
- **A key is missing:** that row is recorded "unverified", the Gemini wire stays as shipped, the PR says so, and #239 is not closed for that provider until the row is filled.

Acceptance: the matrix is committed; S5 may start once the OpenAI and Gemini rows are filled or explicitly marked unverified.

### S1 — Typed error vocabulary (kernel)

Tests first:

- `error.rs`: `structured_output_invalid_never_falls_back_whatever_the_triggers`
- `error.rs`: `structured_output_invalid_is_not_retryable`
- `error.rs`: `structured_output_failure_display_is_kind_and_count_only` (one assertion per kind; asserts no `/` in the `SchemaMismatch` rendering)
- `error.rs`: `structured_output_failure_round_trips_as_tagged_json` (`{"kind":"not_json","line":1,"column":5}` and the `schema_mismatch` shape)
- `error.rs`: `gateway_error_stays_below_the_large_err_threshold` (record the measured size before and after in the commit message)
- `wire.rs`: `structured_output_invalid_has_a_stable_wire_code`
- `engine/util.rs`: `structured_output_invalid_has_a_stable_stream_code`
- Existing gate `the_fallback_table_answers_for_every_gateway_error_variant` goes red until the doc row exists.

Files:

- `crates/kernel/src/types/error.rs`, `crates/kernel/src/types/wire.rs`, `crates/gateway/src/engine/util.rs`
- `docs/features/routing/fallback-chains.md`: add the row `` | `StructuredOutputInvalid` | **never** | … ``. In the same table, correct the `Unsupported` row, which says "never" (`:177`) while the code says always (`error.rs:306-316`); the new structured-output page would otherwise contradict it.
- `docs/llms/upgrading.md`: add a new top section "0.16.x → next (unreleased) — structured output validation (gh#239)" in the existing three-column table format. Retitle the stale "develop (unreleased) — System One decisions in the executor" section (`:9`) to "0.12.x → 0.13.0"; its content shipped in v0.13.0 (`DecisionPlannerSelector` is in 5 files at that tag and 0 at v0.12.0).

Acceptance: workspace compiles; clippy `-D warnings` is clean with the boxed variant; the docs gate is green; no behaviour change yet.

### S2 — Billing surfaces (kernel)

Tests first:

- `error.rs`: `billed_is_some_only_for_a_billed_variant` (one sample of every other variant returns `None`; the rejection returns its usage and cost)
- `wire.rs`: `a_wire_error_for_a_rejection_carries_usage_and_cost`, `a_wire_error_for_any_other_error_serialises_code_and_message_only`, `a_wire_error_without_the_new_fields_still_deserialises`
- `request.rs`: update the existing `StreamEvent::Error` test (`:2297`) for the new fields

Files:

- `crates/kernel/src/types/error.rs`, `wire.rs`, `request.rs`
- `crates/gateway/src/engine/stream.rs` (six constructors pass `None, None`)
- `crates/orchestrator/src/executor/dispatch.rs:1546` (pattern gains `..`)
- `docs/non-rust-surface.md`: new wire code, `WireError {code, message, usage?, cost?}`, `Error {code, message, resume_after?, tokens?, cost?}`

Acceptance: workspace compiles; no behaviour change yet.

### S3 — Output contract, parse level (gateway)

New file `crates/gateway/src/structured.rs`:

```rust
pub(crate) struct OutputContract { /* private */ }

impl OutputContract {
    /// `Ok(None)` when the payload has no `response_format`.
    pub(crate) fn for_payload(payload: &Payload) -> Result<Option<Self>, GatewayError>;

    pub(crate) fn check(
        &self,
        content: Option<&str>,
        finish_reason: Option<FinishReason>,
    ) -> Result<(), StructuredOutputFailure>;
}
```

This slice implements `Empty`, `Truncated`, `NotJson` and the `JsonObject` object check with `serde_json` alone. **No new dependency.** A `JsonSchema` contract at this point checks only that the reply is one JSON document; S4 adds schema conformance.

Tests first (inline):

- `a_payload_without_response_format_has_no_contract`
- `a_conforming_document_passes`, including surrounding whitespace
- `a_fenced_document_is_not_json`
- `missing_or_blank_content_is_empty`
- `a_cut_off_document_at_the_token_cap_is_truncated`; the same text with `finish_reason: Stop` is `NotJson` with line and column
- `json_object_accepts_an_object_and_rejects_an_array` (`SchemaMismatch` with `schema_path: "/type"`, `total: 1`)
- `a_parse_failure_never_carries_the_reply_text` (sentinel in the reply; absent from `Debug` and `Display`)

Files: `crates/gateway/src/structured.rs`, `crates/gateway/src/lib.rs`.

Acceptance: tests green; `Cargo.lock` unchanged.

### S4 — Schema validation (gateway; proceeds on the Q1 default)

Dependency in `crates/gateway/Cargo.toml`:

- `[dependencies]`: `jsonschema = { version = "0.48", default-features = false }`
- `[dev-dependencies]`: the same crate with `resolve-http` and `resolve-file` **enabled**, plus whichever `tls-*` feature it needs to compile (`aws-lc-rs` and `ring` are both already in `Cargo.lock`). The workspace uses resolver 2, so dev-dependency features do not unify into a normal build, but they do unify into every test build. The I6 tests therefore run in the worst-case graph an embedding consumer could produce.

Measured offline against the local registry (jsonschema 0.48.5, `rust-version = 1.85.0`):

- 25 new packages by name with defaults off: bit-set, bit-vec, borrow-or-share, bytecount, data-encoding, email_address, fancy-regex, fluent-uri, fraction, jsonschema, jsonschema-regex, jsonschema-value, micromap, num, num-bigint, num-cmp, num-rational, ref-cast, ref-cast-impl, referencing, strum, strum_macros, unicode-general-category, utf_types, uuid-simd.
- Default features are `resolve-http`, `resolve-file`, `tls-aws-lc-rs`.
- Record the real lock delta, including anything the dev-only features add, in the commit message.

Build the validator through `jsonschema::options()` with:

- a deny-all `Retrieve` impl that sets a shared flag when invoked and returns an error; `for_payload` reads the flag to choose the fixed external-reference message, so that message is produced only when the gateway's own retriever refused;
- `PatternOptions::regex()`.

Violations are built from `schema_path()` only. `instance_path()` is never read. Compile errors are mapped from the error's keyword and schema location, never from its `Display`.

Tests first (inline in `structured.rs`):

- `a_schema_that_is_not_a_schema_is_an_invalid_request` (`{"type": 7}`)
- `an_invalid_schema_message_does_not_echo_schema_values` (`{"properties":{"a":{"type":"SENTINEL-schema-value"}}}`: sentinel absent; message ≤ 512 chars)
- `an_external_ref_is_refused_with_zero_connections`: a `$ref` to a local `TcpListener` that would serve a valid schema; assert `InvalidRequest` with the fixed external-reference message and zero accepted connections
- `an_external_metaschema_is_refused_with_zero_connections`: the same through `$schema`
- `a_file_ref_to_a_readable_schema_is_refused`: `file://` to a real temp file holding a schema that would compile
- `an_id_relative_ref_is_refused`: a relative `$ref` under an `$id` with an http base
- `a_local_defs_ref_compiles`
- `a_pattern_keyword_is_validated_with_the_linear_time_engine` (a lookaround pattern is `InvalidRequest`)
- `a_violation_reports_the_schema_pointer`
- `violations_are_capped_at_eight_with_the_true_total`
- `a_model_chosen_property_name_never_reaches_the_failure`: schema `{"type":"object","additionalProperties":{"type":"integer"}}`, reply `{"SENTINEL-key":"x"}`; sentinel absent from `Debug`, `Display` and the serialised failure. Repeat with `patternProperties`.
- `a_violation_never_carries_the_instance_value` (sentinel as a value)

Files: `crates/gateway/src/structured.rs`, `crates/gateway/Cargo.toml`, `Cargo.lock`.

Acceptance:

- tests green;
- `cargo build --locked`, the MSRV 1.91.1 job and `cargo audit` pass;
- `cargo tree -p sensei-gateway -e normal,features` shows no `resolve-http` / `resolve-file` on `jsonschema`.

### S5 — Unary enforcement and accounting (engine)

Implementation outline (`crates/gateway/src/engine/execute.rs`):

- In `execute`, after `validate_routing` (`:80`) and before `reserve_quota` (`:126`): `let contract = OutputContract::for_payload(&request.payload)?;`.
- `attempt_candidate` takes `contract: Option<&OutputContract>`. In the `Ok` arm, after `record_outcome(success: true)` and the cost fill, before the "inference succeeded" log: when a contract exists, `response.success` is true, and the reply is not an intermediate tool turn (§4.1), call `check`.
- On failure:
  - push `Attempt { status: Failed, tokens: response.usage.clone(), cost, error: Some(format!("structured_output_invalid: {failure}")), fallback_triggered: false, .. }`;
  - emit one `tracing::warn!` with `adapter`, `model`, `api_model_id`, `kind`;
  - return a new `StepOutcome::Rejected(Box<RejectedOutput>)`.
- In the walk, `Rejected` stores the value and `break`s.
- At exhaustion, when a rejection is held:
  - skip the readiness-probe block and the generic "all attempts failed" warn;
  - record the failed row through the existing builder (it already reads `last.tokens` and `last.cost`);
  - write the trace with `actual_cost: rejected.cost.clone()`;
  - `commit_quota` as today;
  - return `Err(StructuredOutputInvalid)` ahead of the `AllGated` / `AllAttemptsFailed` construction.
- Defensive: `contribution_for` maps a `StructuredOutputInvalid` returned by a custom adapter to a non-retryable contribution, not `HardFailure`.

Tests first (`crates/gateway/src/engine/tests.rs`, with a fake `ChatModel` that returns scripted content, usage and finish reason, records the `ChatRequest` it received and counts calls; plus `crates/gateway/src/dispatch.rs`).

Typed failure and pass-through:

- `to_chat_request_carries_response_format_and_tool_choice` (dispatch.rs; characterisation)
- `a_conforming_structured_reply_is_returned_unchanged`
- `a_non_json_reply_to_a_schema_request_is_a_typed_error_not_content`
- `a_schema_violating_reply_is_a_typed_error_naming_the_schema_paths`
- `a_truncated_structured_reply_reports_truncated_and_the_finish_reason`
- `a_request_without_response_format_is_not_validated`

Chain behaviour:

- `an_invalid_structured_reply_never_falls_back_even_with_every_trigger_listed`: two candidates, all triggers; the second adapter's call count is 0; the error is the typed variant
- `a_retry_that_ignores_the_rejected_model_is_served_by_the_next_candidate`: the second `execute` sets `routing.ignore` from the error's `model`; it returns `Ok` from candidate 2
- `a_structured_request_falls_past_an_unsupporting_candidate_and_names_the_model_that_answered` (characterisation)
- `a_chain_entry_flagged_without_structured_output_is_skipped_not_attempted` (characterisation)

Accounting:

- `an_invalid_structured_reply_is_recorded_with_the_tokens_and_cost_the_provider_billed`: one row; `CallStatus::Failed`; token columns equal the adapter's usage; `cost_usd > 0`; `error_type` starts with `structured_output_invalid:`; the trace's `actual_cost` is `Some`; `err.billed()` equals the row
- `a_rejected_reply_commits_its_reservation_exactly_once_with_the_provider_actuals`: a recording `GatewayStore` double; `commit` called once with `UsageTotals` equal to the reported input / output tokens and `cost_usd_millis`; `release` never called; a second call under a limit of 2 succeeds, so the hold is ended. `InMemoryStore` cannot tell commit from release (`store.rs:424-438`), which is why the double exists.
- `a_rejection_carries_its_cost_with_no_store_attached`
- `a_wildcard_error_handler_that_calls_billed_charges_a_rejected_reply`: a consumer-shaped `match` with only `Ok` and `Err(e)` arms, charging `e.billed()`; its tally equals the ledger row
- `an_invalid_structured_reply_counts_as_a_healthy_endpoint`: a recorder sees one outcome, `success: true`
- `an_invalid_schema_is_refused_before_any_provider_call`: `InvalidRequest`, zero adapter calls, zero rows, zero `reserve` calls on the double

Content safety:

- `the_rejection_and_its_ledger_row_do_not_contain_the_reply_text`: sentinel as a **property name** under `additionalProperties`, and again as a value; absent from `err.to_string()`, `format!("{err:?}")`, `attempts_detail[].error`, row `error_type`

Tool turns and degraded replies:

- `a_tool_call_turn_with_declared_tools_is_not_validated`
- `a_tool_call_reply_to_a_request_without_tools_is_validated`: `Empty`
- `a_tool_call_reply_under_tool_choice_none_is_validated`
- `a_degraded_placeholder_reply_is_returned_as_before_and_never_reported_as_billed`: the noop adapter with a schema request returns `Ok(success: false)`; no rejection row

Files:

- `crates/gateway/src/engine/execute.rs`, `exhaustion.rs`, `tests.rs`, `crates/gateway/src/dispatch.rs` (test only)
- Stale rustdoc, same commit:
  - `execute.rs:343-345` (a failed attempt's cost is always `None`)
  - `execute.rs:708-710` (`TraceOutcome.actual_cost` "None for an exhausted walk")
  - `stream.rs:444-451` ("`execute` … never holds usage for a failed call")
- Docs, same commit:
  - `docs/features/observability/tracing-and-attempts.md:78-83`: there are now four `Attempt` pushes, and a failed attempt can carry tokens and cost
  - `docs/features/governance/subscription-quota.md:166-167`: a rejected reply advances token and cost counters

Acceptance: all tests green; existing engine tests unchanged and green.

### S6 — The recorded model is the model that was sent

Today `ChatRequest.model` is the caller's `request.model` when pinned, else the candidate's `api_model_id` (`execute.rs:428-432`, `stream.rs:209-213`), while the attempt, the row and the response record the candidate's (`execute.rs:564`, `stream.rs:441`, `:574`, `:734`). A request with both `chain` and `model` takes the chain walk (`selection.rs:448`), so the two differ.

Tests first (`engine/tests.rs`):

- `the_recorded_api_model_id_is_the_model_the_adapter_received` (chain, no pin; characterisation)
- `a_pinned_model_on_a_chain_walk_is_what_the_attempt_and_the_row_record` (red today)
- `a_structured_rejection_names_the_model_that_was_sent`: `StructuredOutputRejection.api_model_id` and `attempts_detail.last().api_model_id`, pinned and unpinned
- `the_streamed_row_records_the_model_that_was_sent`

Implementation: compute `outbound` once per attempt and use it for `ChatRequest.model`, every post-dispatch `Attempt.api_model_id`, `InferenceCall.api_model_id` and the rejection. `InferenceResponse.model` stays the registry id of the serving catalog entry; document the pair.

Files: `crates/gateway/src/engine/execute.rs`, `stream.rs`, `tests.rs`; `docs/features/observability/tracing-and-attempts.md`.

Acceptance: tests green. Pricing of a pinned model on a chain walk is unchanged and recorded as F6.

### S7 — Streaming: hold, validate, release

Implementation (`crates/gateway/src/engine/stream.rs`):

- Compile the contract beside `validate_routing`; a compile failure is the function's `Err`, before a stream exists.
- With a contract, each would-be `StreamEvent::Chunk` is pushed to a held `Vec` instead of yielded. Its content is redacted by the wired `StreamRedactor` exactly as today. Each chunk's **pre-redaction** content is appended to a validation buffer that never leaves the generator. Track whether any chunk carried tool calls, and keep the last `finish_reason` token (normalised with `FinishReason::from_provider_token`).
- At completion:
  - **Intermediate tool turn, or `check` passes:** yield the held chunks in order, then follow the existing success path (`Done`).
  - **`check` fails:**
    - drop the held chunks;
    - completion dispatch stays `success: true`;
    - when a store is attached, record a `CallStatus::Failed` row with `usage_acc` tokens, priced cost and `error_type: "structured_output_invalid: …"`, then `commit_quota`;
    - yield `StreamEvent::Error { code: "structured_output_invalid", message, resume_after: None, tokens: usage_acc, cost }` whether or not a store is attached;
    - no `Done`, no `ProviderSwitch`.
- A mid-stream provider fault on a held stream follows today's path unchanged, and the held chunks are dropped.

Tests first (`engine/tests.rs`, reusing the fake-streamer pattern):

- `a_streamed_structured_reply_that_validates_is_released_in_order_then_done`: the chunk sequence equals the same script streamed without a contract
- `a_streamed_invalid_structured_reply_yields_no_content_chunks`
- `a_streamed_rejection_terminal_carries_the_billed_tokens_and_cost`: the terminal's `tokens` / `cost` equal the single `Failed` row
- `a_streamed_rejection_carries_its_cost_with_no_store_attached`: the same terminal fields; zero rows
- `a_streamed_rejection_commits_its_reservation_exactly_once`: recording store double; `release` never called
- `a_streamed_invalid_structured_reply_does_not_switch_provider`
- `an_invalid_schema_is_refused_before_a_stream_opens`
- `a_streamed_tool_call_turn_with_declared_tools_is_released_unvalidated`
- `stream_validation_reads_the_unredacted_text_and_releases_the_redacted_text`
- `a_mid_stream_fault_on_a_held_stream_releases_nothing`
- `a_streamed_rejection_message_does_not_contain_the_reply_text`: sentinel as a property name; absent from `StreamEvent::Error.message` and the row

Files:

- `crates/gateway/src/engine/stream.rs`, `tests.rs`
- `docs/features/observability/persistence-store.md:91-95`: add the row "Stream completes but the reply is rejected | `Failed` | reported usage | costed from usage"
- `docs/features/inference/streaming.md`: held delivery, the terminal fields, the idle-timeout note

Acceptance: tests green; streams without `response_format` are event-for-event unchanged, which the existing stream tests show by passing untouched.

### S8 — Anthropic native structured output

Implementation:

- `anthropic/convert.rs`: `AnthropicRequest` gains `#[serde(skip_serializing_if = "Option::is_none")] pub(super) output_config: Option<serde_json::Value>`. This breaks **six** struct literals: `mod.rs:164` and `:254`, plus four test literals at `convert.rs:684`, `:773`, `:803`, `:843`.
- New `pub(super) fn to_anthropic_output_config(rf: Option<&ResponseFormat>) -> Result<Option<serde_json::Value>, &'static str>`:
  - `JsonSchema` gives `Some({"format":{"type":"json_schema","schema":<schema>}})`;
  - `JsonObject` gives `Err("response_format json_object")`;
  - `None` gives `Ok(None)`.
- `anthropic/mod.rs`: replace both blanket rejections (`chat` `:156-161`, `chat_stream` `:239-244`) with the function above, mapping `Err(what)` to `Unsupported{adapter:"anthropic", what}`. Remove the comment at `:153-155` claiming Anthropic has no native JSON-schema mode; `chat_stream` has no such comment.

Tests first:

- `convert.rs`: `json_schema_becomes_output_config_format`, `json_object_has_no_anthropic_equivalent`, `no_response_format_serializes_no_output_config`.
- `crates/cloud-providers/tests/structured_output.rs`:
  - `anthropic_sends_the_schema_as_output_config_format`: wiremock; body `output_config.format` equals `{type, schema}`; no `name` / `strict` keys; `anthropic-version` is the default; no `anthropic-beta` header in API-key mode
  - `anthropic_stream_sends_the_schema_as_output_config_format`
  - `an_operator_beta_header_is_forwarded_with_a_schema_request`, in **both** auth modes: API-key mode forwards the operator value as-is; OAuth mode sends the operator value in place of the default marker, so the test sets a value listing both and asserts it arrives intact
  - The existing `anthropic_rejects_response_format_explicitly` already sends `JsonObject` (`:112`). Update its expected `what` to `"response_format json_object"` (`:120`) and add the zero-requests-received assertion. That edit is itself a red for this slice.
  - `openai_omits_strict_when_false_and_sends_it_when_true`: characterisation of `convert.rs:83-88`, which the existing test does not assert.
- `crates/gateway/src/engine/tests.rs` (characterisation, so the chain change is a recorded decision): `a_candidate_that_400s_on_the_schema_stops_the_walk_without_the_provider_error_trigger` and `…_falls_back_with_the_provider_error_trigger`, with a fake returning `ProviderError{status: Some(400)}`.

Then fill the Anthropic row of the S0 matrix.

Files:

- `crates/cloud-providers/src/anthropic/convert.rs`, `anthropic/mod.rs`, `crates/cloud-providers/tests/structured_output.rs`, `crates/gateway/src/engine/tests.rs`
- `docs/llms/configuration.md`: `supports_structured_output` meaning, the default as an unverified claim, when to set `false` including the CMEK case, and the OAuth `anthropic-beta` rule

Acceptance: tests green; the upgrading row for the chain behaviour change is present.

### S9 — Gemini JSON-Schema field (S0-gated) and Bedrock pins

Gemini (`crates/cloud-providers/src/gemini.rs:216-234`), only when S0's rule selects it: `GeminiGenerationConfig` gains `response_json_schema` (wire `responseJsonSchema`), set for `JsonSchema`. `response_schema` is no longer sent. `JsonObject` stays mime type only.

Tests first (`crates/cloud-providers/tests/structured_output.rs`):

- `gemini_sends_json_schema_as_response_json_schema_and_mime_type`: red when the switch is selected; body has no `responseSchema` key
- `gemini_json_object_sends_only_the_mime_type`
- `gemini_maps_each_tool_choice_to_function_calling_config` (characterisation)

If S0 selected "keep", the first test pins `responseSchema` instead and is a characterisation test.

Bedrock: tests inline in `crates/cloud-providers/src/bedrock/mod.rs` beside `chat_without_model_is_invalid_request` (`:806`), built with `BedrockAdapter::with_region("us-east-1")`. Bedrock ignores `cfg.url`, so a mock server cannot observe "no HTTP call". The tests assert what is observable: with `response_format` set **and no model**, the error is `Unsupported{what:"response_format"}`, not the missing-model error.

- `chat_rejects_response_format_ahead_of_the_model_check`
- `chat_stream_rejects_response_format_ahead_of_the_model_check`

Files: `crates/cloud-providers/src/gemini.rs`, `crates/cloud-providers/tests/structured_output.rs`, `crates/cloud-providers/src/bedrock/mod.rs` (tests only), `docs/features/inference/providers.md`.

Acceptance: tests green; the upgrading rows for the Gemini dialect and `JsonObject` semantics are present.

### S10 — Panel and addressed consensus

Implementation:

- `execute_panel` (`crates/gateway/src/engine/panel.rs:18`): call `OutputContract::for_payload(&request.payload)?` before `form_panel`'s fan-out, so a bad schema fails once.
- In the per-slot cost sum (`:63-72`), add `Err(e)` slots where `e.billed()` has a cost, exactly as an `Ok` slot's `actual_cost` is added.
- `execute_consensus_addressed` (`crates/gateway/src/engine/consensus.rs:152`): return `InvalidRequest` when the payload carries `response_format` or `tool_choice`. The legs are rebuilt from text with `response_format: None` (`crates/gateway/src/consensus.rs:78-79`), so today both are silently dropped.

Tests first:

- `a_panel_total_cost_includes_a_slot_that_was_billed_and_rejected`: two priced slots; `total_cost.total_cost` equals the sum of both ledger rows
- `a_panel_with_an_invalid_schema_fails_once_before_any_slot_runs`: `Err(InvalidRequest)`, zero adapter calls
- `addressed_consensus_refuses_a_response_format_it_cannot_honour`, `addressed_consensus_refuses_a_tool_choice_it_cannot_honour`: zero adapter calls

Files: `crates/gateway/src/engine/panel.rs`, `crates/gateway/src/engine/consensus.rs`, `tests.rs`; rustdoc on `PanelResponse` (`crates/gateway/src/panel.rs:36`: "the summed cost of the successful slots" becomes "of every billed slot").

Acceptance: tests green; panels and consensus calls without the fields are unchanged.

### S11 — The orchestrator fails closed

The orchestrator's meter is `journaled + live` (`dispatch.rs:185-188`). A charge made on an `Err` with no journal record would be lost on resume, so charging there is not a one-line fix (F5). Until it exists, the orchestrator must not be able to buy a reply it cannot account for.

Implementation:

- `support.rs`: `pub(crate) fn refuse_output_contract(request: &InferenceRequest) -> Result<(), GatewayError>` returns `InvalidRequest` when the payload carries `response_format`. Call it first in `dispatch_metered` (`dispatch.rs:733`, which keeps its own inline gate) and in `prepare_metered` (`:1635`).
- `stream_error_to_gateway` (`dispatch.rs:635`): map `structured_output_invalid` to a non-retryable error carrying the message (`InvalidRequest`), not the retryable `ProviderError{status: None}` every unknown code becomes today.
- Extract the inline selector literal (`dispatch.rs:2827-2850`) into `pub(crate) fn build_selector_request(chain: &str, system: &str, user: &str) -> InferenceRequest` in `support.rs`, so all three builders are callable from a test.

Tests first:

- `the_orchestrator_refuses_to_dispatch_a_response_format_request`: `dispatch_metered`, capped and uncapped; zero gateway calls; the error is not retryable
- `the_streamed_dispatch_refuses_a_response_format_request`
- `a_structured_rejection_stream_code_is_not_retryable`
- `orchestrator_request_builders_send_no_response_format`: `build_request`, `build_chat_request_with_correlation`, `build_selector_request`
- `no_orchestrator_source_sets_a_response_format`: a source scan over `crates/orchestrator/src` asserting no non-test `response_format: Some`, which also covers a fourth builder added later

Files: `crates/orchestrator/src/executor/support.rs`, `dispatch.rs`, tests.

Acceptance: tests green; existing orchestrator tests unchanged.

### S12 — Cross-cutting docs, recipe, re-export gate

- Complete `docs/features/inference/structured-output.md` (§8) and link it from that folder's `README.md`.
- `docs/llms/recipes.md`: a "schema-validated verdict" recipe showing the `match`, `err.billed()`, and the `routing.ignore` retry.
- `crates/gateway/tests/reexport_paths.rs`, in the commit that adds the recipe (the file is the house gate for paths the `docs/llms` pages spell out, `:20-25`): add
  - `gateway::types::error::{StructuredOutputFailure, StructuredOutputRejection, SchemaViolation, BilledFailure}`
  - `gateway::types::request::{ResponseFormat, ToolChoice}`
  - `gateway::types::io::FinishReason`

  The red is the compile failure if any path does not resolve through the facade.
- `docs/skills/using-gateway/SKILL.md`: a short section pointing at the recipe and the typed error.
- Final pass over `docs/CHANGELOG.md` "Unreleased" (one #239 entry with a "Breaking" sub-list) and the upgrading section.

Acceptance: `make check` and `make cov-check` green; `scripts/docs-paths-check.py` green; `docs_sync.rs`, `docs_sync_capabilities.rs` and `reexport_paths.rs` green.

---

## 8. Docs, changelog and CI gates

| Surface | Change | Slice |
|---|---|---|
| `docs/features/routing/fallback-chains.md` | New `StructuredOutputInvalid` row (CI-gated); `Unsupported` row corrected to "always" | S1 |
| `docs/llms/upgrading.md` | New top section "0.16.x → next (unreleased) — structured output validation (gh#239)"; stale "develop (unreleased)" section retitled "0.12.x → 0.13.0"; one row per breaking item in §2.6 with the consumer action from §6 | S1, then each slice |
| `docs/non-rust-surface.md` | New wire code; `WireError` and `StreamEvent::Error` shapes | S2 |
| `docs/features/observability/tracing-and-attempts.md` | Four `Attempt` pushes; a failed attempt can carry tokens and cost; `api_model_id` is the outbound model | S5, S6 |
| `docs/features/governance/subscription-quota.md` | A rejected reply advances token and cost counters | S5 |
| Rustdoc: `execute.rs:343-345`, `execute.rs:708-710`, `stream.rs:444-451` | Stale "failed implies no cost" statements | S5 |
| `docs/features/observability/persistence-store.md` | New outcome row for a completed-but-rejected stream | S7 |
| `docs/features/inference/streaming.md` | Held delivery; terminal `tokens` / `cost`; idle-timeout note | S7 |
| `docs/llms/configuration.md` | `supports_structured_output`: meaning, the default as a claim to verify, when to set `false` (incl. CMEK); OAuth `anthropic-beta` must list both values | S8 |
| `docs/features/inference/providers.md`, `capabilities-and-adapters.md` | Per-adapter structured-output support; Gemini field and dialect | S8, S9 |
| Rustdoc: `PanelResponse` (`crates/gateway/src/panel.rs:36`) | `total_cost` covers every billed slot | S10 |
| `docs/features/inference/structured-output.md` (new), linked from `README.md` | S0 probe matrix; request types; per-provider table from §3 incl. `strict?`; validation rules from §4.1; the typed error; accounting and `billed()`; streaming; provider schema subsets with public links; the `routing.ignore` escape and how to find endpoints to flag; prefer `response_format` over forced `tool_choice`; the noop placeholder is not validated | S0, S12 |
| `docs/llms/recipes.md` + `reexport_paths.rs` | Recipe and its import gate | S12 |
| `docs/skills/using-gateway/SKILL.md` | Pointer to the recipe and the typed error | S12 |
| `docs/CHANGELOG.md` "Unreleased" (`:7`) | One #239 entry with a "Breaking" sub-list | each slice, final pass S12 |
| `docs/CHECKPOINT.md` | Overwrite the #156 content on the first commit; keep under 40 lines | every commit |
| Site | `site/scripts/copy-docs.mjs` renders `docs/llms`; no separate copy to edit. Confirm the site build picks up the new recipe | S12 |

`NoopAdapter`'s doc ("never errors … always produces a response rather than an error", `adapters/noop.rs:16-24`) stays true, because a degraded reply is passed through and not rejected.

CI gates this work meets:

- `docs_sync_capabilities.rs`: every `GatewayError` variant needs a table row.
- `scripts/docs-paths-check.py`: every `crates/...` path cited in docs must exist; cite `crates/gateway/src/structured.rs` only after S3.
- `cargo fmt --check`; clippy `-D warnings` across the feature matrix (`make clippy` is `cargo clippy --workspace --all-targets -- -D warnings`); rustdoc `-D warnings`.
- MSRV 1.91.1, `--locked`, `cargo audit` (new `jsonschema` subtree, about 25 packages).
- 80% line coverage on `sensei-gateway` (`make cov-check`).

---

## 9. Open questions, each with the default the build proceeds on

| # | Question | Default |
|---|---|---|
| Q1 | **User decision.** How much does the gateway validate? | **Recommended and built unless the user says otherwise: full schema validation** with `jsonschema` 0.48, `default-features = false`, deny-all retriever, linear-time regex. It costs about 25 new packages in a library consumers embed, with `fancy-regex` compiled in though unused. The alternative is **parse-only**: stop after S3, type `Empty` / `Truncated` / `NotJson` / not-an-object, and leave schema conformance to the provider's strict mode and the consumer. It costs zero new packages, but conformance is not guaranteed on OpenAI non-strict, Ollama and other OpenAI-compatible servers, or on Gemini, which strips unenforced constraints, so smith-platform would keep its own validator. S3 and S4 are split so this decision changes one slice. A third option, an in-house subset validator, is not recommended: it must reject unsupported keywords as `InvalidRequest`, and specifying that subset is more work than either alternative. |
| Q2 | Should an invalid reply fall back to the next candidate? | **No.** It breaks one-row-per-call accounting (§4.2). The caller's `routing.ignore` retry is the supported path. |
| Q3 | Bedrock native structured output through Converse? | **Defer; follow-up.** The Converse wire shape was not verified in this pass. |
| Q4 | Grammar-constrained output on llama.cpp / embedded-llama? | **Defer; follow-up.** |
| Q5 | **Confirm with smith-platform before closing #239.** Is "the model actually used" satisfied by the registry id plus the wire id? | Built on: `InferenceResponse.model` (registry id) + `attempts[].adapter` / `api_model_id` (the model sent, after S6) on success, and `adapter` / `model` / `api_model_id` on the rejection. The provider-reported snapshot id is not captured; adapters echo the requested id (`openai_compat/mod.rs:109`). A follow-up would add an optional field on `ChatResponse`. |
| Q6 | Orchestrator: charge a rejected structured reply and support output schemas? | **Out (F5).** It needs a journal record for a failed call's usage. S11 refuses the request until then. |
| Q7 | Gemini: which field carries the schema? | **Decided by S0** under its pre-committed rules; `responseJsonSchema` if the probe accepts the reference schema. |
| Q8 | Accept JSON wrapped in code fences or surrounded by prose? | **No.** Strict whole-document parse; a repair is the caller's explicit paid retry. |
| Q9 | Offer an opt-out from gateway-side validation? | **No.** One behaviour, fail closed. The Gemini dialect cases that motivated an opt-out are handled by S0 / S9 and listed as breaking. |
| Q10 | Parse OpenAI's `refusal` field into a distinct failure kind? | **Not now.** A refusal surfaces as `Empty` with the provider's `finish_reason`. `StructuredOutputFailure` is `#[non_exhaustive]`. |
| Q11 | Flip `supports_structured_output` to default `false`? | **Keep `true`** (back-compat), documented as a claim the operator verifies per model. |
| Q12 | Structured verdicts for the consensus judge? | **Out; follow-up.** S10 makes the addressed entry point refuse instead of dropping the field. |
| Q13 | Release version | Breaking minor (0.17.0), decided at release through `make bump`. This spec writes only the "Unreleased" changelog entry and the new upgrading section. |
| Q14 | Does torii's `/v1/chat` budget commit read cost from the gateway error or from ledger rows? | Unknown from this repo. The upgrading note states both actions (§6). Verify in torii when re-pinning. |
| Q15 | Chain handling for forced `tool_choice` (a per-model capability flag in `CapabilityGate`)? | **Not delivered in #239**, stated in §1.3. It would add a `ModelConfig` field; file with F2 if smith-platform needs tool forcing rather than `response_format`. |
| Q16 | Does `JsonObject` mean "object" or "any JSON"? | **Object, on every provider.** A caller that wants any JSON document supplies an explicit `JsonSchema`. |

---

## Appendix A — Rejected findings

Every finding not listed here was accepted and is reflected above. These three were rejected in whole or in part after reading the code.

1. **"Use `billed()` in `dispatch_metered` in this change" / "Close the hole now: charge the meter on `Err(StructuredOutputInvalid)` in `dispatch_metered`."** Rejected as specified; the finding's own fallback is adopted instead (S11).
   - The orchestrator's spend is `journaled + live` (`crates/orchestrator/src/executor/dispatch.rs:185-188`). `live` is an in-drive tally, and `journaled` is rebuilt from journaled usage on resume.
   - A charge on an `Err` with no journal record survives only the current drive, so the run would under-count after a resume and the failure would still not be replay-safe.
   - A correct fix needs a durable record for a failed call's usage, which is a journal-format change (F5).
   - Refusing `response_format` on both metered paths is fail closed and needs no format change. The `billed()` accessor is still added and proven with a consumer-shaped wildcard handler at engine level (S5).

2. **"Optional `tokens`/`cost` on `StreamEvent::Error` with `#[serde(default)]`."** The fields are added; the attribute is not. `StreamEvent` derives only `Debug, Clone` (`crates/kernel/src/types/request.rs:973`), so there is no serde impl to annotate. The `serde(default, skip_serializing_if)` treatment applies to `WireError`, which is the serialised type.

3. **"Cut #239 to S1, S2, S3, S6, S8, S9", taken literally.** The cut of the old S4, S5 and S7 and of the unrelated doc repairs is accepted (F1–F4). Three things the finding would have removed stay, because other findings in the same review require them:
   - the Gemini slice, now a real change gated on a probe rather than a green-on-arrival pin;
   - the orchestrator slice, now a fail-closed guard with red tests rather than a tautological tripwire;
   - one cell of `fallback-chains.md` (the `Unsupported` row), corrected in S1 because S1 edits that table and the new page would otherwise contradict it.

   The same finding's "about a dozen new lock entries" is superseded by the measured 25.
