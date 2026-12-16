# docs/CHECKPOINT.md — current state (update per commit, overwrite, <40 lines)

Slice: #240 BYOK per-caller credentials — ALL 13 SLICES DONE (S0,S1,S1b,S2,S3a–S3d,S4,S5,S7,S6,S8).
Stack: 1 feat/240-async-adapter-errors (S0) → PR #243 · 2 feat/240-credential-seam (S1,S1b,S2) → PR #244 · 3 feat/240-caller-policy (S3a–S3d,S4) → PR #245 · 4 feat/240-hardening (S5,S7,S6,S8) → PR #246.
Done: every slice test-first (red+green commits, hook lint on each). Branch 4 gate at cf2f6ecf: workspace 2588 passed/0 failed, fmt+clippy -D warnings clean, cargo doc -D warnings clean, gateway --no-default-features + --features local green. PR #243/#244/#245 CI fully green at last check.
Remaining in #240: S9 docs/changelog/site sweep (sequencing PR-11, not in this stack); merge the stack serially (244→main after 243, etc. — GitHub retargets stacked PRs on merge).
Next command: review/merge #243, then #244, #245, #246 in order; then S9.
Open questions: 9be58dd throttled-poll waited-out behaviour (spec §S0 endorses; owner may revisit); Q4 smith-platform confirmation (local evidence: no Rust hop there, torii serializes no request — S6 shipped on that); Q13/Q14 sign-off (spec §9 defaults taken). Relay enrollment request from lemon-pisces peer session NOT acted on (no user instruction).
Known-broken: none. Never plain `cargo clean` (target symlinks to /Volumes/Builds).
