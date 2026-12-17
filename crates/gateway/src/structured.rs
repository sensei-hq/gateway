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

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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

/// Most violations a rejection reports; `total` still counts all.
const MAX_VIOLATIONS: usize = 8;

/// Fixed refusal for a schema that reaches outside itself. Produced
/// only when the gateway's own deny-all retriever refused a fetch.
const EXTERNAL_REF_MESSAGE: &str =
    "response_format schema references an external schema, which is refused";

/// Builds the `InvalidRequest` message for a schema that does not
/// compile: the keyword and schema location only, never the error's
/// `Display` (which can echo schema or instance values).
fn invalid_schema_message(schema_path: &str, keyword: &str) -> String {
    if schema_path.is_empty() {
        format!("response_format schema is not a valid JSON Schema ({keyword})")
    } else {
        format!("response_format schema is not a valid JSON Schema at {schema_path} ({keyword})")
    }
}

/// A retriever that refuses every fetch. The flag records that it was
/// invoked so `for_payload` can choose the fixed external-reference
/// message only when this retriever — not some other failure —
/// refused.
struct DenyRetriever {
    invoked: Arc<AtomicBool>,
}

impl jsonschema::Retrieve for DenyRetriever {
    fn retrieve(
        &self,
        uri: &jsonschema::Uri<String>,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        self.invoked.store(true, Ordering::SeqCst);
        Err(format!("external schema retrieval refused: {}", uri.as_str()).into())
    }
}

/// What a reply must satisfy, compiled from the request's
/// `response_format`.
pub(crate) struct OutputContract {
    kind: ContractKind,
}

impl std::fmt::Debug for OutputContract {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputContract")
            .field(
                "kind",
                &match self.kind {
                    ContractKind::JsonObject => "json_object",
                    ContractKind::JsonSchema { .. } => "json_schema",
                },
            )
            .finish()
    }
}

enum ContractKind {
    JsonObject,
    JsonSchema { validator: jsonschema::Validator },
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
            Some(ResponseFormat::JsonSchema { schema, .. }) => {
                let invoked = Arc::new(AtomicBool::new(false));
                let retriever = DenyRetriever {
                    invoked: invoked.clone(),
                };
                let built = jsonschema::options()
                    .with_retriever(retriever)
                    .with_pattern_options(jsonschema::PatternOptions::regex())
                    .build(schema);
                match built {
                    Ok(validator) => Some(Self {
                        kind: ContractKind::JsonSchema { validator },
                    }),
                    Err(e) => {
                        let message = if invoked.load(Ordering::SeqCst) {
                            EXTERNAL_REF_MESSAGE.to_string()
                        } else {
                            invalid_schema_message(e.schema_path().as_str(), e.kind().keyword())
                        };
                        return Err(GatewayError::InvalidRequest { message });
                    }
                }
            }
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
        match &self.kind {
            ContractKind::JsonObject => {
                // `JsonObject` means a JSON object on every provider.
                if !value.is_object() {
                    return Err(StructuredOutputFailure::SchemaMismatch {
                        violations: vec![SchemaViolation::new("/type")],
                        total: 1,
                    });
                }
            }
            ContractKind::JsonSchema { validator } => {
                // Violations come from schema_path() only —
                // instance_path() is built from the reply's own keys
                // and would leak model-generated text.
                let mut violations = Vec::new();
                let mut total = 0usize;
                for error in validator.iter_errors(&value) {
                    total += 1;
                    if violations.len() < MAX_VIOLATIONS {
                        violations.push(SchemaViolation::new(error.schema_path().as_str()));
                    }
                }
                if total > 0 {
                    return Err(StructuredOutputFailure::SchemaMismatch { violations, total });
                }
            }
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

    fn schema_payload(schema: serde_json::Value) -> Payload {
        chat_payload(Some(ResponseFormat::JsonSchema {
            name: "test".to_string(),
            schema,
            strict: false,
        }))
    }

    fn contract_for(schema: serde_json::Value) -> OutputContract {
        OutputContract::for_payload(&schema_payload(schema))
            .expect("contract compilation")
            .expect("schema payload has a contract")
    }

    #[test]
    fn a_schema_that_is_not_a_schema_is_an_invalid_request() {
        let err = OutputContract::for_payload(&schema_payload(serde_json::json!({"type": 7})))
            .expect_err("a non-schema must be refused");
        assert!(
            matches!(err, GatewayError::InvalidRequest { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn an_invalid_schema_message_does_not_echo_schema_values() {
        let schema = serde_json::json!({"properties": {"a": {"type": "SENTINEL-schema-value"}}});
        let err = OutputContract::for_payload(&schema_payload(schema))
            .expect_err("invalid schema refused");
        let message = err.to_string();
        assert!(
            !message.contains("SENTINEL"),
            "message echoed schema: {message}"
        );
        assert!(
            message.len() <= 512,
            "message too long ({}): {message}",
            message.len()
        );
    }

    /// A listener that counts connections and serves a valid schema, so
    /// a retriever that fetches would both connect and succeed — the
    /// refusal must be the gateway's, with zero connections.
    fn counting_listener() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind listener");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let count = std::sync::Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        std::thread::spawn(move || {
            let body = r#"{"type":"object"}"#;
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        seen.fetch_add(1, Ordering::SeqCst);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (port, count)
    }

    #[test]
    fn an_external_ref_is_refused_with_zero_connections() {
        let (port, connections) = counting_listener();
        let schema = serde_json::json!({
            "$ref": format!("http://127.0.0.1:{port}/schema.json")
        });
        let err = OutputContract::for_payload(&schema_payload(schema))
            .expect_err("external $ref must be refused");
        assert!(
            matches!(err, GatewayError::InvalidRequest { .. }),
            "got {err:?}"
        );
        assert_eq!(
            connections.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the gateway retriever must refuse before any connection"
        );
    }

    #[test]
    fn an_external_metaschema_is_refused_with_zero_connections() {
        let (port, connections) = counting_listener();
        let schema = serde_json::json!({
            "$schema": format!("http://127.0.0.1:{port}/meta.json"),
            "type": "object"
        });
        let err = OutputContract::for_payload(&schema_payload(schema))
            .expect_err("external $schema must be refused");
        assert!(
            matches!(err, GatewayError::InvalidRequest { .. }),
            "got {err:?}"
        );
        assert_eq!(
            connections.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the gateway retriever must refuse before any connection"
        );
    }

    #[test]
    fn a_file_ref_to_a_readable_schema_is_refused() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("gh239-schema-{}.json", std::process::id()));
        std::fs::write(&path, r#"{"type":"object"}"#).expect("write schema file");
        let schema = serde_json::json!({"$ref": format!("file://{}", path.display())});
        let result = OutputContract::for_payload(&schema_payload(schema));
        let _ = std::fs::remove_file(&path);
        let err = result.expect_err("file:// $ref must be refused");
        assert!(
            matches!(err, GatewayError::InvalidRequest { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn an_id_relative_ref_is_refused() {
        let (port, connections) = counting_listener();
        let schema = serde_json::json!({
            "$id": format!("http://127.0.0.1:{port}/base/"),
            "$ref": "other.json"
        });
        let err = OutputContract::for_payload(&schema_payload(schema))
            .expect_err("id-relative $ref must be refused");
        assert!(
            matches!(err, GatewayError::InvalidRequest { .. }),
            "got {err:?}"
        );
        assert_eq!(
            connections.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "relative resolution must not fetch"
        );
    }

    #[test]
    fn a_local_defs_ref_compiles() {
        let contract = contract_for(serde_json::json!({
            "$defs": {"s": {"type": "string"}},
            "type": "object",
            "properties": {"a": {"$ref": "#/$defs/s"}}
        }));
        assert!(
            contract
                .check(Some(r#"{"a":"ok"}"#), Some(FinishReason::Stop))
                .is_ok()
        );
        let err = contract
            .check(Some(r#"{"a":1}"#), Some(FinishReason::Stop))
            .expect_err("number is not a string");
        assert!(
            matches!(err, StructuredOutputFailure::SchemaMismatch { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn a_pattern_keyword_is_validated_with_the_linear_time_engine() {
        // Lookaround is not expressible in the linear-time regex
        // engine, so the schema is refused at compile time.
        let schema = serde_json::json!({"type": "string", "pattern": "a(?=b)"});
        let err = OutputContract::for_payload(&schema_payload(schema))
            .expect_err("lookaround pattern must be refused");
        assert!(
            matches!(err, GatewayError::InvalidRequest { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn a_violation_reports_the_schema_pointer() {
        let contract = contract_for(serde_json::json!({
            "type": "object",
            "properties": {"verdict": {"enum": ["pass", "fail"]}}
        }));
        let err = contract
            .check(Some(r#"{"verdict":"maybe"}"#), Some(FinishReason::Stop))
            .expect_err("enum violation");
        let StructuredOutputFailure::SchemaMismatch { violations, total } = err else {
            panic!("expected SchemaMismatch, got {err:?}");
        };
        assert_eq!(total, 1);
        assert_eq!(violations.len(), 1);
        assert!(
            violations[0].schema_path.contains("verdict")
                && violations[0].schema_path.contains("enum"),
            "schema_path should locate the enum keyword: {}",
            violations[0].schema_path
        );
        assert!(!format!("{violations:?}").contains("maybe"));
    }

    #[test]
    fn violations_are_capped_at_eight_with_the_true_total() {
        let mut properties = serde_json::Map::new();
        let mut reply = serde_json::Map::new();
        for i in 0..10 {
            properties.insert(format!("p{i}"), serde_json::json!({"type": "string"}));
            reply.insert(format!("p{i}"), serde_json::json!(i));
        }
        let contract = contract_for(serde_json::json!({
            "type": "object",
            "properties": properties
        }));
        let content = serde_json::Value::Object(reply).to_string();
        let err = contract
            .check(Some(&content), Some(FinishReason::Stop))
            .expect_err("ten type violations");
        let StructuredOutputFailure::SchemaMismatch { violations, total } = err else {
            panic!("expected SchemaMismatch, got {err:?}");
        };
        assert_eq!(total, 10);
        assert_eq!(violations.len(), 8);
    }

    #[test]
    fn a_model_chosen_property_name_never_reaches_the_failure() {
        // additionalProperties with a schema: the violation is located
        // in the caller's schema, never at the reply's own key.
        let contract = contract_for(serde_json::json!({
            "type": "object",
            "additionalProperties": {"type": "integer"}
        }));
        let err = contract
            .check(Some(r#"{"SENTINEL-key":"x"}"#), Some(FinishReason::Stop))
            .expect_err("additional property violates its schema");
        assert_failure_hides(&err, "SENTINEL");

        // patternProperties + additionalProperties: false.
        let contract = contract_for(serde_json::json!({
            "type": "object",
            "patternProperties": {"^x": {"type": "integer"}},
            "additionalProperties": false
        }));
        let err = contract
            .check(Some(r#"{"SENTINEL-key":1}"#), Some(FinishReason::Stop))
            .expect_err("additional property refused");
        assert_failure_hides(&err, "SENTINEL");
    }

    #[test]
    fn a_violation_never_carries_the_instance_value() {
        let contract = contract_for(serde_json::json!({
            "type": "object",
            "properties": {"a": {"enum": ["ok"]}}
        }));
        let err = contract
            .check(Some(r#"{"a":"SENTINEL-value"}"#), Some(FinishReason::Stop))
            .expect_err("enum violation");
        assert_failure_hides(&err, "SENTINEL");
    }

    fn assert_failure_hides(err: &StructuredOutputFailure, needle: &str) {
        let debug = format!("{err:?}");
        let display = err.to_string();
        let serialised = serde_json::to_string(err).expect("failure serialises");
        for rendering in [&debug, &display, &serialised] {
            assert!(
                !rendering.contains(needle),
                "failure leaked {needle}: {rendering}"
            );
        }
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
