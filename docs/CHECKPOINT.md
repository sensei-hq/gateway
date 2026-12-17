# Checkpoint — #240 stack merge + #239/#241 completion

## Done
- #242 foundation merged to main (CI green incl. macOS).
- #240 stack: PR #243 merged, PR #244 merged. PR #245 CI green except macOS pending; PR #246 stacked CI all-pass.
- PR-5 (#241 cold: S3a Gemini thinking, S3b Anthropic stream input, S3c cache writes billed, S3d cache_write_per_1k, S21 llama.cpp usage) — PR #247 open off main. Test-first red+green per slice; workspace green at S3d, llama-cpp clippy/tests green at S21.

## Remaining
- Merge #245 when macOS lands, then update #246 onto main, watch CI, merge.
- PR-7 #239 cold (S0,S3,S4,S8,S9); PR-6 #241 hot; PR-8 #239 hot; PR-9 caps; PR-10 workflows/store; PR-11 docs + 0.17.0.
- Relay: controller lemon-pisces sent lane-init step; needs user account secret + muse key deposit before `relay lane init/register` for gateway-worker.

## Next command
gh pr checks 245 — merge when macOS green; then start PR-7 branch feat/239-structured-cold off origin/main in gateway-239-241 worktree.

## Open questions
- 9be58dd throttled-poll behaviour (kept; owner revisit candidate).
- Q13/Q14 spec defaults taken without sign-off (from #240 spec).

## Known-broken
- Nothing known broken. macOS CI queue on #245 historically slow/cancels.
