---
title: Connection Cooldown
doctype: feature
module: routing
status: implemented
phase: 1
spec: SP-0
source: crates/gateway/src/selection.rs
---

# Connection Cooldown

> **Status: Implemented (Phase 1 · SP-0 — complete).** The router-level cooldown
> gate (read side) + `ConnectionCooldownSink` (write side, cools on
> `Network`/`Timeout` transport faults) are live and wired at `Gateway::new`. **(f)**
> made the base cooldown operator-tunable via `ResilienceConfig`
> (`Gateway::with_resilience`) and added a bounded eviction cap plus deterministic
> per-router jitter (default off ⇒ exactly `now + cooldown`). Design in
> [`../../superpowers/specs/2026-08-06-sensei-orchestrator-design.md`](../../superpowers/specs/2026-08-06-sensei-orchestrator-design.md) §12.

A selection gate at **router / connection** granularity. On a connection-level
fault (network error, connect timeout — i.e. the provider endpoint itself is
unreachable), the whole router is put on a short backoff so the candidate walk
skips **all** of that router's models at once, instead of hammering each model
of a down provider and tripping its per-endpoint [circuit breaker](circuit-breaker.md)
separately.

## Behavior

- **Granularity:** router/connection (coarser than the endpoint-level circuit breaker, coarser than per-model [lockout](model-lockout.md)).
- **Trigger:** connection-level faults (`Network`, connect timeout).
- **Duration:** a fixed base window (`cooldown_base`, default 30s) plus optional deterministic per-router jitter (default off), distinct from the breaker's failure-count threshold. The cooldown itself does not escalate — a repeated fault just re-cools for the base window.
- **Effect:** every `ChainEntry` whose router is cooling down becomes a `SkippedCandidate`; the walk falls over to entries on other routers.

### What feeds it changed in SP-ROUTE-1

**A mid-stream failure now cools the router; stream acquisition no longer
votes.** `execute_stream` used to fire its outcome the moment a stream was
*obtained* and dispatch nothing at all when the stream died halfway, so a
connection fault that killed a stream mid-flight was reported to the cooldown
sink as a **success**. One attempt now casts exactly one verdict: acquisition
contributes a latency observation only, and completion — or mid-stream failure —
carries the verdict. A transport fault that kills a stream therefore cools the
router the same way one on a non-streaming call always did. Same correction, same
recorder fan-out, as the [circuit breaker](circuit-breaker.md#streaming-a-mid-stream-failure-now-trips-the-breaker-sp-route-1)
and [model lockout](model-lockout.md).

## Why separate from the circuit breaker

The circuit breaker opens per `router:model` after N consecutive failures — so a
provider outage would otherwise have to trip the breaker independently for opus,
sonnet, haiku, … Connection cooldown short-circuits that: one connection fault
cools the whole router once.

## Scenarios

```gherkin
Feature: Connection cooldown
  A connection-level fault cools the whole router so the walk skips all of its
  models at once instead of hammering each one.

  Scenario: A network fault cools the whole router
    Given router R hosts [modelA, modelB] and router S hosts [modelC]
    And a request to modelA fails with a network/connect error
    When the request is routed
    Then router R is put on connection cooldown
    And both modelA and modelB are skipped as candidates
    And the request is served by modelC on router S

  Scenario: Cooldown expires and the router becomes eligible again
    Given router R is on connection cooldown
    When the cooldown window elapses
    Then router R's models are eligible candidates again
```

## Notes

- In-memory per process, and shareable between `Gateway` instances (gh#197): `export_cooldown_snapshot` / `apply_cooldown_snapshot` (or all three via `export_health_snapshot` / `apply_health_snapshot`), single-entry `apply_cooldown` / `clear_cooldown`, and best-effort `on_cooldown` announcements via `with_cooldown_observer` so the caller can persist and replay (shared with [model lockout](model-lockout.md)).
- Backoff uses deterministic per-router jitter (a stable hash of the router key; off by default) to spread synchronized retry storms across a fan-out without introducing test flakiness. A real upstream `Retry-After` is never jittered.

### Scenarios — added from design review

```gherkin
Feature: Connection cooldown (additional)
  Scenario: Router cooldown takes precedence over model lockout in the skip reason
    Given router R is cooling until now+30s
    And modelA on R is also locked until now+300s
    When the request is routed
    Then modelA is skipped with reason Cooling (the earlier gate)
    And resume_after still accounts for the router cooldown expiry
```
