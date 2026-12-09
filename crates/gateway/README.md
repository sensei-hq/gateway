# sensei-gateway

LLM inference routing engine — fallback chains, circuit breaker, budget management

The routing engine: selection, fallback, streaming, purpose chains, panels/consensus.

**Feature flags:** `cloud` (default), `local` (+ `local-llama-cpp` / `local-ort` / `local-kokoro` / `local-hf-download`).

**Example:** `cargo run -p sensei-gateway --example quickstart` (mirrors `docs/llms/quickstart.md`).

See `docs/features/routing/` and `docs/features/inference/`.
