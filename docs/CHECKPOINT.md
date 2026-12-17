# Checkpoint — #239/#241 completion (PR-8 in flight)

## Done
- #240 stack fully merged (#243-#246). PRs #247 (241 cold), #248 (239 cold, stacked on #247), #249 (241 hot) open; merges await user review/authorization.
- PR-8 branch `feat/239-enforcement-hot` = PR-6 branch + PR-7 stack merged in (b0a26ac0). S1 (kernel vocabulary) red 9a3d73c0/green f73d9fe3; S2-reduced red d1212db0/green 1da0ef75; S5 red dae3ea19/green d0485414 (unary enforcement + accounting; workspace 2700/0, clippy/doc clean).

## Remaining (PR-8)
- S7 streaming hold/validate/release; S10 panel + addressed consensus; S11 orchestrator fail-closed; PR-8 gate/push/PR.
- Then PR-9 caps/holds, PR-10 workflows/store, PR-11 docs + 0.17.0. Relay lane init waits on user secret + key deposit.

## Next command
Read spec §S7 + engine/stream.rs execute_stream; write S7 red tests in stream tests.

## Open questions
- 9be58dd throttled-poll behaviour (merged; owner revisit candidate).
- Q4 smith-platform: local evidence only (no Rust gateway hop).
- PR-8 landing will conflict with PR-5/#249 in cost.rs/hold_usd; reconcile at merge.

## Known-broken
- Nothing known broken at d0485414.
