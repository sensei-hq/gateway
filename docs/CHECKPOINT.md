# Checkpoint

**Slice:** resolve GitHub issues #36, #37, #38, #88. **Branch:** merged to `main`.
**Release:** v0.15.0 tagged on `main` (PR #121 + #132).

## Done

- #37 (PR #134): Plane on ChainEntry + ExecutionLocation on
  Attempt/ExecutionTrace.
- #38 (PR #133): vault epic done in-repo (V1–V5 verified); per-use
  decrypt audit hook added. V6 is sensei-plane.
- #88: split into #135–#168 (34 sub-issues); 4 bullets already done.
- #36 (PR #169): RouterConfig.bearer_token + GatewayError::TokenExpired
  (refresh signal, no fallback/lockout) for bearer-marked routers;
  BYOK unchanged. Also fixed CI concurrency: per-event groups (push and
  pull_request runs were cancelling each other).

## Open

- Backlog: #135–#168 (AG-8 sub-issues, lower priority). No blocking
  original issues remain.

## Next

Pick an AG-8 sub-issue when ready, or work the audit RUSTSECs
(serde_json, url, tokio, rustix — check for patched releases).

## Open questions

- None blocking. MCP server in repo is a mock; real-server
  integration not exercised.

## Known-broken

- `cargo audit` now passes (0 vulns; the last one, RUSTSEC-2026-0459,
  is a documented audit.toml exception — never compiled). Unmaintained
  warnings (chrono, humantime, paste, number_prefix, yanked chacha20)
  stay visible per house rule.
- `--all-features` fails on deferred fastembed feature (gh#7).
- macOS CI jobs intermittently cancel (runner flakiness); rerun works.
