# Checkpoint — #240 stack merge + #239/#241 completion

## Done
- #242 foundation merged. #240 stack fully merged: #243, #244, #245, #246 all on main (CI green incl. macOS after rerun; CodeQL pass).
- PR-5 (#241 cold S3a-S3d+S21): PR #247 open off main.
- PR-7 (#239 cold S0/S3/S4/S8/S9): PR #248 open, stacked on PR-5 branch. Workspace 2513/0 at head. S0 rows unverified (no keys); Gemini stays responseSchema.
- PR-6 (#241 hot S3e,S5,S6a,S6b,S7,S8,S9) in progress on feat/241-attribution-hot.
- Relay: controller lemon-pisces sent lane-init step; needs user account secret + muse key deposit.

## Remaining
- Review + merge #247, then #248 (retarget to main after #247 merges).
- PR-6 hot slices; PR-8 #239 hot; PR-9 caps; PR-10 workflows/store; PR-11 docs (incl. #240 S9) + 0.17.0.

## Next command
Finish PR-6 S3e on feat/241-attribution-hot.

## Open questions
- 9be58dd throttled-poll behaviour (merged with #243; owner revisit candidate).

## Known-broken
- Nothing known broken. macOS CI capacity cancellations recur; rerun --failed recovers.
