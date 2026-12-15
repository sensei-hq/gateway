use serde::{Deserialize, Serialize};

/// The capabilities the engine can dispatch (gh#208).
///
/// Every variant with an adapter trait (`RerankModel` included) is real:
/// the engine routes it to the registered adapter, and a missing adapter
/// is an ordinary no-candidate miss. The three deprecated variants below
/// (`TextModerate`, `ImageEdit`, `ImageAnalyze`) have NO payload, trait,
/// or dispatch route — the engine answers `Unsupported` for them, honestly
/// naming them unserved. They stay on the surface so existing wires and
/// tier predicates that name them keep deserializing, but no new call
/// should address them. Why they are deprecated (gh#208): each names a
/// port shape that is a speculative schema choice without a provider —
/// moderation needs a category/score vocabulary, image edit needs
/// mask/preserve semantics, image analyze needs an output shape beyond
/// vision chat's — and no consumer asked for any of them. A provider
/// integration that owns those choices revives the variant it needs
/// (payload + trait + dispatch) rather than guessing them here.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    // Text modality
    TextChat,     // multi-turn messages, tools, system prompts -> text
    TextComplete, // single prompt -> text (legacy/Ollama)
    TextEmbed,    // text -> dense vectors
    TextRerank,   // candidates + query -> ranked list (implemented, gh#208)
    TextModerate, // DEPRECATED (gh#208): no payload/trait; see enum doc

    // Image modality
    ImageGenerate, // text -> image(s)
    ImageEdit,     // DEPRECATED (gh#208): no payload/trait; see enum doc
    ImageAnalyze,  // DEPRECATED (gh#208): no payload/trait; see enum doc

    // Audio modality
    AudioTranscribe, // audio -> text (STT)
    AudioGenerate,   // text -> audio (TTS)

    // Video modality
    VideoGenerate, // text/image -> video

    // Decision (System One, gh#72)
    Decision, // state + typed questions (+ images) -> probabilities, not text
}
