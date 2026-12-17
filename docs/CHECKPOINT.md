# Checkpoint — PR-10 (#241 S18–S20) on `feat/241-workflows-conformance`

Slice: #241 PR-10 (stacked on PR-9 `feat/241-caps-holds`, PR #251).
Done: S18 red `652fd240` + green `305ffe95` (workflows charge caller,
WorkflowAborted); S19 red `58e07ef4` + green `9798ee63` (CallerResolver
stamps both dispatch sites, hold bound by caller dollar cap);
S20 red `f9859d42` + green `ba987f11` (store_conformance behind
`conformance` feature + CI leg). Workspace 2706/0 default features;
conformance suite 6/6; clippy (both feature sets)/doc/fmt clean.
Remaining: PR-10 gate/push/PR (stacked on feat/241-caps-holds);
then PR-11 docs sweep + 0.17.0 release prep.
Next command: gh pr create --base feat/241-caps-holds (title: PR-10 #241 S18-S20).
Open: PRs #247–#251 await merge authorization (none merged by agent);
PR-8/PR-9 sibling-stack reconciliation at merge (incl. `billed()`
WorkflowAborted arm, `cost_usd_micros` in PR-8 S5 tests);
`9be58dd` poll decision for owner; Relay lane registration still
blocked on user account secret + muse key deposit.
Known-broken: nothing. Builds volume ~96% — watch disk before big builds.
