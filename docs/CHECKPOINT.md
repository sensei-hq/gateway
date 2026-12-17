# Checkpoint — #239/#241 completion (PR-9 ready to open)

## Done
- #240 stack fully merged (#243-#246). PRs #247 (241 cold), #248 (239 cold), #249 (241 hot), #250 (239 hot, PR-8) open; merges await user review/authorization.
- PR-9 branch `feat/241-caps-holds` complete: S10 micros, S11 subject/requested, S12 hard caps, S13 hold-by-row settlement, S14 dollar holds, S15 abandon guard, S16 caller caps, S17 require_auth. Workspace 2687/0, clippy/doc clean.
- Deviation logged in S13 test: stream post-loop terminal site is unreachable by construction (switch targets always attempt); release_quota added defensively, reachable settlement pinned instead.

## Remaining
- PR-10 (#241 S18-S20 workflows/store conformance); PR-11 docs sweep + 0.17.0 (#239 S12, #241 S21 docs).
- Relay lane init waits on user account secret + muse key deposit.
- Builds volume was 91% after 2026-12-16 incremental clear; watch disk on big builds.

## Next command
git push -u origin feat/241-caps-holds && gh pr create --base feat/241-attribution-hot --title "feat(241): PR-9 caps/holds — S10-S17 enforced dollar and caller caps"

## Open questions
- 9be58dd throttled-poll behaviour (merged; owner revisit candidate).
- Q4 smith-platform: local evidence only (no Rust gateway hop).
- PR-8 (#250) and PR-9 both stack on #249 and touch overlapping files (execute/stream/mod.rs reservation plumbing, cost_usd_micros in PR-8 tests): reconcile at landing, order #250 vs PR-9 TBD by owner.

## Known-broken
- Nothing known broken at 6b46d4fe.
