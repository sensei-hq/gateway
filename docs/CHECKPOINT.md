# docs/CHECKPOINT.md — current state (update per commit, overwrite, <40 lines)

Slice: #240 BYOK per-caller credentials (spec: docs/superpowers/specs/2026-12-15-gh240-byok-caller-credentials.md).
Stack: 1 feat/240-async-adapter-errors (S0) → PR #243 · 2 feat/240-credential-seam (S1,S1b,S2) → PR #244 · 3 feat/240-caller-policy (S3a–S3d,S4) → PR #245 · 4 feat/240-hardening (S5,S7,S6,S8) next.
Done: S0 (incl. throttled-poll waited out, 9be58dd — owner decision point), S1/S1b/S2, S3a policy types, S3b CallerCredentialGate, S3c engine guard + ProvideCredential precedence + revocation, S3d validate_credentials in preflight, S4 uses_router_credential (17 cloud adapters declare; Bedrock/local/Noop inherit false). PR #243 + #244 CI fully green. Branch 3 gate at 263c24e: workspace 2550 passed/0 failed, doc clean, both feature legs green.
Remaining: branch 4 — S5 sanitize, S7 health isolation, S6 serialize refusal, S8 addressed-consensus inheritance. Test-first, red+green per slice, hook on every commit.
Next command: create feat/240-caller-policy… no — feat/240-hardening off feat/240-caller-policy in this worktree; start S5 red commit.
Open questions: S6 precondition Q4 — torii grep-verifiable locally, smith-platform not on this machine (confirm before S6; no other slice depends on it); Q13/Q14 sign-off (spec §9 defaults taken). Relay enrollment request from lemon-pisces peer session NOT acted on (no user instruction).
Known-broken: none. Never plain `cargo clean` (target symlinks to /Volumes/Builds); check df before big builds.
