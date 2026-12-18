# Checkpoint — resume here (2026-12-16, session alpine-enceladus)

Worktree: /Users/Jerry/Developer/gateway-239-241 (main checkout untouched
on feat/assistant-auth-modes). Session: alpine-enceladus.
Done: #240 stack merged to main (#242-#246). Open PR stacks (NONE merged
by agent; merge authorization + order are the user's):
#247 PR-5 (#241 cold S3a-S3d+S21), #248 PR-7 (#239 cold), #249 PR-6
(#241 hot), #250 PR-8 (#239 hot), #251 PR-9 (#241 caps/holds),
#252 PR-10 (#241 S18-S20 workflows/CallerResolver/conformance),
#253 PR-11 (#241 S22 docs sweep, stacked on PR-10 branch).
PR-11 commit 786b5635 on feat/241-docs: 22 files, gates green
(docs_sync/capabilities/paths-check, site check+server tests+build,
workspace 2706/0). Docs describe final 0.17.0 state: S3b/S3d/S21 rows
land with PR-5 (#247); #239 changelog section left empty for PR-8 stack.
Remaining: (1) user merges stacks serially (reconcile: billed()
WorkflowAborted arm when PR-8 lands; cost_usd_micros in PR-8 S5 tests;
execute/stream/mod.rs overlap PR-8 vs PR-9); (2) release commit:
make bump to 0.17.0 + hand-edit quickstart v0.16.0 tag pin, verify
shipped artifact reproduces fixes, merge to main, CI green;
(3) close #239/#240/#241/#242 issues as their stacks land.
Next command: gh pr view 253 (once pushed) or await merge authorization.
Coordination: rainy-radiance (StorySmith) caught up — torii owns serving
(torii#51 AG-16); sidecar shim is STORYSMITH-side (user decision);
BYOK shape confirmed. Relay: lemon-pisces sealed-delivery lane init;
BLOCKED on user clicking "Deliver account key" (gateway-worker card),
then lane init+register (device 01a28169-...8249), report code to
lemon-pisces, deposit muse key, relay secrets once, claim loop.
Open decisions: 9be58dd throttled-poll revisit (owner); merge order.
Known-broken: site client browser tests fail locally (Playwright
Chromium reclaimed; CI provisions its own). Builds volume 99% (1.9Gi
free): standing rule reclaim-space --keep-days 0 --apply before a full
rebuild. Never plain cargo clean (target symlinks to Builds).
