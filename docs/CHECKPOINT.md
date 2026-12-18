# Checkpoint — 2026-12-18

Slice: 0.17.0 release — bump cut, docs fix riding release branch.

## Done

- All stacks merged to main: #242 foundation, #240 stack (#243–#246),
  #247 (PR-5), #249 (PR-6), #248 (PR-7), #251 (PR-9), #252 (PR-10),
  #253 (PR-11 docs), #250 (PR-8) — merge 55ffa15b.
- `make bump v=minor` on release-0.17.0: full check green, bump commit
  1ca0ca0e, annotated tag v0.17.0 pushed, 11.1GiB target reclaimed.
- Fix edits: quickstart + observability pins → v0.17.0, CHANGELOG
  headed `## 0.17.0 (2026-12-18)`. docs_sync gate 3/3 green.

## Next command

Push release-0.17.0 fix commit, PR → main, merge on green CI. Then
verify shipped artifact (release-build a bin from tag v0.17.0, run
--version), confirm main CI green, close #239/#240/#241. Sensei
consumer re-pin to v0.17.0 pending (bump reminder).

## Open questions

- Owner may revisit 9be58dd (throttled poll waits out the throttle).
- Relay lane init blocked on user "Deliver account key" click +
  muse key deposit; then coordinate with StorySmith (rainy-radiance).

## Known-broken

- Tag v0.17.0 tree: docs_sync red (quickstart pin lags) until fix
  commit reaches main — same wart as v0.16.0 (d21f9a47). Harmless.
- Site client browser tests need Playwright Chromium; CI provides it.
