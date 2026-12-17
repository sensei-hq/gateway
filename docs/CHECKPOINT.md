# Checkpoint — PR-10 (#241 S18–S20) on `feat/241-workflows-conformance`

Slice: #241 PR-10 (stacked on PR-9 `feat/241-caps-holds`, PR #251).
Done: S18 red `652fd240` + green `305ffe95` — workflows charge caller
(`execute_consensus_for`/`execute_purpose_for`, full identity inherit),
once-per-workflow auth/limits gate, `GatewayError::WorkflowAborted`
{source, served_attributions} (bare source when nothing served;
is_retryable/wire/stream codes delegate). Workspace 2697/0, clippy/doc/fmt clean.
Remaining: S19 orchestrator CallerResolver + hold-bounding clamp;
S20 `store_conformance` module + feature + CI leg; then PR-10 gate/push/PR.
Next command: write S19 red tests (`crates/orchestrator/src/executor/tests/caller_caps.rs`).
Open: PRs #247–#251 await merge authorization (none merged by agent);
PR-8/PR-9 sibling-stack reconciliation at merge (incl. `billed()`
WorkflowAborted arm, `cost_usd_micros` in PR-8 S5 tests);
`9be58dd` poll decision for owner; Relay lane registration still
blocked on user account secret + muse key deposit.
Known-broken: nothing. Builds volume ~96% — watch disk before big builds.
