//! Wire-ready JSON contract for non-Rust consumers (gh#105).
//!
//! These structs are the JSON sidecar protocol (`docs/non-rust-surface.md`):
//! `WireRequest` carries an [`InferenceRequest`] per sidecar line, and
//! `WireResponse` an [`InferenceResponse`] (or `StreamEvent` line for
//! streaming). Field names and semantics are stable at protocol v1; the
//! structs derive the SAME serde impls as the typed requests, so the JSON
//! is byte-identical to what Rust callers serialize.
//!
//! A sidecar binary (next slice) reads `WireRequest` JSON on stdin and
//! writes `WireResponse` JSON on stdout. Bindgen/WASM were rejected — see
//! the doc.

use serde::{Deserialize, Serialize};

use super::error::GatewayError;
use super::request::{InferenceRequest, InferenceResponse};

/// Sidecar protocol version. Bump only for breaking field changes.
pub const PROTOCOL_VERSION: u32 = 1;

/// One sidecar request line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireRequest {
    pub protocol_version: u32,
    pub request: InferenceRequest,
}

/// One sidecar response line (non-streaming).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireResponse {
    pub protocol_version: u32,
    pub response: Result<InferenceResponse, WireError>,
}

/// Structured error mirror for the wire: a stable `code` (variant tag)
/// plus the `Display` message. Non-Rust consumers switch on `code`, not
/// on message text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireError {
    /// Slugified variant name (`"timeout"`, `"rate_limit"`, …).
    pub code: String,
    pub message: String,
}

impl WireError {
    /// Build from a [`GatewayError`] — the single place the variant → code
    /// mapping lives, so sidecar and Rust agree.
    pub fn from_gateway(err: &GatewayError) -> Self {
        Self {
            code: error_code(err).to_string(),
            message: err.to_string(),
        }
    }
}

impl From<GatewayError> for WireError {
    fn from(err: GatewayError) -> Self {
        Self::from_gateway(&err)
    }
}

fn error_code(err: &GatewayError) -> &'static str {
    match err {
        GatewayError::RateLimit { .. } => "rate_limit",
        GatewayError::Timeout { .. } => "timeout",
        GatewayError::ProviderError { .. } => "provider_error",
        GatewayError::ModelUnavailable { .. } => "model_unavailable",
        GatewayError::Authentication { .. } => "authentication",
        GatewayError::TokenExpired { .. } => "token_expired",
        GatewayError::Unsupported { .. } => "unsupported",
        GatewayError::AllAttemptsFailed { .. } => "all_attempts_failed",
        GatewayError::NoCandidates { .. } => "no_candidates",
        GatewayError::BudgetExceeded { .. } => "budget_exceeded",
        GatewayError::QuotaExceeded { .. } => "quota_exceeded",
        GatewayError::ModelNotReady { .. } => "model_not_ready",
        GatewayError::AllGated { .. } => "all_gated",
        GatewayError::NotConfigured => "not_configured",
        GatewayError::InvalidConfig(_) => "invalid_config",
        GatewayError::InvalidRequest { .. } => "invalid_request",
        GatewayError::InputRejected { .. } => "input_rejected",
        GatewayError::StructuredOutputInvalid(_) => "structured_output_invalid",
        GatewayError::Network(_) => "network",
        GatewayError::Serialization(_) => "serialization",
        // The wire names the failure that ended the workflow (gh#241 S18).
        GatewayError::WorkflowAborted { source, .. } => error_code(source),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_output_invalid_has_a_stable_wire_code() {
        let err = GatewayError::StructuredOutputInvalid(Box::new(
            crate::types::error::StructuredOutputRejection::new(
                "anthropic".into(),
                "claude".into(),
                "claude".into(),
                crate::types::error::StructuredOutputFailure::Empty,
                None,
                Box::new(crate::types::cost::Attribution {
                    call_id: uuid::Uuid::new_v4(),
                    router: "anthropic".into(),
                    model: "claude".into(),
                    api_model_id: "claude".into(),
                    usage: None,
                    cost: None,
                    cost_basis: crate::types::cost::CostBasis::Unpriced,
                    cost_estimated: None,
                    charged_usd_micros: 0,
                    credential_source: None,
                }),
                Vec::new(),
            ),
        ));
        assert_eq!(error_code(&err), "structured_output_invalid");
    }

    #[test]
    fn wire_request_round_trips_through_json() {
        let req = serde_json::from_value::<InferenceRequest>(serde_json::json!({
            "capability": "text_chat",
            "model": null,
            "router": null,
            "chain": null,
            "payload": {
                "type": "chat",
                "messages": [{"role": "user", "content": {"type": "text", "text": "hi"}}]
            },
            "budget": null,
            "auth": null,
            "panel": null,
            "consensus": null,
            "allow_fallback": true,
            "credentials": {},
            "routing": null
        }))
        .expect("valid chat request");
        let wire = serde_json::json!({
            "protocol_version": 1,
            "request": serde_json::to_value(&req).unwrap()
        });
        let parsed: WireRequest = serde_json::from_value(wire).unwrap();
        assert_eq!(parsed.protocol_version, PROTOCOL_VERSION);
        assert_eq!(parsed.request.capability, req.capability);
    }

    #[test]
    fn wire_error_codes_match_variants() {
        let err = GatewayError::Timeout {
            adapter: "openai".into(),
            model: "gpt-4o".into(),
            duration_ms: 50,
        };
        let wire = WireError::from_gateway(&err);
        assert_eq!(wire.code, "timeout");
        assert!(wire.message.contains("gpt-4o"));
    }

    #[test]
    fn serializing_a_wire_request_with_credentials_is_refused() {
        let mut request = serde_json::from_value::<InferenceRequest>(serde_json::json!({
            "capability": "text_chat",
            "payload": {
                "type": "chat",
                "messages": [{"role": "user", "content": {"type": "text", "text": "hi"}}]
            },
            "credentials": {"openai": "sk-live-secret-value"}
        }))
        .expect("deserializing with credentials is fine; only serializing refuses");
        request
            .credentials
            .insert("only".to_string(), "sk-live-secret-value".to_string());
        let wire = WireRequest {
            protocol_version: 1,
            request,
        };
        let err =
            serde_json::to_string(&wire).expect_err("a wire request with credentials refuses");
        assert!(
            err.to_string()
                .contains("`credentials` is not serializable: InferenceRequest carries per-request credentials"),
            "the refusal propagates through WireRequest: {err}"
        );
    }
}
