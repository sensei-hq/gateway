//! The credential one attempt presents (gh#240).
//!
//! A request may carry a provider credential for a router
//! ([`InferenceRequest::credentials`]). [`AttemptAuth`] is the one place that
//! entry becomes the [`RouterConfig`] an adapter is called with, for a unary
//! call and for a stream alike. The two adapter call sites in
//! `engine/dispatch.rs` take an `AttemptAuth`, read the config out through
//! [`AttemptAuth::for_adapter`] and pass what the adapter returns through
//! [`AttemptAuth::sanitize`].

use std::borrow::Cow;

use crate::adapters::Model;
use crate::selection::SelectedModel;
use crate::types::config::RouterConfig;
use crate::types::credential::CredentialSource;
use crate::types::error::GatewayError;
use crate::types::request::InferenceRequest;

/// The [`RouterConfig`] one attempt dispatches with, and whose credential it
/// carries.
pub(super) struct AttemptAuth<'a> {
    /// What the adapter is called with: the candidate's own config, or a copy
    /// of it carrying the caller's credential.
    cfg: Cow<'a, RouterConfig>,
    /// Whose credential `cfg` carries.
    source: CredentialSource,
    /// The candidate's own config. Its `bearer_token` is what marks the router
    /// bearer-kind, whoever's credential the attempt presents.
    operator: &'a RouterConfig,
}

impl<'a> AttemptAuth<'a> {
    /// Work out what `candidate`'s attempt presents for `request`.
    ///
    /// An entry for the candidate's router in `request.credentials` replaces the
    /// router's own credential on a copy of its config, for this attempt only:
    /// in the bearer slot on a bearer-marked router (gh#36), where the adapter
    /// reads it ahead of everything else, and in the api-key slot on any other.
    /// The copy's other key slots are cleared, so it holds the caller's
    /// credential and none of the operator's: an adapter that reads `api_key`
    /// or `api_key_env` itself, not in the order `bearer_token`, `api_key`,
    /// `api_key_env`, still cannot present the operator's key on a caller's
    /// attempt. `headers` are copied as configured: the engine cannot tell
    /// which of them are credentials.
    ///
    /// With no entry the attempt runs on the candidate's config as it stands,
    /// unless the request is `CallerOnly` — then resolve refuses with
    /// `InputRejected`: selection normally skips such a candidate first, and
    /// this is the structural guard behind it. The candidate's config is
    /// never written.
    pub(super) fn resolve(
        request: &'a InferenceRequest,
        candidate: &'a SelectedModel,
    ) -> Result<Self, GatewayError> {
        let operator = &candidate.router_config;
        let (cfg, source) = match request.credentials.get(&candidate.router) {
            Some(credential) => {
                let mut cfg = operator.clone();
                if cfg.bearer_token.is_some() {
                    cfg.bearer_token = Some(credential.clone());
                    cfg.api_key = None;
                } else {
                    cfg.api_key = Some(credential.clone());
                }
                cfg.api_key_env = None;
                (Cow::Owned(cfg), CredentialSource::Caller)
            }
            None if request.credential_policy
                == crate::types::credential::CredentialPolicy::CallerOnly =>
            {
                // Structural guard (gh#240 S3c): selection normally skips
                // this candidate first; reaching resolve means it was
                // admitted some other way, and the operator's slots must
                // still never be presented.
                return Err(GatewayError::InputRejected {
                    adapter: candidate.router.clone(),
                    message: format!(
                        "request requires a caller credential for router '{}'",
                        candidate.router
                    ),
                });
            }
            None => (Cow::Borrowed(operator), CredentialSource::Operator),
        };
        Ok(Self {
            cfg,
            source,
            operator,
        })
    }

    /// Whose credential this attempt presents: the caller's, when the request
    /// carried one for the candidate's router, and otherwise the router's own,
    /// whatever that is (a key, an ambient chain, or nothing). It is what the
    /// attempt and the call's ledger row record.
    pub(super) fn source(&self) -> CredentialSource {
        self.source
    }

    /// The config to call `adapter` with. The only way to read it out.
    ///
    /// A caller's credential is handed only to an adapter that declares it
    /// presents the per-call key ([`Model::uses_router_credential`], gh#240
    /// S4): for any other adapter the attempt is refused with
    /// `InputRejected` — the credential is never silently dropped onto
    /// ambient auth. An operator-source attempt is never refused here.
    pub(super) fn for_adapter<M: Model + ?Sized>(
        &self,
        adapter: &M,
    ) -> Result<&RouterConfig, GatewayError> {
        if self.source == CredentialSource::Caller && !adapter.uses_router_credential() {
            return Err(GatewayError::InputRejected {
                adapter: adapter.id().to_string(),
                message: format!(
                    "adapter '{}' does not present per-request credentials",
                    adapter.id()
                ),
            });
        }
        Ok(&self.cfg)
    }

    /// Applied to every error this attempt's dispatch returns, before anything
    /// records, classifies or returns it.
    ///
    /// A 401 (`Authentication`) on a bearer-marked router (gh#36) is a stale
    /// token, not a bad key: it becomes `TokenExpired`, so the recorders write
    /// no lockout and the walk does not fall over. The consumer refreshes its
    /// bearer and calls again. Every other error passes through unchanged.
    pub(super) fn sanitize(&self, err: GatewayError) -> GatewayError {
        match err {
            GatewayError::Authentication { adapter, message }
                if self.operator.bearer_token.is_some() =>
            {
                GatewayError::TokenExpired { adapter, message }
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::chat_request;
    use crate::types::capability::Capability;
    use crate::types::config::ModelConfig;
    use std::collections::HashMap;

    const ROUTER: &str = "byok";

    /// The key the operator configured on the router.
    fn operator_key() -> String {
        format!("sk-{}", "operator-0123456789abcdef")
    }

    /// The key the caller sends with the request.
    fn caller_key() -> String {
        format!("sk-{}", "caller-fedcba9876543210")
    }

    fn router(api_key: Option<String>, bearer_token: Option<String>) -> RouterConfig {
        RouterConfig {
            adapter: None,
            url: "http://localhost".to_string(),
            api_key_env: None,
            api_key,
            bearer_token,
            enabled: true,
            timeout_ms: None,
            headers: HashMap::new(),
        }
    }

    /// A router that authenticates with the operator's api key.
    fn api_key_router() -> RouterConfig {
        router(Some(operator_key()), None)
    }

    /// A router marked bearer-kind by the operator's bearer token.
    fn bearer_router() -> RouterConfig {
        router(None, Some(operator_key()))
    }

    /// The variable an operator's router names in `api_key_env`. No test sets
    /// it: what a caller's attempt must not carry is the name.
    const OPERATOR_KEY_ENV: &str = "GW240_OPERATOR_KEY";

    /// `router`, with the operator's key also reachable through `api_key_env`.
    fn with_an_env_key(router: RouterConfig) -> RouterConfig {
        RouterConfig {
            api_key_env: Some(OPERATOR_KEY_ENV.to_string()),
            ..router
        }
    }

    /// A bearer-marked router whose operator also filled both api-key slots.
    fn bearer_router_with_every_key_slot() -> RouterConfig {
        with_an_env_key(router(Some(operator_key()), Some(operator_key())))
    }

    /// A selected candidate on [`ROUTER`], configured as `router_config`.
    fn candidate(router_config: RouterConfig) -> SelectedModel {
        SelectedModel {
            model: "byok-model".to_string(),
            router: ROUTER.to_string(),
            router_config,
            model_config: ModelConfig {
                id: "byok-model".to_string(),
                api_model_id: None,
                provider: ROUTER.to_string(),
                family: None,
                capabilities: vec![Capability::TextChat],
                context_window: 4096,
                max_output_tokens: 1024,
                pricing: None,
                catalog: None,
                supports_structured_output: true,
                supports_tool_calling: true,
                supports_vision: true,
            },
            api_model_id: "byok-model".to_string(),
            priority: 1,
            cost_estimate: None,
            plane: Default::default(),
        }
    }

    /// A request carrying the caller's key for `router`.
    fn request_with_a_key_for(router: &str) -> InferenceRequest {
        let mut request = chat_request();
        request.credentials.insert(router.to_string(), caller_key());
        request
    }

    struct AnyAdapter;

    impl Model for AnyAdapter {
        fn id(&self) -> &str {
            ROUTER
        }

        fn uses_router_credential(&self) -> bool {
            true
        }
    }

    /// An adapter that reads no per-call key and does not say so (gh#240 S4).
    struct UndeclaredAdapter;

    impl Model for UndeclaredAdapter {
        fn id(&self) -> &str {
            ROUTER
        }
    }

    /// What an adapter would be called with for this attempt.
    fn presented<'a>(auth: &'a AttemptAuth<'_>) -> &'a RouterConfig {
        auth.for_adapter(&AnyAdapter)
            .expect("an attempt hands its config to the adapter")
    }

    fn resolved<'a>(
        request: &'a InferenceRequest,
        candidate: &'a SelectedModel,
    ) -> AttemptAuth<'a> {
        match AttemptAuth::resolve(request, candidate) {
            Ok(auth) => auth,
            Err(e) => panic!("the attempt resolves a credential, got {e}"),
        }
    }

    #[test]
    fn resolve_puts_a_caller_key_in_the_api_key_slot() {
        let candidate = candidate(api_key_router());
        let request = request_with_a_key_for(ROUTER);

        let auth = resolved(&request, &candidate);

        let cfg = presented(&auth);
        assert!(
            cfg.api_key.as_deref() == Some(caller_key().as_str()),
            "the caller's key replaces the operator's in the api-key slot"
        );
        assert!(
            cfg.bearer_token.is_none(),
            "an api-key router does not become bearer-kind"
        );
    }

    #[test]
    fn resolve_puts_a_caller_key_in_the_bearer_slot_on_a_bearer_router() {
        let candidate = candidate(bearer_router());
        let request = request_with_a_key_for(ROUTER);

        let auth = resolved(&request, &candidate);

        let cfg = presented(&auth);
        assert!(
            cfg.bearer_token.as_deref() == Some(caller_key().as_str()),
            "the caller's token replaces the operator's in the bearer slot"
        );
        assert!(
            cfg.api_key.as_deref() != Some(caller_key().as_str()),
            "the caller's token is not also written to the api-key slot"
        );
    }

    #[test]
    fn resolve_borrows_the_router_config_when_the_request_carries_no_credential() {
        let candidate = candidate(api_key_router());

        let request = chat_request();
        let auth = resolved(&request, &candidate);
        assert!(
            std::ptr::eq(presented(&auth), &candidate.router_config),
            "with no credential the attempt runs on the candidate's own config"
        );

        let request = request_with_a_key_for("another-router");
        let auth = resolved(&request, &candidate);
        assert!(
            std::ptr::eq(presented(&auth), &candidate.router_config),
            "a credential for another router is not presented on this one"
        );
    }

    #[test]
    fn resolve_never_mutates_the_candidate_config() {
        for operator in [api_key_router(), bearer_router()] {
            let candidate = candidate(operator.clone());
            let request = request_with_a_key_for(ROUTER);

            let auth = resolved(&request, &candidate);

            assert!(
                !std::ptr::eq(presented(&auth), &candidate.router_config),
                "the caller's credential is written to a copy, never to the candidate's config"
            );
            assert!(
                candidate.router_config.api_key == operator.api_key
                    && candidate.router_config.bearer_token == operator.bearer_token
                    && candidate.router_config.api_key_env == operator.api_key_env,
                "the candidate keeps the operator's credential slots"
            );
        }
    }

    #[test]
    fn a_caller_attempt_clears_the_operators_env_key_on_an_api_key_router() {
        // The operator's key is in the environment alone, or in both slots.
        for operator in [
            with_an_env_key(router(None, None)),
            with_an_env_key(api_key_router()),
        ] {
            let candidate = candidate(operator);
            let request = request_with_a_key_for(ROUTER);

            let auth = resolved(&request, &candidate);

            let cfg = presented(&auth);
            assert!(
                cfg.api_key.as_deref() == Some(caller_key().as_str()),
                "the api-key slot holds the caller's key"
            );
            assert!(
                cfg.api_key_env.is_none(),
                "the attempt does not name the variable the operator's key is read from"
            );
            assert!(
                candidate.router_config.api_key_env.as_deref() == Some(OPERATOR_KEY_ENV),
                "the slot is cleared on the attempt's copy, not on the candidate's config"
            );
        }
    }

    #[test]
    fn a_caller_attempt_clears_the_operators_api_key_and_env_key_on_a_bearer_router() {
        let candidate = candidate(bearer_router_with_every_key_slot());
        let request = request_with_a_key_for(ROUTER);

        let auth = resolved(&request, &candidate);

        let cfg = presented(&auth);
        assert!(
            cfg.bearer_token.as_deref() == Some(caller_key().as_str()),
            "the bearer slot holds the caller's token"
        );
        assert!(
            cfg.api_key.is_none(),
            "the attempt does not carry the operator's api key beside the caller's bearer"
        );
        assert!(
            cfg.api_key_env.is_none(),
            "the attempt does not name the variable the operator's key is read from"
        );
        assert!(
            candidate.router_config.api_key.as_deref() == Some(operator_key().as_str())
                && candidate.router_config.api_key_env.as_deref() == Some(OPERATOR_KEY_ENV),
            "the slots are cleared on the attempt's copy, not on the candidate's config"
        );
    }

    #[test]
    fn resolve_refuses_caller_only_without_a_credential() {
        use crate::types::credential::CredentialPolicy;
        let candidate = candidate(api_key_router());
        let mut request = chat_request();
        request.credential_policy = CredentialPolicy::CallerOnly;

        match AttemptAuth::resolve(&request, &candidate) {
            Err(GatewayError::InputRejected { message, .. }) => assert!(
                !message.contains(&caller_key()),
                "the refusal never names a key: {message}"
            ),
            _ => panic!("CallerOnly without a credential for the router is refused structurally"),
        }
    }

    #[test]
    fn a_caller_credential_for_an_adapter_that_does_not_declare_it_is_rejected() {
        let candidate = candidate(api_key_router());
        let request = request_with_a_key_for(ROUTER);
        let auth = resolved(&request, &candidate);

        match auth.for_adapter(&UndeclaredAdapter) {
            Err(GatewayError::InputRejected { message, .. }) => {
                assert!(
                    message.contains(ROUTER),
                    "the refusal names the adapter: {message}"
                );
                assert!(
                    !message.contains(&caller_key()),
                    "the refusal never names the key: {message}"
                );
            }
            Ok(_) => panic!("a caller credential is refused, never silently dropped"),
            Err(other) => panic!("expected InputRejected, got {other}"),
        }
    }

    #[test]
    fn an_operator_configured_key_on_such_an_adapter_is_left_alone() {
        let candidate = candidate(api_key_router());
        let request = chat_request();
        let auth = resolved(&request, &candidate);

        let cfg = presented(&auth);
        assert_eq!(
            cfg.api_key.as_deref(),
            Some(operator_key().as_str()),
            "the refusal applies only to a caller's credential; the operator's \
             configured key still reaches an adapter that does not declare it"
        );
    }

    #[test]
    fn a_caller_attempt_on_a_bearer_router_is_still_bearer_kind() {
        let candidate = candidate(bearer_router_with_every_key_slot());
        let request = request_with_a_key_for(ROUTER);

        let auth = resolved(&request, &candidate);

        assert!(
            presented(&auth).bearer_token.is_some(),
            "the adapter is handed a bearer-marked config"
        );
        let refused = auth.sanitize(GatewayError::Authentication {
            adapter: ROUTER.to_string(),
            message: "answered 401".to_string(),
        });
        assert!(
            matches!(refused, GatewayError::TokenExpired { .. }),
            "a 401 on the caller's bearer is still the refresh signal, got {refused}"
        );
    }
}
