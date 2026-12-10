# Checkpoint

**Slice:** resolve GitHub issues #38 (vault epic). **Branch:** merged to `main`.
**Release:** v0.15.0 tagged on `main` (PR #121 + #132). #38 followed after.

## Done

- #38 (this repo side): V1 AAD crypto, V2 KekProvider (Env +
  SupabaseVault prod provider), V3 VaultStore + Postgres + Vault +
  TenantKeyCache, V4 rotation, V5 cache-in-crate — all verified
  implemented and tested. Last gap, the per-use decrypt audit, shipped
  as a `DecryptAuditor` seam on `Vault` (PR #133, red-first, 31 tests).
- V6 (sensei daemon adoption) is sensei-plane per the epic.

## Open

- Remaining backlog (not picked): #88 (AG-8), #37 (per-step plane),
  #36 (OAuth).

## Next

Pick from the backlog, or work the audit RUSTSECs (serde_json, url,
tokio, rustix — check for patched releases).

## Open questions

- None blocking. MCP server in repo is a mock; real-server
  integration not exercised.

## Known-broken

- `cargo audit` fails (pre-existing ecosystem RUSTSECs), same on
  `main` pre-slice. Required checks do not include audit.
- `--all-features` fails on deferred fastembed feature (gh#7).
