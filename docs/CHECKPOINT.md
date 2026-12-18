# Checkpoint — 2026-12-16

Slice: serial merge finish — #250 (PR-8, #239 hot) reconciled with main.

## Done

- Merged to main: #247 (PR-5), #249 (PR-6), #251 (PR-9), #252 (PR-10),
  #253 (PR-11 docs), #248 (PR-7). #240 stack and #242 already landed.
- #250 reconciled in /tmp/gw250 on feat/239-enforcement-hot: merged
  origin/main; unions in error.rs/execute.rs/panel.rs/stream.rs;
  stream rejection now settles via settle_quota (S13) + disarms guard.
- Local gates on reconciled tree: workspace 2794 passed / 0 failed,
  conformance 813 passed, clippy -D warnings clean, rustdoc clean,
  fmt clean.

## Next command

Push feat/239-enforcement-hot, watch PR #250 CI to green (rerun
--failed if macOS starves), merge #250. Then release commit: 0.17.0
bump (`make bump`) + hand-edit quickstart v0.16.0 tag pin, verify
shipped artifact, confirm main CI green, close #239/#240/#241.

## Open questions

- Owner may revisit 9be58dd (throttled poll waits out the throttle).
- Relay lane init blocked on user "Deliver account key" click +
  muse key deposit; then coordinate with StorySmith (rainy-radiance).
- Builds volume regrows: `reclaim-space --only cargo --keep-days 0
  --apply` before any full rebuild that hits disk pressure.

## Known-broken

- Nothing locally. Site client browser tests need Playwright Chromium
  (removed by reclaim-space); CI provisions its own.
