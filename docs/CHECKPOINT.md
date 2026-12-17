# Checkpoint — #239/#241 completion (PR-8 ready to open)

## Done
- #240 stack fully merged (#243-#246). PRs #247 (241 cold), #248 (239 cold, stacked on #247), #249 (241 hot) open; merges await user review/authorization.
- PR-8 branch `feat/239-enforcement-hot` complete: S1, S2-reduced, S5, S7, S10, S11 (+ selector extraction refactor). Workspace 2720/0, clippy/doc clean. Next: push + open PR stacked on feat/241-attribution-hot (#249).

## Remaining
- PR-9 caps/holds (#241 S10-S17); PR-10 workflows/store conformance (#241 S18-S20); PR-11 docs sweep + 0.17.0 (#239 S12, #241 S21 docs).
- Relay lane init waits on user account secret + muse key deposit.
- Builds volume 91% after clearing 19G incremental cache in gateway-239-241 target (2026-12-16).

## Next command
git push -u origin feat/239-enforcement-hot && gh pr create --base feat/241-attribution-hot --title "feat(239): PR-8 enforcement hot — S1/S2/S5/S7/S10/S11 structured-output enforcement"

## Open questions
- 9be58dd throttled-poll behaviour (merged; owner revisit candidate).
- Q4 smith-platform: local evidence only (no Rust gateway hop).
- PR-8 landing conflicts with PR-5/#249 in cost.rs/hold_usd; reconcile at merge.

## Known-broken
- Nothing known broken at 64f60000.
