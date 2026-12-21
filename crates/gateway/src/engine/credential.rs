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
    /// The caller's value for this router, when the source is `Caller`
    /// (gh#240 S5): one of the secrets `sanitize` scrubs from adapter errors.
    caller: Option<&'a str>,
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
        let (cfg, source, caller) = match request.credentials.get(&candidate.router) {
            Some(credential) => {
                let mut cfg = operator.clone();
                if cfg.bearer_token.is_some() {
                    cfg.bearer_token = Some(credential.clone());
                    cfg.api_key = None;
                } else {
                    cfg.api_key = Some(credential.clone());
                }
                cfg.api_key_env = None;
                (
                    Cow::Owned(cfg),
                    CredentialSource::Caller,
                    Some(credential.as_str()),
                )
            }
            None if request.credential_policy
                == crate::types::credential::CredentialPolicy::CallerOnly =>
            {
                // Structural guard (gh#240 S3c): selection normally skips
                // this candidate first; reaching resolve means it was
                // admitted some other way, and the operator's slots must
                // still never be presented.
                return Err(GatewayError::InputRejected {
                    usage: None,
                    adapter: candidate.router.clone(),
                    message: format!(
                        "request requires a caller credential for router '{}'",
                        candidate.router
                    ),
                });
            }
            None => (Cow::Borrowed(operator), CredentialSource::Operator, None),
        };
        Ok(Self {
            cfg,
            source,
            operator,
            caller,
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
                usage: None,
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
    /// records, classifies or returns it (gh#240 S5). Four steps, in order:
    ///
    /// 1. **Bearer downgrade:** a 401 (`Authentication`) on a bearer-marked
    ///    router (gh#36) is a stale token, not a bad key: it becomes
    ///    `TokenExpired`, so the recorders write no lockout and the walk does
    ///    not fall over. The consumer refreshes its bearer and calls again.
    /// 2. **Caller refusals:** on a caller attempt the provider's refusal
    ///    body is replaced with a fixed message (401/402/403) — refusal
    ///    bodies are where masked key fragments appear. Variant, status and
    ///    403 classification are preserved.
    /// 3. **Exact-value scrub:** every string field has the attempt's secrets
    ///    (caller value and its bare `oauth:` token, plus the operator
    ///    config's `bearer_token`, `api_key` and `api_key_env` value) replaced
    ///    with `[REDACTED]`; a message containing a secret shorter than 8
    ///    bytes is withheld whole, since replacing a short substring would
    ///    mangle unrelated text.
    /// 4. **Transport URLs:** a `Network` error whose URL contains a secret
    ///    loses its URL (`without_url`), keeping the variant.
    ///
    /// Residual: a masked key fragment in a body that is not a 401, 402 or
    /// 403 survives, because only exact values are scrubbed.
    pub(super) fn sanitize(&self, err: GatewayError) -> GatewayError {
        // 1. Bearer downgrade.
        let err = match err {
            GatewayError::Authentication { adapter, message }
                if self.operator.bearer_token.is_some() =>
            {
                GatewayError::TokenExpired { adapter, message }
            }
            other => other,
        };
        // 2. Caller refusal bodies become fixed messages.
        let err = if self.source == CredentialSource::Caller {
            self.fixed_caller_refusal(err)
        } else {
            err
        };
        // 3 + 4. Exact-value scrub and transport-URL stripping.
        let secrets = self.secrets();
        if secrets.is_empty() {
            return err;
        }
        match err {
            GatewayError::Authentication { adapter, message } => GatewayError::Authentication {
                adapter: scrub_field(&adapter, &secrets, false),
                message: scrub_field(&message, &secrets, true),
            },
            GatewayError::TokenExpired { adapter, message } => GatewayError::TokenExpired {
                adapter: scrub_field(&adapter, &secrets, false),
                message: scrub_field(&message, &secrets, true),
            },
            GatewayError::RateLimit {
                adapter,
                retry_after_ms,
            } => GatewayError::RateLimit {
                adapter: scrub_field(&adapter, &secrets, false),
                retry_after_ms,
            },
            GatewayError::ProviderError {
                adapter,
                message,
                status,
            } => GatewayError::ProviderError {
                adapter: scrub_field(&adapter, &secrets, false),
                message: scrub_field(&message, &secrets, true),
                status,
            },
            GatewayError::InputRejected {
                adapter,
                message,
                usage,
            } => GatewayError::InputRejected {
                adapter: scrub_field(&adapter, &secrets, false),
                message: scrub_field(&message, &secrets, true),
                usage,
            },
            GatewayError::Unsupported { adapter, what } => GatewayError::Unsupported {
                adapter: scrub_field(&adapter, &secrets, false),
                what: scrub_field(&what, &secrets, true),
            },
            GatewayError::ModelUnavailable { adapter, model } => GatewayError::ModelUnavailable {
                adapter: scrub_field(&adapter, &secrets, false),
                model: scrub_field(&model, &secrets, false),
            },
            GatewayError::Timeout {
                adapter,
                model,
                duration_ms,
            } => GatewayError::Timeout {
                adapter: scrub_field(&adapter, &secrets, false),
                model: scrub_field(&model, &secrets, false),
                duration_ms,
            },
            GatewayError::InvalidRequest { message } => GatewayError::InvalidRequest {
                message: scrub_field(&message, &secrets, true),
            },
            GatewayError::InvalidConfig(message) => {
                GatewayError::InvalidConfig(scrub_field(&message, &secrets, true))
            }
            GatewayError::Network(e) => {
                let carries_secret = e
                    .url()
                    .is_some_and(|u| secrets.iter().any(|s| u.as_str().contains(s.as_str())));
                if carries_secret {
                    GatewayError::Network(e.without_url())
                } else {
                    GatewayError::Network(e)
                }
            }
            other => other,
        }
    }

    /// Step 2 of [`sanitize`](Self::sanitize): replace a caller attempt's
    /// refusal body with the fixed message for its kind. The 403 wording
    /// classifies identically to the original body under
    /// `classify_403_body`, so classification is preserved.
    fn fixed_caller_refusal(&self, err: GatewayError) -> GatewayError {
        use crate::gates::lockout::LockReason;
        const REJECTED: &str = "provider rejected the caller credential";
        const CREDITS: &str = "provider refused the caller credential: credits exhausted";
        match err {
            GatewayError::Authentication { adapter, .. } => GatewayError::Authentication {
                adapter,
                message: REJECTED.to_string(),
            },
            GatewayError::TokenExpired { adapter, .. } => GatewayError::TokenExpired {
                adapter,
                message: REJECTED.to_string(),
            },
            GatewayError::ProviderError {
                adapter,
                status: Some(401),
                ..
            } => GatewayError::ProviderError {
                adapter,
                message: REJECTED.to_string(),
                status: Some(401),
            },
            GatewayError::ProviderError {
                adapter,
                status: Some(402),
                ..
            } => GatewayError::ProviderError {
                adapter,
                message: CREDITS.to_string(),
                status: Some(402),
            },
            GatewayError::ProviderError {
                adapter,
                message,
                status: Some(403),
            } => {
                let fixed = match crate::gates::lockout::classify(&GatewayError::ProviderError {
                    adapter: adapter.clone(),
                    message: message.clone(),
                    status: Some(403),
                }) {
                    Some(LockReason::CreditsExhausted) => CREDITS,
                    Some(LockReason::QuotaExhausted) => {
                        "provider refused the caller credential: quota exhausted"
                    }
                    _ => "provider refused the caller credential: forbidden",
                };
                GatewayError::ProviderError {
                    adapter,
                    message: fixed.to_string(),
                    status: Some(403),
                }
            }
            other => other,
        }
    }

    /// The exact secret values an error from this attempt must never carry:
    /// the caller value (and its bare token when `oauth:`-marked) plus the
    /// operator config's key slots — read from the original candidate
    /// config, whose slots the caller attempt's clone had cleared.
    /// Longest first, so a marked value is replaced before its bare token.
    fn secrets(&self) -> Vec<String> {
        let mut secrets: Vec<String> = Vec::new();
        if let Some(caller) = self.caller {
            secrets.push(caller.to_string());
            if let Some(bare) = caller.strip_prefix(crate::types::credential::OAUTH_PREFIX) {
                secrets.push(bare.to_string());
            }
        }
        if let Some(v) = &self.operator.bearer_token {
            secrets.push(v.clone());
        }
        if let Some(v) = &self.operator.api_key {
            secrets.push(v.clone());
        }
        if let Some(var) = &self.operator.api_key_env
            && let Ok(v) = std::env::var(var)
        {
            secrets.push(v);
        }
        secrets.retain(|s| !s.is_empty());
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        secrets.dedup();
        secrets
    }
}

/// Scrub one string field of an error (step 3 of
/// [`AttemptAuth::sanitize`]). With `withhold_short` (message fields), a
/// field containing a secret shorter than 8 bytes is withheld whole rather
/// than substring-replaced.
fn scrub_field(text: &str, secrets: &[String], withhold_short: bool) -> String {
    if withhold_short
        && secrets
            .iter()
            .filter(|s| s.len() < 8)
            .any(|s| text.contains(s.as_str()))
    {
        return "[provider message withheld: it contained a credential]".to_string();
    }
    let mut out = text.to_string();
    for secret in secrets.iter().filter(|s| s.len() >= 8) {
        out = out.replace(secret.as_str(), "[REDACTED]");
    }
    out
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
            plane: Default::default(),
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

    #[test]
    fn sanitize_removes_the_exact_credential_from_every_message_field() {
        let candidate = candidate(api_key_router());
        let request = request_with_a_key_for(ROUTER);
        let auth = resolved(&request, &candidate);
        let key = caller_key();
        let shown = format!("echo {key} end");

        let cases: Vec<GatewayError> = vec![
            GatewayError::Authentication {
                adapter: ROUTER.into(),
                message: shown.clone(),
            },
            GatewayError::TokenExpired {
                adapter: ROUTER.into(),
                message: shown.clone(),
            },
            GatewayError::ProviderError {
                adapter: ROUTER.into(),
                message: shown.clone(),
                status: Some(500),
            },
            GatewayError::InputRejected {
                usage: None,
                adapter: ROUTER.into(),
                message: shown.clone(),
            },
            GatewayError::Unsupported {
                adapter: ROUTER.into(),
                what: shown.clone(),
            },
            GatewayError::InvalidRequest {
                message: shown.clone(),
            },
            GatewayError::InvalidConfig(shown.clone()),
            GatewayError::ModelUnavailable {
                adapter: ROUTER.into(),
                model: shown.clone(),
            },
            GatewayError::Timeout {
                adapter: ROUTER.into(),
                model: shown.clone(),
                duration_ms: 10,
            },
        ];
        for err in cases {
            let cleaned = auth.sanitize(err);
            let rendered = format!("{cleaned:?} {cleaned}");
            assert!(
                !rendered.contains(&key),
                "the exact credential is scrubbed from every message field: {rendered}"
            );
            assert!(
                rendered.contains("[REDACTED]")
                    || rendered.contains("provider rejected the caller credential"),
                "a non-refusal message shows the scrub marker (refusals get the fixed message): {rendered}"
            );
        }
    }

    #[test]
    fn sanitize_preserves_variant_and_status() {
        let candidate = candidate(api_key_router());
        let request = request_with_a_key_for(ROUTER);
        let auth = resolved(&request, &candidate);

        let cleaned = auth.sanitize(GatewayError::ProviderError {
            adapter: ROUTER.into(),
            message: "provider body".into(),
            status: Some(503),
        });
        assert!(
            matches!(
                cleaned,
                GatewayError::ProviderError {
                    status: Some(503),
                    ..
                }
            ),
            "variant and status survive sanitizing: {cleaned}"
        );

        let cleaned = auth.sanitize(GatewayError::RateLimit {
            adapter: ROUTER.into(),
            retry_after_ms: Some(7000),
        });
        assert!(
            matches!(
                cleaned,
                GatewayError::RateLimit {
                    retry_after_ms: Some(7000),
                    ..
                }
            ),
            "a rate limit's deadline hint survives: {cleaned}"
        );
    }

    #[test]
    fn sanitize_replaces_a_caller_refusal_body_with_a_fixed_message() {
        let candidate = candidate(api_key_router());
        let request = request_with_a_key_for(ROUTER);
        let auth = resolved(&request, &candidate);
        let body = format!("provider body naming {}", caller_key());

        for err in [
            GatewayError::Authentication {
                adapter: ROUTER.into(),
                message: body.clone(),
            },
            GatewayError::TokenExpired {
                adapter: ROUTER.into(),
                message: body.clone(),
            },
            GatewayError::ProviderError {
                adapter: ROUTER.into(),
                message: body.clone(),
                status: Some(401),
            },
        ] {
            let cleaned = auth.sanitize(err);
            let message = match &cleaned {
                GatewayError::Authentication { message, .. }
                | GatewayError::TokenExpired { message, .. }
                | GatewayError::ProviderError { message, .. } => message.clone(),
                other => panic!("expected a refusal variant, got {other}"),
            };
            assert_eq!(message, "provider rejected the caller credential");
        }

        let cleaned = auth.sanitize(GatewayError::ProviderError {
            adapter: ROUTER.into(),
            message: body.clone(),
            status: Some(402),
        });
        assert!(
            matches!(&cleaned, GatewayError::ProviderError { message, status: Some(402), .. } if message == "provider refused the caller credential: credits exhausted"),
            "402 fixed message, status kept: {cleaned}"
        );

        for (provider_body, fixed) in [
            (
                "insufficient credits on this account",
                "provider refused the caller credential: credits exhausted",
            ),
            (
                "quota exceeded for this month",
                "provider refused the caller credential: quota exhausted",
            ),
            (
                "forbidden",
                "provider refused the caller credential: forbidden",
            ),
        ] {
            let cleaned = auth.sanitize(GatewayError::ProviderError {
                adapter: ROUTER.into(),
                message: provider_body.into(),
                status: Some(403),
            });
            assert!(
                matches!(&cleaned, GatewayError::ProviderError { message, status: Some(403), .. } if message == fixed),
                "403 '{provider_body}' fixed message '{fixed}': {cleaned}"
            );
        }
    }

    #[test]
    fn sanitize_preserves_the_classification_of_a_caller_403() {
        let candidate = candidate(api_key_router());
        let request = request_with_a_key_for(ROUTER);
        let auth = resolved(&request, &candidate);

        for provider_body in [
            "insufficient credits on this account",
            "quota exceeded for this month",
            "forbidden",
        ] {
            let original = GatewayError::ProviderError {
                adapter: ROUTER.into(),
                message: provider_body.into(),
                status: Some(403),
            };
            let before = crate::gates::lockout::classify(&original);
            let cleaned = auth.sanitize(original);
            assert_eq!(
                crate::gates::lockout::classify(&cleaned),
                before,
                "classification preserved for body '{provider_body}'"
            );
        }
    }

    #[test]
    fn sanitize_keeps_a_caller_400_body_but_scrubs_the_key() {
        let candidate = candidate(api_key_router());
        let request = request_with_a_key_for(ROUTER);
        let auth = resolved(&request, &candidate);

        let cleaned = auth.sanitize(GatewayError::ProviderError {
            adapter: ROUTER.into(),
            message: format!("bad request near {} end", caller_key()),
            status: Some(400),
        });
        assert!(
            matches!(&cleaned, GatewayError::ProviderError { message, status: Some(400), .. } if message == "bad request near [REDACTED] end"),
            "a 400 keeps its body with the exact key scrubbed: {cleaned}"
        );
    }

    #[test]
    fn sanitize_keeps_an_operator_401_body_but_scrubs_the_key() {
        let candidate = candidate(api_key_router());
        let request = chat_request();
        let auth = resolved(&request, &candidate);

        let cleaned = auth.sanitize(GatewayError::Authentication {
            adapter: ROUTER.into(),
            message: format!("denied for {}", operator_key()),
        });
        assert!(
            matches!(&cleaned, GatewayError::Authentication { message, .. } if message == "denied for [REDACTED]"),
            "an operator-key refusal keeps its body, exact key scrubbed: {cleaned}"
        );
    }

    #[test]
    fn sanitize_scrubs_the_bare_token_of_an_oauth_credential() {
        let candidate = candidate(api_key_router());
        let mut request = chat_request();
        let bare = format!("sk-bare-{}", "0123456789abcdef");
        request
            .credentials
            .insert(ROUTER.to_string(), format!("oauth:{bare}"));
        let auth = resolved(&request, &candidate);

        let cleaned = auth.sanitize(GatewayError::ProviderError {
            adapter: ROUTER.into(),
            message: format!("token {bare} and oauth:{bare} refused"),
            status: Some(400),
        });
        let rendered = format!("{cleaned:?} {cleaned}");
        assert!(
            !rendered.contains(&bare),
            "neither the bare token nor the oauth:-marked value survives: {rendered}"
        );
    }

    #[test]
    fn sanitize_scrubs_the_operators_key_on_a_caller_attempt() {
        let candidate = candidate(api_key_router());
        let request = request_with_a_key_for(ROUTER);
        let auth = resolved(&request, &candidate);

        let cleaned = auth.sanitize(GatewayError::ProviderError {
            adapter: ROUTER.into(),
            message: format!("saw operator key {} in an echo", operator_key()),
            status: Some(400),
        });
        assert!(
            matches!(&cleaned, GatewayError::ProviderError { message, .. } if message == "saw operator key [REDACTED] in an echo"),
            "secrets come from the original candidate config, not the cleared clone: {cleaned}"
        );
    }

    #[test]
    fn sanitize_scrubs_a_key_resolved_from_api_key_env() {
        const VAR: &str = OPERATOR_KEY_ENV;
        let env_secret = format!("sk-env-{}", "0123456789abcdef");
        // SAFETY: test-only; restored by removing the variable below. No
        // other test reads VAR.
        unsafe { std::env::set_var(VAR, &env_secret) };

        let candidate = candidate(with_an_env_key(router(None, None)));
        let request = request_with_a_key_for(ROUTER);
        let auth = resolved(&request, &candidate);

        let cleaned = auth.sanitize(GatewayError::ProviderError {
            adapter: ROUTER.into(),
            message: format!("env key {env_secret} refused"),
            status: Some(400),
        });
        // SAFETY: test-only cleanup paired with the set above.
        unsafe { std::env::remove_var(VAR) };

        assert!(
            matches!(&cleaned, GatewayError::ProviderError { message, .. } if message == "env key [REDACTED] refused"),
            "the value api_key_env resolves to is a scrub secret: {cleaned}"
        );
    }

    #[test]
    fn sanitize_withholds_a_message_containing_a_short_secret() {
        let candidate = candidate(router(Some("op1".to_string()), None));
        let request = request_with_a_key_for(ROUTER);
        let auth = resolved(&request, &candidate);

        let cleaned = auth.sanitize(GatewayError::ProviderError {
            adapter: ROUTER.into(),
            message: "op1 failed upstream".into(),
            status: Some(500),
        });
        assert!(
            matches!(&cleaned, GatewayError::ProviderError { message, status: Some(500), .. } if message == "[provider message withheld: it contained a credential]"),
            "a message containing a short secret is withheld whole: {cleaned}"
        );
    }

    #[tokio::test]
    async fn sanitize_strips_the_url_from_a_network_error_that_carries_the_key_and_keeps_the_variant()
     {
        let candidate = candidate(api_key_router());
        let request = request_with_a_key_for(ROUTER);
        let auth = resolved(&request, &candidate);

        let url = format!("http://127.0.0.1:1/chat?key={}", caller_key());
        let raw = reqwest::Client::new()
            .get(&url)
            .send()
            .await
            .expect_err("a closed local port refuses");
        let original = GatewayError::Network(raw);
        let cleaned = auth.sanitize(original);

        assert!(
            matches!(cleaned, GatewayError::Network(_)),
            "the variant is preserved: {cleaned}"
        );
        assert!(
            !cleaned.to_string().contains(&caller_key()),
            "the secret in the URL is gone: {cleaned}"
        );
        assert!(
            !cleaned.should_trigger_fallback(&[]),
            "fallback semantics are unchanged (Network never falls back)"
        );
        assert_eq!(
            crate::engine::util::stream_error_code(&cleaned),
            "network",
            "the stream error code is unchanged"
        );
    }
}
