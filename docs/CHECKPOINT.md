# Checkpoint

**Slice:** resolve GitHub issues #23, #39, #96, #97, #99–#113. **Branch:** merged to `main`.
**Release:** v0.15.0 tagged on `main` (PR #121 + #132).

## Done

- PR #121 merged all 19 issues' work; all 19 closed. PR #132 bumped to
  v0.15.0; tag pushed.
- Gates green on CI throughout: ubuntu+macos test, coverage ≥80%,
  fmt/clippy, MSRV 1.91.1, site, rustdoc. Pre-existing: `cargo audit`
  red on main too (6 RUSTSECs after the ctutils fix; #95 landed one).
- Fixed along the way (all from this slice): MSRV pin 1.90→1.91.1
  (aws-sdk floor), main-ruleset required contexts updated for the OS
  matrix, `try_update` → CAS loop (1.91.1 + 1.99 deprecation), vault
  dup `cfg(test)`, rustdoc links, site dup `kokoro` chip.

## Open

- Remaining backlog (not picked): #88 (AG-8), #38 (vault epic),
  #37 (per-step plane), #36 (OAuth).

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
