# Checkpoint

**Slice:** resolve GitHub issues #97, #99–#113 (gateway). **Branch:** `develop`.
**Last release:** v0.12.0. This slice is unreleased (no tag).

## Done

- 5 commits on `develop`: `4235acd` providers (structured output,
  tool_choice, sampling; timeout classification; wire contract —
  #97 #99 #105), `e231917` gateway (capability gates, Purpose API,
  budget, breaker, observability — #103 #106 #107 #108 #113),
  `0fe8a91` orchestrator (tool-arg validation, async exec with
  timeout/cancel, compaction — #100 #101 #102), `032daef` new crates
  (`mcp-client`, `eval-harness` — #109 #110), `446b65e` docs+CI
  (onboarding drift, CI matrix, examples, changelog — #104 #111 #112).
- Gates green: workspace tests (60 suites), clippy `-D warnings`,
  fmt, no-default-features + `local` legs, MSRV 1.91.1 check, site docs
  sync. Pre-existing: `--all-features` fails on deferred fastembed
  (gh#7), also at HEAD.

## Open

- Push `develop` and open PRs per issue; decide v0.14.0 tag.

## Next

Push `develop`, then PRs. Release steps need your confirmed push/tag.

## Open questions

- None blocking. MCP server in repo is a mock; real-server
  integration not exercised.

## Known-broken

- `--all-features` compile fails on deferred fastembed feature
  (pre-existing, gh#7).
