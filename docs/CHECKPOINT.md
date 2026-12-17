# Checkpoint — #239/#241 completion (PR-8 ready to open)

## Done
- #240 stack fully merged (#243-#246). PRs #247 (241 cold), #248 (239 cold, stacked on #247), #249 (241 hot) open; merges await user review/authorization.
- PR-8 complete and open as #250 (stacked on #249's branch; CI running, mergeable). S1, S2-reduced, S5, S7, S10, S11 (+ selector extraction refactor). Workspace 2720/0, clippy/doc clean.

## Remaining
- PR-9 caps/holds (#241 S10-S17); PR-10 workflows/store conformance (#241 S18-S20); PR-11 docs sweep + 0.17.0 (#239 S12, #241 S21 docs).
- Relay lane init waits on user account secret + muse key deposit.
- Builds volume 91% after clearing 19G incremental cache in gateway-239-241 target (2026-12-16).

## Next command
PR-9 kickoff: read #241 spec S10-S17 (caps/holds), branch off feat/241-attribution-hot (or main once #249 lands), write S10 red tests. Watch #250 CI.

## Open questions
- 9be58dd throttled-poll behaviour (merged; owner revisit candidate).
- Q4 smith-platform: local evidence only (no Rust gateway hop).
- PR-8 landing conflicts with PR-5/#249 in cost.rs/hold_usd; reconcile at merge.

## Known-broken
- Nothing known broken at 1e2e2db8 (checkpoint) / 64f60000 (code).
