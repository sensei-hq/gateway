# docs/CHECKPOINT.md — current state (update per commit, overwrite, <40 lines)

Slice: AG-8 backlog (#135–#168, split from #88).
Done: #168, #137, #150/#147 (done), #152 (done), #154 (min_output_tokens, merged), #155 (selected-candidate clamp, merged), #142 (signal_deadlines export, merged), #153 (real cl100k tokenizer via tiktoken 5.1.0 pin, merged #177).
Remaining: #135 (semantic activation mechanism), + design-first items (#136, #138–#146, #148, #149, #151, #160–#166).
Next command: implement #135 (mechanism-only SemanticScorer trait + threshold + stub tests; content is data, not a dependency).
Open questions: torii C3/C5 content (external, #135/#167); Cloudflare key needed for #167.
Known-broken: none in repo (macOS CI runner flake known).
Note: tiktoken pinned =5.1.0 (5.0.0 recurses/overflows; 5.2.0+ needs unstable std API on MSRV 1.91.1).
