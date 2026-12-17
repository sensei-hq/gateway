# Checkpoint — #240 stack merge + #239/#241 completion

## Done
- #240 stack fully merged (#243-#246). PR-5 #247 (241 cold) + PR-7 #248 (239 cold, stacked) open, mergeable, CI running on new main.
- PR-6 #249 (241 hot S3e,S5,S6a,S6b,S7,S8,S9) open off main. Workspace 2632/0 at head. hold_usd cache-write term pending PR-5 merge (S3d field).
- PR-8 (#239 hot) next: branch off feat/241-attribution-hot, merge feat/239-structured-cold in.

## Remaining
- Review + merge #247 -> #248 (retarget), #249. PR-8, PR-9, PR-10, PR-11 (docs + 0.17.0).
- Relay: needs user account secret + muse key deposit for lane init (gateway-worker).

## Next command
git checkout -b feat/239-enforcement-hot feat/241-attribution-hot && git merge feat/239-structured-cold

## Open questions
- 9be58dd throttled-poll behaviour (merged; owner revisit candidate).
- PR-5/PR-6 merge order affects cost.rs/hold_usd reconciliation.

## Known-broken
- Nothing known broken.
