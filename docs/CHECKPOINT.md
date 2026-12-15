# docs/CHECKPOINT.md — current state (update per commit, overwrite, <40 lines)

Slice: issue #201 adapter-kind — IMPLEMENTED locally, not yet pushed.
Branch `issue/201-adapter-kind`, commit `71006be` (52 files, 432 insertions).
Done: `RouterConfig::adapter: Option<String>` (None = router id, serde-omitted);
facade wires by kind under router id; unmatched/fixed-id-mismatch routers go to
`BuildSkipped`; `strict`+`try_build` fails; red-first tests green; fmt, fmt
--check, clippy (`-D warnings`), rustdoc (`-D warnings`) all green; workspace
tests 2348 pass / 0 fail / 12 ignored.
Remaining: push, open PR (`Closes #201`), poll CI (rerun cancelled macOS only),
merge, verify `gh issue view 201` CLOSED, reset to main.
Next command: `git push -u origin issue/201-adapter-kind` then `gh pr create`.
Open questions: none.
Known-broken: none. Note: fixed-id kinds (anthropic, etc.) still require the
router id to equal the kind — recorded as skipped otherwise (adapter change
out of scope for #201).
