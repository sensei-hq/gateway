//! Who a human answer is attributed and authorized to — the identity vocabulary
//! for gate, signal and human-turn authorization (#193, engine half of torii#47).
//!
//! The core is OPAQUE about identities: [`Principal`] carries an `id` and an
//! optional `role` that only the consumer (torii) resolves against its own
//! identity store. How a principal is authenticated — OIDC, API key, session —
//! is the consumer's concern; the engine only ever names the principal it was
//! handed and checks it against an approver list or the run's issuer.

use serde::{Deserialize, Serialize};

use crate::error::OrchestratorError;

/// One identity allowed to answer a human decision.
///
/// `id` is the consumer's stable principal identifier (a user id, a service
/// identity, a webhook subscription — the engine never inspects it beyond
/// equality). `role` is the consumer's coarse grouping (`Some("ops")`) or
/// `None` when the consumer has no role concept for this principal. Approver
/// lists match principals EXACTLY — both fields must equal an entry's — so a
/// `None` role does not wildcard-match a `Some` role: matching is exact
/// equality on both fields, in the executor's answer APIs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Principal {
    /// The consumer's stable identifier for this principal.
    pub id: String,
    /// The consumer's coarse role for this principal, if any.
    pub role: Option<String>,
}

impl Principal {
    /// A principal with no role.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            role: None,
        }
    }

    /// A principal with a role.
    pub fn with_role(id: impl Into<String>, role: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            role: Some(role.into()),
        }
    }
}

/// A port that validates an identity before the engine records its answer.
///
/// One method, deliberately refusal-shaped: `Ok(())` means the principal is a
/// known, validated identity; `Err` means it is not (unknown principal, stale
/// credential, identity-service failure — all fail closed the same way). The
/// executor maps ANY `Err` to
/// [`OrchestratorError::NotAuthorized`],
/// so an authorizer that cannot reach its identity backend refuses rather
/// than waving the answer through.
///
/// No authorizer wired means identity is taken on trust — the executor's
/// approver-list / issuer match still runs, but the principal itself is not
/// validated. The approver list answers "who MAY answer"; the authorizer
/// answers "who IS this".
#[async_trait::async_trait]
pub trait Authorizer: Send + Sync {
    /// Validate `principal` as a known, authenticated identity.
    async fn authorize(&self, principal: &Principal) -> Result<(), OrchestratorError>;
}
