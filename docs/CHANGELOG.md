# Changelog — sensei gateway

One entry per workspace release (v0.1.0 … v0.15.0). The workspace version is
tracked in `Cargo.toml`; every crate inherits it, and `site/package.json`
carries its own copy, so bump both together.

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
