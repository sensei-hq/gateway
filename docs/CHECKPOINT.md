# docs/CHECKPOINT.md — current state (update per commit, overwrite, <40 lines)

Slice: AG-8 backlog (#135–#168, split from #88) — DONE. Every item merged: #168, #137, #150/#147, #152, #154, #155, #142, #153, #135, #136, #138, #139, #140, #141, #143, #144, #145, #146, #148, #149, #151, #160, #161, #162 (PR #211), #163 (PR #212), #164 (PR #213), #166 (PR #215), #165 (PR #214).
Remaining: data-dependent only — #135 follow-up (torii C3/C5 content, external), #167 (Cloudflare key needed), #168 follow-ups where data/external content is required.
Next command: none for AG-8; external/torii-owned items above are not actionable in this repo.
Open questions: torii PgJournal adoption of check_caps AND snapshot state AND subscribe/renew_lease overrides (torii-side); torii C3/C5 content (external); Cloudflare key for #167.
Known-broken: none in repo (macOS CI runner queue-flake: queued jobs cancel ~15min without a runner; retries pass).
Note: tiktoken pinned =5.1.0 (5.0.0 recurses/overflows; 5.2.0+ needs unstable std API on MSRV 1.91.1).
