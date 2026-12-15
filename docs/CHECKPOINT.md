# docs/CHECKPOINT.md — current state (update per commit, overwrite, <40 lines)

Slice: issue #156 AG-8 egress proxy — IMPLEMENTED, PR open, MERGE BLOCKED (handoff 2026-12-15).
Branch `issue/156-egress-proxy`; PR #236 OPEN, MERGEABLE, no reviews.
Done: per-sandbox CONNECT proxy (`EgressProxy`) + env steering; Linux deny-rest
(landlock `ConnectTcp` to proxy port + TCP-only seccomp, child-hook self-test);
macOS steering-only with NAMED direct-dial gap; fail-closed on setup failure;
Deny/Any/ResourceCaps/fs untouched. Pushed; PR #236 created.
CI on PR: 29 pass (incl. ubuntu build+test, fmt/clippy, CodeQL, coverage).
Sole blocker: `build · test (macos-latest)`. Attempts 1–2 were cancelled by
GitHub in the queue at exactly 15m0s (no runner, 0 steps) — infra queue
timeout, not code. Attempt 3 was queued at handoff; this checkpoint push
starts a fresh run on the new head.
Merge block: repo ruleset refuses a plain merge while that check is
incomplete. Repo auto-merge is disabled. `--admin` was NOT used; it needs
the user's explicit authorization (asked 2026-12-15, unanswered at handoff).
Local proof (this Mac, HEAD `49b2ecb`): every step of the CI macOS job in
`.github/workflows/ci.yml` passes — build workspace, test `--features local`,
build+test `--no-default-features`, test `--workspace` (exit codes verified
on a clean rerun after freeing disk).
Remaining: (1) get macos-latest green (rerun until GitHub assigns a runner)
OR user-authorized admin merge; (2) merge PR #236; (3) verify issue #156
CLOSED; (4) reset local to main.
Next command: `gh pr checks 236 --watch`, then
`gh pr merge 236 --merge --delete-branch` once green.
Open questions: admin-merge authorization (user's call).
Known-broken: none in code found. Infra: GitHub macOS queue cancels jobs
waiting 15m with no runner. `/Volumes/Builds` was at 100Mi free; freed the
16G `target/debug/incremental` cache (now ~12Gi free) — never plain
`cargo clean` (deletes the target symlink); check `df` before big builds.
Handoff note: the restarted `torii-gateway` daemon runs the OLD
`~/.cargo/bin/torii-gateway` binary (2026-10-26). This repo is a library
with no `torii-gateway` bin target, so #156 is NOT in the running daemon
until the sensei/torii side bumps the dependency and reinstalls.
Named enforcement limits: macOS direct-dial bypass (no Seatbelt port/host
filter); Linux port-not-address precision (proxy port is loopback-only, so
any other address on it is dead); CONNECT-only (plain-HTTP forward
deferred); child-side DNS unavailable (UDP blocked, proxy resolves).
