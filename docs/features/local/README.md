---
title: Local — Module Reference
doctype: module
module: local
status: implemented
---

# Local

In-process (local) inference behind the same adapter abstraction as cloud, so
local and cloud models compose in one routing config.

## Status

| Feature | Status | Source | Notes |
|---|---|---|---|
| [Embedded inference](embedded-inference.md) | Implemented | `crates/local-providers/src` | llama.cpp / ONNX (ort) / Kokoro; FastEmbed deferred (gh#7, inert) |

## Notes

- **FastEmbed is deferred (gh#7).** Its dependency is disabled (fastembed 5.x
  pins `hf-hub 0.5`, duplicating our `hf-hub 1.0`), so the `fastembed` cargo
  feature is an inert placeholder that will not build. Use `ort` for ONNX
  embeddings or Ollama instead.
- Model resolution + Hugging Face pull live in `crates/local-engine` — see [catalog/model-registry](../catalog/model-registry.md).
- Local models are the `$0` floor of a fallback chain (e.g. the `fallback-specialty` tier).
