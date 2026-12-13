# docs/CHECKPOINT.md — current state (update per commit, overwrite, <40 lines)

Slice: AG-8 backlog (#135–#168, split from #88).
Done: #168, #137, #150/#147, #152, #154, #155, #142, #153, #135, #136, #138, #139, #140, #141, #143 (loop budget backstop; merged #184).
Remaining: #144–#146, #148, #149, #151, #160–#166 (all design-first).
Next command: design + implement #144 (coordinator replan on failed iteration: needs failure-scope + replan-bound question).
Open questions: torii PgJournal adoption of check_caps (torii-side); torii C3/C5 content (external, #135 follow-up/#167); Cloudflare key for #167.
Known-broken: none in repo (macOS CI runner flake known).
Note: tiktoken pinned =5.1.0 (5.0.0 recurses/overflows; 5.2.0+ needs unstable std API on MSRV 1.91.1).
