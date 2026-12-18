---
title: Embedded Inference
doctype: feature
module: local
status: implemented
source: crates/local-providers/src
---

# Embedded Inference

In-process (local) inference adapters for the gateway. `local-providers` loads
models into the host process and runs generation/embedding directly — no HTTP,
no daemon, no separate provider account — while presenting the exact same
adapter surface the cloud providers use.

Source: `crates/local-providers/src/lib.rs`,
`crates/local-providers/src/adapters/*.rs`,
`crates/local-providers/Cargo.toml`.

## What `local-providers` is

Every embedded engine is wrapped in an adapter that implements the **same
`gateway::adapters::InferenceAdapter` trait** as the ~15 cloud adapters in the
`gateway` crate. The crate deliberately introduces no new abstraction in the
gateway core (see the module doc in `lib.rs`): an embedded adapter is just
another `InferenceAdapter`, so local and cloud models compose in one routing
config, share the same fallback chains, circuit breaker, and budget filtering,
and are selected the same way.

The crate has three modules:

- `adapters` — the engine adapters (all feature-gated).
- `registry` — resolves a stable model id to an on-disk path from three
  sources (`ModelSource::Managed` → `Ollama` → `External`), composed via a
  `ModelResolver`. Managed files live under `~/.sensei/models/`; the Ollama
  resolver is a read-only walk over `~/.ollama/models/`; External is an
  arbitrary user-pointed path.
- `math` — shared helpers (e.g. `l2_normalize_in_place`).

## The engines

| Engine | Adapter(s) | Cargo feature | Native dependency | Capabilities |
| --- | --- | --- | --- | --- |
| llama.cpp (GGUF) | `LlamaCppAdapter`, `EmbeddedLlamaAdapter` | `llama-cpp` | `llama-cpp-2` (C++) | generation + embedding |
| ONNX Runtime | `OrtAdapter` | `ort` | `ort` (C++), `tokenizers`, `ndarray` | embedding only |
| FastEmbed _(deferred, gh#7)_ | `FastembedAdapter` | `fastembed` | `fastembed` (wraps ORT) | embedding only |
| Kokoro-82M (TTS) | `KokoroAdapter` | `kokoro` | `sensei-kokoro` + `ort` (C++) | text-to-speech |

> **The `fastembed` feature is deferred (gh#7).** fastembed 5.x pins `hf-hub 0.5`,
> which would duplicate the `hf-hub 1.0` used for HF download, so the `fastembed`
> optional dependency is disabled and the feature is an inert placeholder — the
> `FastembedAdapter` code below remains for reference but won't build until fastembed
> ships on `hf-hub 1.0`. Use `ort` for ONNX embeddings, or Ollama (the primary
> embedding path) in the meantime.

### Kokoro TTS — `kokoro`

The first *local* text-to-speech engine (gh#23): a `TtsModel` wrapping the
Apache-2.0 **Kokoro-82M** StyleTTS2 model, run as ONNX through the standalone
`sensei-kokoro` crate. Pipeline: `text → G2P → phoneme tokens → ONNX → 24 kHz
WAV`, with the per-language grapheme-to-phoneme frontend behind a `G2p` trait
(the phoneme vocab is shared across languages; English today).

- **Enable**: `local-kokoro` on `sensei-gateway` (or `kokoro` on `local-providers`).
- **G2P licensing (gh#23 gate):** the default build is GPL-free — espeak-ng
  (GPLv3) is deliberately not linked or required. G2P is the crate's own
  English frontend (`crates/kokoro/src/g2p/en.rs`) over the misaki lexicon,
  so redistributing the MIT crates stays clean.
- **Provision** (`HfKokoro` plan): pulls `onnx/model_q8f16.onnx` + a `voices/*.bin`
  from `onnx-community/Kokoro-82M-v1.0-ONNX`. The misaki `us_gold.json` lexicon is
  **GitHub-only** (not on the model repo), so it's supplied as an operator sibling;
  `KokoroConfig::hf_layout("af_heart")` sets the relative paths for the pulled
  `onnx/` + `voices/` layout.
- **Follow-ups**: bundled/auto-fetched lexicon, output-format transcode (emits WAV
  today), multi-voice packs, and an OOV letter-to-sound fallback.

### llama.cpp — `llama_cpp` and `embedded_llama`

Built on `llama-cpp-2`. Two adapters, both behind the `llama-cpp` feature.

**`LlamaCppAdapter`** (`adapters/llama_cpp.rs`) holds exactly one loaded GGUF
model in one mode, chosen at load time via `LlamaCppMode`:

- `LlamaCppMode::Embedding { pooling }` — single-shot `encode()` + per-sequence
  pooled vector read for BERT-class embedding models. Built by
  `LlamaCppConfig::embed(model_id)` (defaults: `n_ctx` 512, `n_threads` 1,
  `n_seq_max` 64, mean pooling). Output vectors are L2-normalised.
- `LlamaCppMode::Generation { default_max_tokens, default_temperature, seed }`
  — autoregressive `decode()` loop with token sampling, formatting messages via
  the model's bundled chat template. Built by `LlamaCppConfig::chat(model_id)`
  (defaults: `n_ctx` 4096, `n_seq_max` 1, `default_max_tokens` 512,
  `default_temperature` 0.0 = greedy, `seed` 42).

Requests whose `model` field disagrees with the adapter's `model_id` return
`GatewayError::ModelUnavailable`. The adapter accepts any `ModelEntry`
regardless of `ModelSource` variant — it only needs the on-disk GGUF path.

Two process-wide singletons back it: `shared_backend()` returns the one-per-
process `LlamaBackend` (init is only allowed once), and `cached_model()` keeps a
`Weak`-referenced cache of loaded `LlamaModel` weights keyed by path, so a
second adapter for the same GGUF clones an `Arc` instead of re-reading a
multi-GB file. The per-adapter `LlamaContext` (KV cache) is behind a `Mutex`, so
concurrent `execute()` calls serialise.

**`EmbeddedLlamaAdapter`** (`adapters/embedded_llama.rs`, #79) presents the
llama.cpp runtime as a **single router** (`embedded-llama`) that serves many
models across capabilities — the same shape as the `ollama` router. It owns a
lazily-built map of per-`(model_id, mode)` `LlamaCppAdapter` workers:

- Which model comes from `request.model` (the engine injects the resolved chain
  model id here); a missing `request.model` is an error.
- Which mode is derived from the payload: `Payload::Embed` → an embedding
  worker, `Payload::Chat` → a generation worker. Non-text payloads (image,
  audio, …) are rejected.
- Model bytes are resolved through a `ModelResolver`, so a model already pulled
  by Ollama is reused in place and nothing ships with the binary. Weights are
  still shared process-wide through `cached_model`, so a second mode of the same
  GGUF is a context build, not a re-read.

### ONNX Runtime — `ort`

`OrtAdapter` (`adapters/ort.rs`) calls ONNX Runtime directly via the `ort`
crate — the lowest-level of the three engines. It exists alongside FastEmbed to
give: custom pooling levers, arbitrary BERT-class ONNX exports (any ONNX whose
tokenizer sits alongside it), and execution-provider/thread tuning.

- `OrtConfig` defaults: `adapter_id` `"ort"`, `model_id` `"default"`,
  `max_length` 256, `pooling` `OrtPoolingStrategy::Mean`, `threads` 1. Builders:
  `OrtConfig::bert(model_id)` (mean pooling) and `OrtConfig::bert_cls(model_id)`
  (CLS-token pooling).
- `OrtPoolingStrategy` has two variants today: `Mean` (attention-masked mean of
  the last hidden state, the sentence-transformers default) and `Cls` (first
  token). A Last-token strategy is noted as addable.
- `load()` reads the ONNX file at `entry.source.path()` plus a sibling
  `tokenizer.json` (only that one file is required). The session is built at
  `GraphOptimizationLevel::Level3` with `config.threads` intra-op threads.
- Runs the model with `input_ids` / `attention_mask` / `token_type_ids`,
  expects a rank-3 `[batch, seq, hidden]` output, pools in Rust, then
  L2-normalises. `Session::run` needs `&mut self`, so calls serialise on a
  `Mutex`.
- The `ort` feature enables the crate's `download-binaries` (ORT is fetched at
  build) plus `ndarray`; the README describes this engine as "ONNX Runtime
  (CPU)".

### FastEmbed — `fastembed`

`FastembedAdapter` (`adapters/fastembed.rs`) wraps `fastembed::TextEmbedding`,
which itself runs on ONNX Runtime but ships hand-tuned, pre-quantised ONNX
exports and the correct pooling/tokenizer defaults for the popular BERT-class
embedding models (MiniLM, BGE, nomic-embed). The value is "one library that
loads any of the standard embedding models correctly."

- `FastembedConfig` defaults: `adapter_id` `"fastembed"`, `model_id`
  `"default"`, `max_length` 256, `pooling` `Pooling::Mean`, `quantization`
  `QuantizationMode::None`. Builder: `FastembedConfig::bert(model_id)`.
- `load()` reads the ONNX file at `entry.source.path()` **plus four sibling
  tokenizer files** in the same directory: `tokenizer.json`, `config.json`,
  `special_tokens_map.json`, `tokenizer_config.json` (the layout produced by
  Qdrant's exports and `optimum-cli export onnx`).
- `TextEmbedding::embed` needs `&mut self`, so calls serialise on a `Mutex`.
  fastembed L2-normalises BERT-class output by default.
- Note: an `Ollama`-sourced entry resolves to a GGUF blob, not ONNX, so loading
  one through this adapter fails at fastembed's ONNX parse step.

## Cargo features

All three engine features are **off by default** (`default = []` in
`Cargo.toml`). Each pulls in heavyweight native dependencies, so they are
strictly opt-in:

| Feature | Enables | Pulls in |
| --- | --- | --- |
| `llama-cpp` | `LlamaCppAdapter` + `EmbeddedLlamaAdapter` | `dep:llama-cpp-2` (C++ toolchain) |
| `fastembed` | `FastembedAdapter` | `dep:fastembed` (C++ / ORT runtime) |
| `ort` | `OrtAdapter` | `dep:ort` + `dep:tokenizers` + `dep:ndarray` (C++, ORT binaries downloaded) |

Because the modules in `adapters/mod.rs` are `#[cfg(feature = ...)]`-gated, a
consumer that enables no feature compiles the crate with the registry and math
helpers but no engine. Enable exactly the engines you need — e.g.
`features = ["fastembed"]` for embeddings only.

## Per-adapter capabilities

Straight from each adapter's `supports()`:

| Adapter | `id()` | `TextEmbed` | `TextChat` | `TextComplete` | Streaming |
| --- | --- | --- | --- | --- | --- |
| `LlamaCppAdapter` (Embedding mode) | `"llama-cpp"` | yes | no | no | no |
| `LlamaCppAdapter` (Generation mode) | `"llama-cpp"` | no | yes | yes | yes (`Payload::Chat`) |
| `EmbeddedLlamaAdapter` | configurable (e.g. `"embedded-llama"`) | yes | yes | yes | yes (generation) |
| `OrtAdapter` | `"ort"` | yes | no | no | no |
| `FastembedAdapter` | `"fastembed"` | yes | no | no | no |

The three embedding-only adapters (`Ort`, `Fastembed`, and `LlamaCpp` in
Embedding mode) reject any non-`Payload::Embed` request and return an error from
`stream()`. `LlamaCppAdapter` in Generation mode implements true token
streaming: a `spawn_blocking` worker emits a `StreamChunk` for each valid UTF-8
prefix increment, ending with a final empty chunk whose `finish_reason` is
`"stop"` (EOS) or `"length"` (hit the token cap).

## Pricing and usage (gh#241)

Embedded models price like any other model — there is no inferred "free":

- With no `pricing` configured a local model is **unpriced**: cost reports as
  `None` with basis `Unpriced` (never $0), and a budget or dollar cap skips it at
  selection. Declare `input_per_1k: 0.0, output_per_1k: 0.0` (plus a `per_request`
  fee if the deployment meters that way) to price it at zero honestly.
- llama.cpp chat derives prompt/generated token counts from the eval path
  (gh#241 S21) and reports them as usage. The embedding engines report usage
  where their runtime exposes counts; where an engine reports none, the call is
  `Unmetered` and dollar caps charge the candidate's presumption.

## When to use local vs cloud

Local (embedded) adapters shine when:

- **Latency on small work matters.** For short embedding queries, calling a
  local Ollama daemon over HTTP spends 5–9x more time in protocol overhead than
  in inference (measured in `rust-embedding-bench`); loading the GGUF/ONNX
  in-process recovers that. The `minilm-bench` harness measured the `ort` (fp32)
  path at ~1.10 ms p50 for single short-text queries on an Apple M4 Max
  (fastembed ~1.71 ms at batch=1).
- **Data must not leave the host**, or you want zero per-request cost and no
  provider account.
- **The model is already on disk** — a GGUF pulled by Ollama, a managed model,
  or a user-pointed ONNX/GGUF — and can be reused in place.

Reach for cloud adapters when you need frontier-scale models, capabilities the
embedded engines don't serve (image, audio, video — the embedded runtime only
covers `TextEmbed` / `TextChat` / `TextComplete`), or you don't want to pay the
native build cost and local compute/memory of loading weights in-process.
Because both are the same `InferenceAdapter`, the common pattern is to mix them
in one fallback chain — e.g. a fast local embedding model first, a cloud
embedder as the fallback.

## Discrepancies / surprises

- **`embedded_llama` has no feature of its own.** `EmbeddedLlamaAdapter` ships
  with the `llama-cpp` feature alongside `LlamaCppAdapter`; there are only three
  features (`llama-cpp`, `fastembed`, `ort`), not four.
- **Stale doc comment on streaming.** The module doc at the top of
  `adapters/llama_cpp.rs` says "Streaming is not yet implemented — `stream()`
  returns an error," but `stream()` is in fact fully implemented for
  `Payload::Chat` (Generation mode). The comment is out of date.
- **Tokenizer-file requirements differ.** `OrtAdapter` needs only a sibling
  `tokenizer.json`; `FastembedAdapter` needs four sibling files
  (`tokenizer.json`, `config.json`, `special_tokens_map.json`,
  `tokenizer_config.json`). A directory that loads under `ort` may not load
  under `fastembed`.
- **Crate split (v0.3.1).** The in-process adapters moved to `local-providers`
  and the model resolvers + HF pull to `local-engine`; the old `gateway-embedded`
  crate was retired. All five crates share one version.

## Scenarios

```gherkin
Feature: Embedded inference
  Scenario: llama.cpp runs a local GGUF chat in-process
    Given the local-llama-cpp feature and a resolved GGUF model
    Then a chat request returns a completion without a network call
  Scenario: FastEmbed produces embeddings locally
    Given the fastembed feature and an embed request
    Then embeddings are returned from the in-process model
```
