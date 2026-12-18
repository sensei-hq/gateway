---
title: Hard/Atomic Quota & Calendar Windows
doctype: design
module: governance
status: partially-implemented
feature:
  - ../features/governance/subscription-quota.md
  - ../features/routing/model-lockout.md
source: crates/gateway/src/engine/mod.rs, crates/gateway/src/store.rs
---

# Sketch: hard/atomic quota + calendar windows (AUTH follow-ups)

- **Status:** Part A **shipped** (gh#198); Part B still sketch, not scheduled
- **Crate:** `gateway`
- **Builds on:** the shipped AUTH stream (`docs/design/subscription-quota-auth.md`,
  `src/engine/mod.rs::check_quota`, `src/store.rs`). v1 chose **rolling windows (D2)**
  and **soft limits (D3)**; this covers the two deferred hardenings. Both are
  **additive** — v1 behaviour is the default (and remains the default for store
  impls that don't override, see Part A).

## Part A — Hard/atomic limits (close the TOCTOU overshoot) — SHIPPED (gh#198)

**Problem (closed).** `check_quota` read usage, then the call ran, then it was
recorded. Between read and record, concurrent calls for the same subject could each
pass the check and overshoot the limit by ~the in-flight count. Fine for a gross
guard; wrong for a strict billing cap.

**Shipped as:** the reservation API below, with defaulted trait methods (existing
impls keep compiling and keep the soft behavior), an atomic override in
`InMemoryStore`, and the engine ending every reservation (`commit` after the
terminal record, `release` when nothing is recorded). Pinned by
`tests::concurrent_reserved_calls_cannot_exceed_a_hard_limit` (20 concurrent calls
against a 5/day limit: exactly 5 pass, recorded usage equals the limit — no
overshoot). With gh#198, quota limits without a store additionally fail closed:
construction refuses the pairing (`Gateway::try_new_with_store`), and the
unchecked path refuses the first authed request (`reserve_quota`).

**Approach — a reservation API on `GatewayStore`, defaulted to the soft path** so
existing store impls don't break:

```rust
pub struct Reservation { pub id: Uuid, pub subject_id: Uuid /* + window keys */ }

#[async_trait]
pub trait GatewayStore {
    // … existing …
    /// Atomically check-and-hold this call's estimated deltas against every
    /// windowed limit. Returns QuotaExceeded without holding anything if any
    /// limit would be crossed. DEFAULT: falls back to `get_usage_since` + the
    /// soft check (today's behaviour) so unchanged impls still compile.
    async fn reserve(&self, subject: Uuid, deltas: &[(MeterUnit, Window, u64)], limits: &[QuotaLimit])
        -> Result<Reservation, GatewayError> { /* default: soft check, no hold */ }
    /// Finalize a reservation with the actual usage (adds output tokens + cost).
    async fn commit(&self, r: &Reservation, actual: &UsageTotals) -> Result<(), GatewayError> { Ok(()) }
    /// Roll back a held reservation (call failed / errored before commit).
    async fn release(&self, r: &Reservation) -> Result<(), GatewayError> { Ok(()) }
}
```

**Engine flow** (replaces the old check → run → record when a store opts in):
`reserve(estimate)` → dispatch → on success `commit(actual)`, on error `release`.
Reserve holds the pre-call estimate (requests=1, input tokens); commit reconciles
to actual (output tokens + `cost_usd_millis`). The engine ends the reservation
after the terminal record on every path (`commit` when a row was recorded,
`release` when none was) — see `reserve_quota` / `commit_quota` / `release_quota`
in `crates/gateway/src/engine/mod.rs`.

**Atomicity options for a real impl (as shipped for InMemoryStore):**
- **Postgres (multi-node):** a per-`(subject, unit, window_bucket)` counter row
  incremented with `UPDATE … SET used = used + $d WHERE used + $d <= $limit`
  (0 rows updated ⇒ QuotaExceeded), or a `SELECT … FOR UPDATE` / advisory lock.
- **Single-node gateway:** an in-process `Mutex`/semaphore keyed by
  `(subject, window)` around the read-modify-write — no DB round-trip. This is
  what `InMemoryStore::reserve` does: one critical section over recorded calls
  + live holds, so the check and the hold are atomic. `get_usage_since` stays
  recorded-only (reporting must not show held-but-uncalled usage).

**Orphaned reservations.** A crash between `reserve` and `commit`/`release` leaks a
hold. Needs a **TTL + sweep** (reservations expire after N minutes) or a
commit-with-idempotency-key so a retry reconciles. The engine ends every
reservation on its terminal paths, so an orphan means a process crash — in-process
holds die with the process, and a cross-process counter impl still needs expiry.
The `// seam: TTL + sweep` pointer on the trait marks where a future impl wires
that in. `commit`/`release` are idempotent (unknown ids are `Ok`), so a
double-end after a crash-retry is safe.

**gh#241 update — the TTL shipped (no sweep thread).** Hold expiry is now
contract clause 3 of the hard-cap contract: a hold counts until a row naming it
lands, `commit`/`release` ends it, `held_at + window` passes for the limit being
checked, or the store's configured hold TTL does (`InMemoryStore::with_hold_ttl`;
expiry is evaluated at reserve time, so no background sweep is needed). A row
naming `reservations` ends those holds in the same atomic step (clause 4), and
`gateway::store_conformance::holds_expire` checks the behaviour. Part B (calendar
windows) remains a sketch.

**Cost:** one extra store round-trip per call (reserve), plus commit. Only for
subjects with a strict limit; the soft default stays free.

## Part B — Calendar-aligned windows (billing resets)

**Problem.** Rolling `now − period` never "resets" — a burst 25h ago still
partially counts. Billing usually wants "resets at 00:00 UTC / Monday / the 1st".

**Approach — the store needs *no* change.** `get_usage_since` already takes a
`since`; a calendar window just computes a **boundary** `since` instead of
`now − period`:

```rust
pub enum WindowKind { Rolling, Calendar }          // add to QuotaLimit (default Rolling)
// window_start(now, Window::Month, Calendar, tz) = first day of this month, 00:00 in tz
```

- `Day` → start of today; `Week` → start of this ISO week (Mon); `Month` → 1st.
- **Timezone matters** (a "day" boundary is tz-relative). Add an optional
  `tz: Option<String>` (IANA, default `UTC`) to `ConstraintsConfig` or per
  `TierConstraints`; billing periods are often per-tenant.
- Only `window_start` (in `engine/mod.rs`) changes — a few lines + a `chrono-tz` dep
  for named zones. `Month` uses real calendar month length (28–31), not 30 days.

**Rollout:** `WindowKind` defaults to `Rolling`, `tz` defaults to `UTC`, so
existing configs and v1 behaviour are unchanged.

## Sequencing (if/when scheduled)

Calendar windows are the **cheap, high-value** one (small, no store change, no
trait break) — do first. Hard/atomic limits are the **bigger** lift (reservation
lifecycle, TTL sweep, per-impl atomicity) — do only if a tier needs a strict
(billing-grade) cap rather than a gross guard.

## Relevance to SP-0 model lockout (to-be)

Part B (**calendar-aligned windows** — `window_start(now, Window, Calendar, tz)`)
is now directly relevant to SP-0 **model lockout**: a provider `quota_exhausted`
locks a model out **until its next reset boundary** (today 00:00 / the 1st),
which is exactly this `window_start` computation (see
[routing/model-lockout](../features/routing/model-lockout.md)). Recommendation:
implement `window_start` (+ optional `tz`) **once** and share it between
subscription calendar-quota and lockout reset-boundary cooldowns, rather than
duplicating the boundary math — which pulls Part B's value forward. Part A
(atomic reservations) stays orthogonal to SP-0.
