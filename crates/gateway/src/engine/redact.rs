//! Chunk-by-chunk stream redaction (gh#208). The orchestrator executor
//! redacts at its own dispatch: every string a hook or journal row
//! receives passes through its `Redactor` first (`redact_text` over the
//! whole chunk string). The gateway's streaming path previously had no
//! equivalent — [`Gateway::execute_stream`] yielded provider chunks
//! unredacted, so any consumer downstream of the gateway (an SSE relay,
//! a log sink) saw secrets the executor would never have journaled.
//! This seam closes that: when a [`StreamRedactor`] is wired, the stream
//! walker applies it to each chunk's content at dispatch, immediately
//! before the `StreamEvent::Chunk` is yielded — the same position, and
//! the same pure-string shape, as the executor's dispatch-time redaction.
//!
//! [`Gateway::execute_stream`]: super::Gateway::execute_stream
//! [`Gateway`]: super::Gateway
//!
//! **The chunk-boundary limit, stated plainly.** A redactor sees ONE
//! chunk at a time and each chunk is judged on its own text. A secret
//! split across two provider chunks (half in one delta, half in the
//! next) matches no pattern in either chunk alone and survives. That
//! is inherent to provider tokenization — chunk boundaries are the
//! provider's arbitrary, not the text's — and no per-chunk hook can fix
//! it. A consumer needing whole-text guarantees must reassemble the
//! stream and redact once over the full text, exactly as the orchestrator
//! does before journaling. What this seam guarantees is that anything
//! recognizable INSIDE a single chunk never reaches the consumer in the
//! clear, and that the unwired default (no redactor) is identity, never
//! a silent pass-through of a wired-but-broken scrubber.

/// A pure, replay-stable scrubber for streamed chunk text (gh#208).
///
/// `MUST` be pure — no I/O, clock, or RNG — because the redacted chunk is
/// both delivered to the consumer and observable to anything downstream
/// that records it; a resume or replay must reproduce it identically. The
/// placeholder is the impl's choice; the gateway never inspects the
/// output beyond delivering it.
///
/// Called once per non-empty content chunk, synchronously, in the stream
/// walker's forward loop — before the `StreamEvent::Chunk` yield. It is
/// NOT applied to tool-call deltas (`StreamChunk::tool_calls`): those
/// are structured fragments the journal redacts whole at its own
/// redaction point, and scrubbing partial JSON text per fragment would
/// corrupt the arguments. See the module doc for the chunk-boundary
/// limit this seam carries.
pub trait StreamRedactor: Send + Sync {
    fn redact_chunk(&self, content: &str) -> String;
}
