# sensei-cloud-providers

Cloud LLM provider adapters (OpenAI, Anthropic, Bedrock, Gemini, ...) for the sensei gateway

Shared OpenAI-compatible core + per-provider adapters. Built via the gateway `cloud` feature (default).

**Feature flags:** none — always available when pulled (gated by the gateway `cloud` feature).

**Example:** `cargo run -p sensei-gateway --example quickstart`

See `docs/llms/configuration.md` for router wiring.
