# Checkpoint — 2026-12-21

Slice: issues #237, #238, #157, #158 done; #159 awaiting design call.

## Done (branch feat/237-238-157-158, all test-first red/green)

- #237 `RouterConfig.plane`: direct dispatch records the router's plane;
  chain entry keeps precedence; serde default Cloud. 3d540cd2 + 7925668c.
- #238 `activate_semantic`: OnSemantic frontmatter, mutual exclusion,
  loud bad values, serde round-trip. 8f293345 + 9f379682.
- #157 sandbox: env_clear (+PATH, proxy pairs on top), `output_bytes`
  cap with truncation flag, read-confinement both backends (argv0
  carve-out; macOS `/` literal + developer_dir shim chain), cgroup-v2
  memory when delegated (CPU stays rlimit). Reds 7375655b/154c56ee/
  3e1cf22e/7e7fbf1a; greens 784fbff8/2a8d10d1/fb8c638f.
- #158 shell crash reconciler (markers under <base>/.shell-markers) +
  workspace cwd (landed in 2a8d10d1). Reds e1c38710/3b809cd8; green a485b1e9.
- Docs: feature doc deferred list + CHANGELOG (ade17584).
- Gates: workspace 2817 passed / 0 failed, clippy -D warnings clean,
  fmt clean, docs_sync 3/3. Linux sandbox code mirrors patterns;
  verified by PR CI ubuntu leg (no local cross-cc).

## Next command

Push branch + PR to main; merge on green CI. #159 saga: questions
asked (shape / trigger / comp-failure policy), timed out unanswered —
re-ask in PR description thread / chat when owner present.

## Open questions

- #159 design (see above). Recommended defaults: per-tool compensation,
  on run failure, pause loud if a compensation fails.
- Relay lane init still blocked on user Deliver-account-key click.
- Owner may revisit 9be58dd (throttled poll) from the #240 stack.

## Known-broken

- Nothing locally. Site browser tests need Playwright Chromium (CI has it).
