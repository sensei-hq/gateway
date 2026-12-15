# docs/CHECKPOINT.md — current state (update per commit, overwrite, <40 lines)

Slice: issue #156 AG-8 egress proxy — IMPLEMENTED locally, all gates green.
Branch `issue/156-egress-proxy`, commits `9af2a06` (red tests) + `f322e5d` (impl) +
`b2c6e89` (docs). Done: per-sandbox CONNECT proxy (`EgressProxy`) + env steering;
Linux deny-rest (landlock `ConnectTcp` to proxy port + TCP-only seccomp, child-hook
self-test); macOS steering-only with NAMED direct-dial gap; fail-closed on setup
failure; Deny/Any/ResourceCaps/fs untouched. fmt, fmt --check, clippy (macOS +
Linux target, `-D warnings`), rustdoc (`-D warnings`), workspace tests 2443 pass.
Remaining: push, open PR (`Closes #156`), poll CI (Linux sandbox tests run there;
local Linux proof is cross-check-green), merge, verify `gh issue view 156` CLOSED,
reset to main.
Next command: `git push -u origin issue/156-egress-proxy` then `gh pr create`.
Open questions: none.
Known-broken: none. Named enforcement limits: macOS direct-dial bypass (no
Seatbelt port/host filter); Linux port-not-address precision (proxy port is
loopback-only, so any other address on it is dead); CONNECT-only (plain-HTTP
forward deferred); child-side DNS unavailable (UDP blocked, proxy resolves).
