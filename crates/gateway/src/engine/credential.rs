//! The credential one attempt presents (gh#240).
//!
//! A request may carry a provider credential for a router
//! ([`InferenceRequest::credentials`]). [`AttemptAuth`] is the one place that
//! entry becomes the [`RouterConfig`] an adapter is called with, for a unary
//! call and for a stream alike.

use std::borrow::Cow;

use crate::adapters::Model;
use crate::selection::SelectedModel;
use crate::types::config::RouterConfig;
use crate::types::error::GatewayError;
use crate::types::request::InferenceRequest;

/// The [`RouterConfig`] one attempt dispatches with.
pub(super) struct AttemptAuth<'a> {
    /// What the adapter is called with: the candidate's own config, or a copy
    /// of it carrying the caller's credential.
    cfg: Cow<'a, RouterConfig>,
}

impl<'a> AttemptAuth<'a> {
    /// Work out what `candidate`'s attempt presents for `request`.
    pub(super) fn resolve(
        _request: &'a InferenceRequest,
        candidate: &'a SelectedModel,
    ) -> Result<Self, GatewayError> {
        Ok(Self {
            cfg: Cow::Borrowed(&candidate.router_config),
        })
    }

    /// The config to call `adapter` with. The only way to read it out.
    pub(super) fn for_adapter<M: Model + ?Sized>(
        &self,
        _adapter: &M,
    ) -> Result<&RouterConfig, GatewayError> {
        Ok(&self.cfg)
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
}
