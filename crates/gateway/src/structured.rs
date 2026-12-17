//! The output contract for a request carrying `response_format`
//! (gh#239): what the reply must satisfy before the gateway returns
//! it as a success.
//!
//! The failure vocabulary lives here for now; gh#239 S1 (hot track)
//! moves [`StructuredOutputFailure`] and [`SchemaViolation`] into the
//! kernel beside the `StructuredOutputInvalid` error variant that
//! carries them (see `docs/superpowers/specs/2026-12-15-gh239-241-sequencing.md`).
//!
//! Invariant: a failure never carries reply text. A JSON Pointer into
//! the reply is built from the reply's own keys, so it would leak
//! model-generated content into errors and ledger rows. Violations
//! locate the failure in the caller's schema only.

// Consumed by the engine in gh#239 S5/S7 (PR-8); until then the
// contract is exercised by this module's tests only.
#![allow(dead_code)]

use kernel::types::error::GatewayError;
use kernel::types::io::FinishReason;
use kernel::types::request::{Payload, ResponseFormat};
use serde::{Deserialize, Serialize};

/// One schema violation, located in the CALLER'S schema. Never
/// carries reply text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub(crate) struct SchemaViolation {
    /// JSON Pointer to the schema keyword that failed
    /// (`/properties/verdict/enum`), at most 256 chars, cut on a char
    /// boundary.
    pub schema_path: String,
}

impl SchemaViolation {
    pub(crate) fn new(schema_path: impl Into<String>) -> Self {
        let path = schema_path.into();
        let cut = path
            .char_indices()
            .nth(256)
            .map(|(i, _)| i)
            .unwrap_or(path.len());
        Self {
            schema_path: path[..cut].to_string(),
        }
    }
}

/// Why a reply did not satisfy the request's `response_format`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub(crate) enum StructuredOutputFailure {
    /// No text content.
    Empty,
    /// The reply stopped at the token cap (`FinishReason::Length`)
    /// and is not a complete JSON document.
    Truncated,
    /// The content is not a JSON document. Position only, never the
    /// text.
    NotJson { line: usize, column: usize },
    /// The content parsed as JSON but violates the schema. At most 8
    /// entries; `total` is the full count.
    SchemaMismatch {
        violations: Vec<SchemaViolation>,
        total: usize,
    },
}

impl std::fmt::Display for StructuredOutputFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "empty reply"),
            Self::Truncated => write!(f, "truncated at the token cap"),
            Self::NotJson { line, column } => {
                write!(f, "not valid JSON (line {line} column {column})")
            }
            Self::SchemaMismatch { total, .. } => {
                write!(f, "schema mismatch ({total} violations)")
            }
        }
    }
}

impl std::error::Error for StructuredOutputFailure {}

/// What a reply must satisfy, compiled from the request's
/// `response_format`. Parse level only until gh#239 S4 adds schema
/// conformance.
pub(crate) struct OutputContract {
    kind: ContractKind,
}

#[derive(Clone)]
enum ContractKind {
    JsonObject,
    JsonSchema,
}

impl OutputContract {
    /// `Ok(None)` when the payload has no `response_format`.
    pub(crate) fn for_payload(payload: &Payload) -> Result<Option<Self>, GatewayError> {
        let Payload::Chat {
            response_format, ..
        } = payload
        else {
            return Ok(None);
        };
        Ok(match response_format {
            None => None,
            Some(ResponseFormat::JsonObject) => Some(Self {
                kind: ContractKind::JsonObject,
            }),
            Some(ResponseFormat::JsonSchema { .. }) => Some(Self {
                kind: ContractKind::JsonSchema,
            }),
        })
    }

    pub(crate) fn check(
        &self,
        content: Option<&str>,
        finish_reason: Option<FinishReason>,
    ) -> Result<(), StructuredOutputFailure> {
        let Some(content) = content.filter(|c| !c.trim().is_empty()) else {
            return Err(StructuredOutputFailure::Empty);
        };
        let value: serde_json::Value = match serde_json::from_str(content) {
            Ok(value) => value,
            Err(_) if finish_reason == Some(FinishReason::Length) => {
                return Err(StructuredOutputFailure::Truncated);
            }
            Err(e) => {
                return Err(StructuredOutputFailure::NotJson {
                    line: e.line(),
                    column: e.column(),
                });
            }
        };
        // Parse level (S3): a JsonSchema contract only requires one
        // JSON document; S4 adds conformance. JsonObject requires the
        // document to be an object on every provider.
        if matches!(self.kind, ContractKind::JsonObject) && !value.is_object() {
            return Err(StructuredOutputFailure::SchemaMismatch {
                violations: vec![SchemaViolation::new("/type")],
                total: 1,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernel::types::request::Message;

    fn chat_payload(rf: Option<ResponseFormat>) -> Payload {
        Payload::Chat {
            messages: vec![Message::text(
                kernel::types::request::MessageRole::User,
                "hi",
            )],
            system: None,
            max_tokens: None,
            temperature: None,
            tools: Vec::new(),
            response_format: rf,
            tool_choice: None,
            top_p: None,
            stop: Vec::new(),
            seed: None,
            cacheable: false,
            thinking: None,
        }
    }

    fn json_schema_payload() -> Payload {
        chat_payload(Some(ResponseFormat::JsonSchema {
            name: "verdict".to_string(),
            schema: serde_json::json!({"type": "object"}),
            strict: false,
        }))
    }

    #[test]
    fn a_payload_without_response_format_has_no_contract() {
        let contract =
            OutputContract::for_payload(&chat_payload(None)).expect("no contract is not an error");
        assert!(contract.is_none());
    }

    #[test]
    fn a_conforming_document_passes() {
        let contract = OutputContract::for_payload(&json_schema_payload())
            .expect("valid payload")
            .expect("schema payload has a contract");
        assert!(
            contract
                .check(Some(r#"{"verdict":"pass"}"#), Some(FinishReason::Stop))
                .is_ok()
        );
        // Surrounding whitespace is not part of the document.
        assert!(
            contract
                .check(Some("  {\"verdict\":\"pass\"}\n"), Some(FinishReason::Stop))
                .is_ok()
        );
    }

    #[test]
    fn a_fenced_document_is_not_json() {
        let contract = OutputContract::for_payload(&json_schema_payload())
            .expect("valid payload")
            .expect("schema payload has a contract");
        let err = contract
            .check(
                Some("```json\n{\"verdict\":\"pass\"}\n```"),
                Some(FinishReason::Stop),
            )
            .expect_err("a fenced reply is not a JSON document");
        assert!(
            matches!(err, StructuredOutputFailure::NotJson { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn missing_or_blank_content_is_empty() {
        let contract = OutputContract::for_payload(&json_schema_payload())
            .expect("valid payload")
            .expect("schema payload has a contract");
        for content in [None, Some(""), Some("  \n ")] {
            let err = contract
                .check(content, Some(FinishReason::Stop))
                .expect_err("blank content fails");
            assert_eq!(err, StructuredOutputFailure::Empty, "content={content:?}");
        }
    }

    #[test]
    fn a_cut_off_document_at_the_token_cap_is_truncated() {
        let contract = OutputContract::for_payload(&json_schema_payload())
            .expect("valid payload")
            .expect("schema payload has a contract");
        let cut = r#"{"verdict":"pa"#;
        let err = contract
            .check(Some(cut), Some(FinishReason::Length))
            .expect_err("cut-off reply fails");
        assert_eq!(err, StructuredOutputFailure::Truncated);

        // The same text under Stop is a parse failure with a position.
        let err = contract
            .check(Some(cut), Some(FinishReason::Stop))
            .expect_err("unparseable reply fails");
        assert!(
            matches!(err, StructuredOutputFailure::NotJson { line: 1, .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn json_object_accepts_an_object_and_rejects_an_array() {
        let contract = OutputContract::for_payload(&chat_payload(Some(ResponseFormat::JsonObject)))
            .expect("valid payload")
            .expect("JsonObject payload has a contract");
        assert!(
            contract
                .check(Some(r#"{"a":1}"#), Some(FinishReason::Stop))
                .is_ok()
        );
        let err = contract
            .check(Some("[1,2,3]"), Some(FinishReason::Stop))
            .expect_err("an array is not a JSON object");
        assert_eq!(
            err,
            StructuredOutputFailure::SchemaMismatch {
                violations: vec![SchemaViolation::new("/type")],
                total: 1,
            }
        );
    }

    #[test]
    fn a_parse_failure_never_carries_the_reply_text() {
        let contract = OutputContract::for_payload(&json_schema_payload())
            .expect("valid payload")
            .expect("schema payload has a contract");
        let err = contract
            .check(
                Some(r#"{"verdict":"SENTINEL-reply-text""#),
                Some(FinishReason::Stop),
            )
            .expect_err("unparseable reply fails");
        let debug = format!("{err:?}");
        let display = err.to_string();
        assert!(
            !debug.contains("SENTINEL"),
            "Debug leaked reply text: {debug}"
        );
        assert!(
            !display.contains("SENTINEL"),
            "Display leaked reply text: {display}"
        );
    }
}
