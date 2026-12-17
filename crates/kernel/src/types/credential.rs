//! Encoding of the per-call credentials channel ([`InferenceRequest.credentials`]).
//!
//! A value is normally a provider **api_key**, sent in the provider's api_key header. For the
//! one attempt on its router it is injected as `RouterConfig.api_key`, or as
//! `RouterConfig.bearer_token` when the operator marked that router bearer-kind by
//! configuring a bearer token. An **OAuth bearer** credential is marked with the
//! [`OAUTH_PREFIX`] so an OAuth-aware adapter presents it as `Authorization: Bearer <token>`
//! instead. The tenant-aware consumer applies the prefix when it fills the map; the adapter
//! recovers the bare token via [`oauth_token`]. Keeping this contract in one place stops the
//! producer (the credential vault consumer) and the consumer (the adapter) from drifting.
//!
//! [`CredentialSource`] is what the engine records about that channel afterwards: whether an
//! attempt presented the caller's value or the router's own.
//!
//! [`InferenceRequest.credentials`]: crate::types::request::InferenceRequest

use serde::{Deserialize, Serialize};

/// What the engine does when the request carries no credential for a
/// candidate's router (gh#240).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CredentialPolicy {
    /// Use the router's own configured credential (the behaviour before gh#240).
    #[default]
    OperatorFallback,
    /// Only candidates whose router has an entry in
    /// [`InferenceRequest::credentials`](crate::types::request::InferenceRequest)
    /// are eligible. The operator's key slots are never presented for this request.
    CallerOnly,
}

impl CredentialPolicy {
    pub fn is_operator_fallback(&self) -> bool {
        matches!(self, Self::OperatorFallback)
    }
}

/// Whose credential an attempt was configured to present (gh#240).
///
/// Recorded on each [`Attempt`](crate::types::trace::Attempt) and on the ledger
/// row of the call, so a platform can tell a call served on a caller's own key
/// from one served on the operator's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CredentialSource {
    /// The router's own configuration: a literal key, a key read from the
    /// environment, an ambient chain, or none at all.
    Operator,
    /// The request's `credentials` entry for this router.
    Caller,
}

/// Marks a `credentials` value as an OAuth bearer token rather than a bare api_key.
pub const OAUTH_PREFIX: &str = "oauth:";

/// If `raw` is an OAuth-marked credential, return the bare bearer token; otherwise `None`
/// (it is a plain api_key). `oauth_token("oauth:abc") == Some("abc")`.
pub fn oauth_token(raw: &str) -> Option<&str> {
    raw.strip_prefix(OAUTH_PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_oauth_vs_api_key() {
        assert_eq!(oauth_token("oauth:sk-oauth-123"), Some("sk-oauth-123"));
        assert_eq!(oauth_token("sk-ant-static"), None);
        // An empty token is still an (empty) oauth marker, not an api_key.
        assert_eq!(oauth_token("oauth:"), Some(""));
    }

    #[test]
    fn caller_only_round_trips_as_snake_case() {
        for (policy, wire) in [
            (CredentialPolicy::OperatorFallback, r#""operator_fallback""#),
            (CredentialPolicy::CallerOnly, r#""caller_only""#),
        ] {
            assert_eq!(serde_json::to_string(&policy).unwrap(), wire);
            assert_eq!(
                serde_json::from_str::<CredentialPolicy>(wire).unwrap(),
                policy
            );
        }
    }

    #[test]
    fn credential_source_serializes_snake_case() {
        for (source, wire) in [
            (CredentialSource::Operator, r#""operator""#),
            (CredentialSource::Caller, r#""caller""#),
        ] {
            assert_eq!(serde_json::to_string(&source).unwrap(), wire);
            assert_eq!(
                serde_json::from_str::<CredentialSource>(wire).unwrap(),
                source
            );
        }
    }
}
