# #105 Wire-ready types + sidecar decision

## Decision

Non-Rust consumers (Python/JS) get a **wire-ready typed contract** now, and
a **JSON sidecar** is the recommended transport — no bindgen, no pypi/npm
publishing in this slice.

### Why not bindgen?

- The public API is async (`execute` / `execute_stream`) and lifetime-bound
  (`&str` adapters, `Pin<Box<dyn Stream>>`). bindgen can't express either.
- Publishing a wheel/npm package needs a versioning, signing, and release
  pipeline this repo does not have (CI has no publish step). Building the
  full truffle stack here is out of scope.
- The wire types below already cover what a sidecar would serialize, so the
  sidecar is a thin shim on top.

### Why not WASM?

- `reqwest` + `tokio` + native file I/O (local engine) in WASM needs an
  async-runtime + threading story this crate doesn't have. A WASM build
  would be a fork, not a feature.

### Recommended: JSON sidecar

```
consumer ──JSON/stdin──▶ cargo run -p sensei-sidecar ──typed Rust──▶ adapter
consumer ◀─JSON/stdout── (InferenceResponse / StreamEvent as JSON)
```

- Protocol below is the contract; field names and semantics are stable.
- The sidecar itself is a ~200-line binary (TODO, next slice): read one
  `InferenceRequest` JSON per line, write one `InferenceResponse` (or
  `StreamEvent` line) per line.
- Versioning: the protocol carries `protocol_version` (currently `1`).
  Bump only for breaking field changes.

## Wire protocol (v1)

### Request (`InferenceRequest`, JSON)

One of:

- `Payload::Chat` → `{type, messages, system?, max_tokens?, temperature?,
  tools[], response_format?, tool_choice?, top_p?, stop[], seed?}`
- `Payload::Embed` → `{type, texts[]}`
- `Payload::Rerank` → `{type, query, documents[], top_n?}` (gh#208)
- `Payload::Stt` → `{type, audio_b64, language?, format}`
- `Payload::Tts` → `{type, text, voice?, speed?, output_format}`
- `Payload::ImageGenerate` → `{type, prompt, size?, quality?, style?, n}`
- `Payload::VideoGenerate` → `{type, prompt, duration_secs?, resolution?}`
- `Payload::Decision` → `{type, state, questions[]}`

Plus routing: `capability`, `model?`, `router?`, `chain?`, `budget?`,
`allow_fallback`, `credentials{}`, `routing?`, `session_id?`, `project_id?`
(gh#208 — ledger-row attribution; absent ⇒ unattributed).

### Response (`InferenceResponse`, JSON)

`{success, content?, tool_calls[], usage?, estimated_cost?, actual_cost?,
attribution?, attempts[], finish_reason?, model?, routing?, reranked?}` —
`attribution` (gh#241) is the call's itemized bill (`call_id`, `cost_basis`,
`charged_usd_micros`, `credential_source`, priced `cost` when known; the
ledger row's id is the debit idempotency key) and `attempts` the per-attempt
trace. `reranked` carries the best-first
ranked indices + scores for a `TextRerank` call (gh#208) — exported below as
`wire_types.rs` structs that serialize through the SAME `#[serde]` impls as
`InferenceRequest` / `InferenceResponse`, so the JSON is byte-identical by
construction.

### Streaming (`StreamEvent`, JSON, one per line)

`Chunk {content, tool_calls[], finish_reason?}` /
`ProviderSwitch {...}` / `Done {model, tokens, cost, routing?}` /
`Error {code, message, resume_after?}`.

### Errors

`GatewayError` display strings are the contract for non-streaming errors;
`StreamEvent::Error {code, message}` for streaming. The `code` is the
structured variant tag (see `wire_types.rs`).
