# Checkpoint — #239/#241 completion (PR-8 in flight)

## Done
- #240 stack fully merged (#243-#246). PRs #247 (241 cold), #248 (239 cold, stacked on #247), #249 (241 hot) open; merges await user review/authorization.
- PR-8 branch `feat/239-enforcement-hot`: S1, S2-reduced, S5 (red dae3ea19/green d0485414), S7 (red ef19caf0/green 78fd3a06, streaming hold/validate/release + docs). Workspace 2711/0, clippy/doc clean.

## Remaining (PR-8)
- S10 panel + addressed consensus; S11 orchestrator fail-closed; PR-8 gate/push/PR.
- Then PR-9 caps/holds, PR-10 workflows/store, PR-11 docs + 0.17.0. Relay lane init waits on user secret + key deposit.

## Next command
Read spec §S10 + panel.rs/consensus entry points; write S10 red tests.

## Open questions
- 9be58dd throttled-poll behaviour (merged; owner revisit candidate).
- Q4 smith-platform: local evidence only (no Rust gateway hop).
- PR-8 landing will conflict with PR-5/#249 in cost.rs/hold_usd; reconcile at merge.

## Known-broken
- Nothing known broken at 78fd3a06.
