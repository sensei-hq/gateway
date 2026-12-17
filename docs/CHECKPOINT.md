# Checkpoint — #240 stack merge + #239/#241 completion

## Done
- #242 foundation merged. #240 stack: #243, #244, #245 merged (245 macOS rerun green after runner-capacity cancellation). #246 retargeted to main, CI running (run 49947312105, monitor armed).
- PR-5 (#241 cold S3a-S3d+S21): PR #247 open off main.
- PR-7 (#239 cold S0/S3/S4/S8/S9): PR #248 open, stacked on PR-5 branch. Workspace 2513/0 at head. S0 rows unverified (no keys); Gemini stays responseSchema.
- Relay: controller lemon-pisces sent lane-init step; needs user account secret + muse key deposit.

## Remaining
- Merge #246 when CI green (user-authorized). Then #240 S9 docs sweep is in PR-11.
- PR-6 #241 hot (S3e,S5,S6a,S6b,S7,S8,S9) off feat/240-hardening; retarget to main after #246 merges. PR-5/PR-7 also need update-branch onto new main.
- PR-8 #239 hot; PR-9 caps; PR-10 workflows/store; PR-11 docs + 0.17.0.

## Next command
Merge #246 on monitor completion; branch feat/241-attribution-hot off origin/feat/240-hardening.

## Open questions
- 9be58dd throttled-poll behaviour (kept; owner revisit candidate).
- Relay lane init blocked on user-held account secret.

## Known-broken
- Nothing known broken. macOS CI capacity cancellations recur; rerun --failed recovers.
