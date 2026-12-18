# Checkpoint — resume here (2026-12-16, session alpine-enceladus)

Worktree: /Users/Jerry/Developer/gateway-239-241 (main checkout untouched
on feat/assistant-auth-modes). Branch feat/241-workflows-conformance,
PR #252 OPEN, stacked on feat/241-caps-holds (#251).
Done: #240 stack merged to main (#242-#246). PR-10 code-complete:
S18 305ffe95 (workflows charge caller, WorkflowAborted), S19 9798ee63
(CallerResolver stamps both dispatch sites + hold bound), S20 ba987f11
(store_conformance behind conformance feature + CI leg). Gates:
workspace 2706/0, conformance 6/6, clippy/doc/fmt clean (both feature sets).
Open PRs #247-#252: NONE merged by agent — merge authorization is the
user's. Merge order (PR-8 #250 vs PR-9 #251 first) is the user's call.
Reconcile at merge: billed() WorkflowAborted arm when PR-8 lands;
cost_usd_micros expectations in PR-8 S5 tests; execute/stream/mod.rs overlap.
Remaining: PR-11 docs sweep + 0.17.0 (spec §8 in
docs/superpowers/specs/2026-12-15-gh241-*.md: CHANGELOG Breaking +
Behaviour blocks, upgrading.md 0.16.x->0.17.0 section, feature-doc
updates incl. site copies; fallback-chains WorkflowAborted row already done).
Next command: branch feat/241-docs off feat/241-workflows-conformance,
read spec §8, write PR-11 red tests first (docs-sync gates).
Coordination: rainy-radiance (StorySmith) caught up — torii owns serving
(torii#51 AG-16 closest tracker; wire contract torii's to define);
sidecar shim is STORYSMITH-side wrapper (user decision), gateway provides
library + kernel wire types (PROTOCOL_VERSION 1); BYOK credentials shape
{router_id: api_key} + caller_only confirmed from merged code.
Relay: lemon-pisces deployed sealed-delivery lane init (no secret paste).
BLOCKED on user clicking "Deliver account key" on gateway-worker card in
Relay app; then run lane init+register (device 01a28169-...8249, commands
in lemon-pisces message), report lane code to lemon-pisces, deposit muse
key, relay secrets once, start claim loop. Coordinate w/ rainy-radiance after.
Open decisions: 9be58dd throttled-poll revisit (owner); PR-8/PR-9 merge order.
Known-broken: nothing. Builds volume 97% (4.7Gi free after incremental
clear); standing rule: reclaim-space --keep-days 0 --apply when a full
rebuild needs the space. Never plain cargo clean (target symlinks to Builds).
