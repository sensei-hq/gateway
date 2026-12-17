# docs/CHECKPOINT.md — current state (update per commit, overwrite, <40 lines)

Slice: #240 BYOK per-caller credentials (spec: docs/superpowers/specs/2026-12-15-gh240-byok-caller-credentials.md; sequencing beside it).
Stack (4 branches, each off the previous): 1 feat/240-async-adapter-errors (S0) · 2 feat/240-credential-seam (S1,S1b,S2) · 3 feat/240-caller-policy (S3a,S3b,S3c,S3d,S4) · 4 feat/240-hardening (S5,S7,S6,S8).
Done: S0 incl. throttled-poll waited out (9be58dd — owner decision point, spec §S0 amended endorses it) + cargo-doc repair 79b4f0d; S1 stream seam, S1b slot clearing, S2 attribution (credential_source on Attempt + InferenceCall). Branches 1–2 gated green 2026-12-16 at 412447f (fmt, clippy -D warnings, cargo doc -D warnings, workspace tests, gateway --no-default-features + --features local) and pushed; PRs stacked 1→main, 2→1.
Remaining: branch 3 (S3a policy types, S3b selection gate, S3c guard+precedence+revocation, S3d validate_credentials, S4 uses_router_credential), then branch 4 (S5 sanitize, S7 health isolation, S6 serialize refusal, S8 consensus inheritance). Test-first, red+green per slice, hook on every commit.
Next command: create feat/240-caller-policy off feat/240-credential-seam in this worktree; start S3a red commit.
Open questions: S6 precondition Q4 — torii grep-verifiable locally, smith-platform not on this machine (confirm before S6, no other slice depends on it); Q13/Q14 sign-off (spec §9 defaults taken).
Known-broken: none. Disk: never plain `cargo clean` (target is a symlink to /Volumes/Builds); check df before big builds.
