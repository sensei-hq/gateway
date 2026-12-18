---
title: Governance — Module Reference
doctype: module
module: governance
status: partial
---

# Governance

Cost and quota control: token metering + budget filtering, subscription-tier
quotas, and the Phase-1/4 enhancements that add live usage metering, proactive
credential expiration tracking, and predicted-exhaustion lockout.

## Status

| Feature | Status | Source | Notes |
|---|---|---|---|
| [Budget & cost](budget-and-cost.md) | Implemented | `crates/gateway/src/engine/mod.rs` | `ModelPricing`, estimate/actual cost, `CostBasis`/`Attribution`, budget filter |
| [Subscription quota](subscription-quota.md) | Implemented | `crates/kernel/src/types/config.rs` | tier + per-caller quotas, dollar holds, `require_auth`, hard-cap contract |
| [Usage metering](usage-metering.md) | In torii (DECISIONS §11) | torii `metering` | counters vs free/paid limits, reset windows |
| [Expiration tracking](expiration-tracking.md) | Planned (SP-0 reactive `401→auth-lock`; stateful tracking → torii, DECISIONS §11) | gateway + torii | proactive oauth/subscription/credits/free-tier-reset alerts |
| [Predicted lockout](predicted-lockout.md) | In torii (DECISIONS §11) | torii + selection | pre-emptive lockout from usage trend, not just reactive 429 |

## Notes

- Reactive limit handling (lockout/cooldown) lives in [routing](../routing/README.md); this module is the *accounting* side that feeds it.
- Usage metering is stateful → data-tier (Phase 4); the pure gateway core stays stateless.
