# sensei-kernel

Shared types, capability traits, and the adapter registry for the sensei gateway

Foundation crate — no routing, no I/O. Cloud and local adapters implement its capability traits; the gateway composes them through its registry.

**Feature flags:** none — always available.

**Example:** `cargo run -p sensei-gateway --example quickstart`

See `docs/llms/architecture.md` for the type model.
