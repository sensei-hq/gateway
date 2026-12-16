use std::collections::HashMap;

use futures::stream::StreamExt;
use reqwest::Client;

use kernel::types::config::RouterConfig;
use kernel::types::error::GatewayError;

/// Default per-request timeout when a router has no explicit `timeout_ms`
/// (gh#99). A bare `reqwest::Client` has NO timeout, so a wedged endpoint
/// (accepted but never answered) hangs the caller forever. 120s matches
/// Ollama's long-standing default and gives slow local models room to answer.
///
/// Dual semantics of the knob (gh#194): on unary paths the resolved value is
/// a **total deadline** for the whole request; on streaming paths the same
/// value is reused three ways — a **connect deadline** (see
/// [`build_streaming_client`]), a **time-to-first-byte bound** (the
/// `tokio::time::timeout` around `send`), and an **inter-chunk idle bound**
/// (see the crate-internal `bounded_stream` wrapper). A stream that keeps
/// making progress therefore
/// outlives any total timeout, while a wedged or stalled one still ends.
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// Effective timeout for `config`: the operator's `timeout_ms` when set,
/// otherwise [`DEFAULT_TIMEOUT_SECS`]. Exposed so the default is testable
/// without waiting out a real timeout.
///
/// The value is reused for every bound on the request: on unary paths it is
/// the total deadline; on streaming paths it bounds connect, the wait for
/// the first byte, and the gap between streamed chunks (gh#194). See
/// [`DEFAULT_TIMEOUT_SECS`] for the full dual-semantics note.
pub fn resolve_timeout(config: &RouterConfig) -> std::time::Duration {
    match config.timeout_ms {
        Some(timeout_ms) => std::time::Duration::from_millis(timeout_ms),
        None => std::time::Duration::from_secs(DEFAULT_TIMEOUT_SECS),
    }
}

/// Build a reqwest Client for a router config. Always sets a **total**
/// timeout — the configured `timeout_ms` or the [`DEFAULT_TIMEOUT_SECS`]
/// default (gh#99) — so no adapter path ever runs unbounded. For unary
/// requests this is the whole deadline; streaming paths must use
/// [`build_streaming_client`] instead, where a total deadline would cut a
/// long stream mid-generation with no fallover (gh#194).
pub fn build_client(config: &RouterConfig) -> Result<Client, GatewayError> {
    Client::builder()
        .timeout(resolve_timeout(config))
        .build()
        .map_err(|e| GatewayError::ProviderError {
            adapter: "http".into(),
            message: e.to_string(),
            status: None,
        })
}

/// Build a reqwest Client with the default **total** timeout, for adapters
/// constructed without config (`new()`). Replaces the former `Client::new()`
/// (no timeout) so every construction path is bounded (gh#99). Unary only —
/// see [`default_streaming_client`] for the streaming counterpart.
pub fn default_client() -> Result<Client, GatewayError> {
    Client::builder()
        .timeout(std::time::Duration::from_secs(DEFAULT_TIMEOUT_SECS))
        .build()
        .map_err(|e| GatewayError::ProviderError {
            adapter: "http".into(),
            message: e.to_string(),
            status: None,
        })
}

/// Build a reqwest Client for a **streaming** router request (gh#194).
///
/// Unlike [`build_client`], sets NO total `.timeout(...)`: a total deadline
/// would kill an SSE stream longer than `timeout_ms` mid-generation, after
/// the first byte, where there is no fallover. Instead the
/// [`resolve_timeout`] value is applied as a **connect deadline**
/// (`connect_timeout`). The remaining two legs of the dual semantics are
/// applied by the caller: the `send` is wrapped in
/// `tokio::time::timeout(resolve_timeout(config), …)` (the
/// time-to-first-byte bound) and the returned stream is wrapped in the
/// crate-internal `bounded_stream` (the inter-chunk idle bound).
pub fn build_streaming_client(config: &RouterConfig) -> Result<Client, GatewayError> {
    Client::builder()
        .connect_timeout(resolve_timeout(config))
        .build()
        .map_err(|e| GatewayError::ProviderError {
            adapter: "http".into(),
            message: e.to_string(),
            status: None,
        })
}

/// Build a reqwest Client for a **streaming** request with the default
/// connect deadline, for adapters constructed without config (`new()).
/// The streaming counterpart of [`default_client`] — again no total
/// `.timeout(...)`, for the reason [`build_streaming_client`] documents.
pub fn default_streaming_client() -> Result<Client, GatewayError> {
    Client::builder()
        .connect_timeout(std::time::Duration::from_secs(DEFAULT_TIMEOUT_SECS))
        .build()
        .map_err(|e| GatewayError::ProviderError {
            adapter: "http".into(),
            message: e.to_string(),
            status: None,
        })
}

/// Wrap a chunk stream so every `next()` is bounded by `idle` (gh#194) —
/// the inter-chunk idle leg of the streaming timeout semantics.
///
/// Items the inner stream produces are passed through unchanged. If the
/// inner stream yields nothing for `idle`, the wrapper emits exactly one
/// [`GatewayError::Timeout`] tagged with `adapter`/`model` and then ends:
/// it is fused, so a stalled stream can never resume after the Timeout.
pub(crate) fn bounded_stream(
    stream: crate::openai_compat::ChunkStream,
    idle: std::time::Duration,
    adapter: &str,
    model: &str,
) -> crate::openai_compat::ChunkStream {
    let adapter = adapter.to_string();
    let model = model.to_string();
    let stream = futures::stream::unfold((stream, false), move |(inner, done)| {
        let adapter = adapter.clone();
        let model = model.clone();
        async move {
            if done {
                return None;
            }
            let mut inner = inner;
            match tokio::time::timeout(idle, inner.next()).await {
                Ok(Some(item)) => Some((item, (inner, false))),
                Ok(None) => None,
                Err(_) => Some((
                    Err(GatewayError::Timeout {
                        adapter,
                        model,
                        duration_ms: idle.as_millis() as u64,
                    }),
                    (inner, true),
                )),
            }
        }
    });
    Box::pin(stream)
}

/// Map a `reqwest::Error` to a [`GatewayError`], tagged with the caller's
/// `adapter`/`model`. A timeout becomes [`GatewayError::Timeout`] so fallback
/// triggers (gh#99); every other transport fault stays
/// [`GatewayError::Network`]. `duration_ms` is `0` (unknown): reqwest does
/// not expose the elapsed time on the error. Prefer this over `?` at call
/// sites that know their adapter; the blanket `From<reqwest::Error>` is the
/// safety net elsewhere.
pub fn map_reqwest_error(adapter: &str, model: &str, e: reqwest::Error) -> GatewayError {
    if e.is_timeout() {
        GatewayError::Timeout {
            adapter: adapter.into(),
            model: model.into(),
            duration_ms: 0,
        }
    } else {
        GatewayError::Network(e)
    }
}

/// Resolve the credential an adapter sends as `Authorization: Bearer …`.
///
/// Precedence:
///   1. `config.bearer_token` (gh#36: an already-resolved OAuth access
///      token; setting it also marks the router bearer-kind — see
///      [`GatewayError::TokenExpired`]. The per-request `credentials`
///      override lands here on bearer routers, so a refreshed per-call
///      bearer wins).
///   2. `config.api_key` (literal — the daemon populates this after
///      reading the Keychain; also carries the per-request override on
///      BYOK routers).
///   3. `config.api_key_env` (env var name — original behaviour).
///   4. None.
pub fn resolve_api_key(config: &RouterConfig) -> Option<String> {
    if let Some(bearer) = config.bearer_token.as_ref() {
        return Some(bearer.clone());
    }
    if let Some(literal) = config.api_key.as_ref() {
        return Some(literal.clone());
    }
    config
        .api_key_env
        .as_ref()
        .and_then(|env_var| std::env::var(env_var).ok())
}

/// Whether this router's credential is bearer-kind (gh#36) — i.e. a 401 means
/// refresh-and-call-again, not a terminal lockout.
pub fn is_bearer_router(config: &RouterConfig) -> bool {
    config.bearer_token.is_some()
}

/// [`resolve_api_key`], mapping a missing key to `GatewayError::Authentication`
/// tagged with `adapter`. Shared by every async-job / REST adapter whose only
/// auth failure mode at this point is "no key configured" — they call this
/// before building the submit request so a missing key short-circuits
/// without touching the wire.
pub fn require_api_key(config: &RouterConfig, adapter: &str) -> Result<String, GatewayError> {
    resolve_api_key(config).ok_or_else(|| GatewayError::Authentication {
        adapter: adapter.into(),
        message: "missing API key — set the env var specified in api_key_env".into(),
    })
}

/// The clear error for a capability call that pins no `model` (gh#207).
///
/// Adapters carry no baked-in fallback model — the gateway injects the
/// resolved model from config/chain, so a missing model means a direct
/// adapter caller did not choose one. `InvalidRequest` (not a fallback
/// trigger, never retryable: every adapter rejects it identically, and
/// adding the model is the fix) matches the decision adapters'
/// "a decision call to 'X' needs a model" precedent. Shared here so every
/// adapter reports the same message, naming the capability.
///
/// `capability` is the short noun (`chat` / `embed` / `stt` / `tts` /
/// `image` / `video` / `decision`) since the model ids for different
/// classes are not interchangeable — the wrong-class default was the bug.
pub(crate) fn missing_model_error(adapter: &str, capability: &str) -> GatewayError {
    GatewayError::InvalidRequest {
        message: format!(
            "a {capability} call to '{adapter}' needs a model (set `model` on the request)"
        ),
    }
}

/// `config.url` with a trailing slash trimmed, falling back to `default`
/// when the operator left `url` empty (e.g. the zero-value `RouterConfig`
/// adapters build in `new()`/tests). Shared by every adapter that targets a
/// fixed provider base URL but allows a per-router override.
pub fn base_url_or<'a>(config: &'a RouterConfig, default: &'a str) -> &'a str {
    let url = config.url.trim_end_matches('/');
    if url.is_empty() { default } else { url }
}

/// Target + auth for an [`http_json`] call. Groups the parameters that
/// always travel together (the endpoint a request is aimed at) so the
/// function itself only takes the `client` doing the work and the `body`
/// being sent, rather than five positional arguments.
pub struct JsonEndpoint<'a> {
    pub base_url: &'a str,
    pub path: &'a str,
    pub api_key: Option<&'a str>,
    pub extra_headers: &'a HashMap<String, String>,
}

/// POST JSON to a provider endpoint, return parsed response.
pub async fn http_json<T: serde::de::DeserializeOwned>(
    client: &Client,
    endpoint: JsonEndpoint<'_>,
    body: &impl serde::Serialize,
) -> Result<T, GatewayError> {
    let url = format!(
        "{}{}",
        endpoint.base_url.trim_end_matches('/'),
        endpoint.path
    );
    let mut req = client.post(&url).json(body);

    if let Some(key) = endpoint.api_key {
        req = req.bearer_auth(key);
    }
    for (k, v) in endpoint.extra_headers {
        req = req.header(k.as_str(), v.as_str());
    }

    let response = req.send().await?;
    let status = response.status();

    if !status.is_success() {
        let retry_after_ms = parse_retry_after_ms(
            response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
        );
        let body_text = response.text().await.unwrap_or_default();
        let message = extract_error_message(&body_text).unwrap_or(body_text);

        // Mirror `map_status_error`: 401 → Authentication, 429 → RateLimit
        // (threading Retry-After), and every other code — including 403 —
        // → ProviderError carrying the status, using the extracted message.
        return Err(match status.as_u16() {
            401 => GatewayError::Authentication {
                adapter: "http".into(),
                message,
            },
            429 => GatewayError::RateLimit {
                adapter: "http".into(),
                retry_after_ms,
            },
            code => GatewayError::ProviderError {
                adapter: "http".into(),
                message,
                status: Some(code),
            },
        });
    }

    response
        .json::<T>()
        .await
        .map_err(|e| GatewayError::ProviderError {
            adapter: "http".into(),
            message: format!("failed to parse response: {}", e),
            status: Some(status.as_u16()),
        })
}

/// Map a **non-success** provider HTTP response to a [`GatewayError`], tagged
/// with `adapter`, consuming the response to use its body as the error message.
///
/// Shared form of the status-mapping the adapters' streaming and multipart paths
/// repeat: `401` → [`GatewayError::Authentication`], `429` →
/// [`GatewayError::RateLimit`] (carrying any parsed `Retry-After`), and every
/// other code — **including `403`** — → [`GatewayError::ProviderError`] carrying
/// the status code, so the lockout classifier can disambiguate a 403 quota /
/// credits / forbidden from its body. Uses the raw body as the message (callers
/// wanting the JSON `error.message` extracted use [`http_json`]). Call only
/// after checking `!status.is_success()`.
pub async fn error_from_response(adapter: &str, response: reqwest::Response) -> GatewayError {
    let status = response.status().as_u16();
    let retry_after_ms = parse_retry_after_ms(
        response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
    );
    let body_text = response.text().await.unwrap_or_default();
    map_status_error(adapter, status, body_text, retry_after_ms)
}

/// Parse a `Retry-After` header value (integer seconds) to milliseconds.
/// The HTTP-date form is not supported (returns `None`); callers then fall
/// back to the lockout policy's synthetic backoff.
pub(crate) fn parse_retry_after_ms(header: Option<&str>) -> Option<u64> {
    header?
        .trim()
        .parse::<u64>()
        .ok()
        .map(|secs| secs.saturating_mul(1000))
}

/// Pure mapping of a non-success HTTP status code + response body to a
/// [`GatewayError`]. Split from [`error_from_response`] so the mapping is
/// unit-testable without constructing a live [`reqwest::Response`].
pub(crate) fn map_status_error(
    adapter: &str,
    status: u16,
    body_text: String,
    retry_after_ms: Option<u64>,
) -> GatewayError {
    match status {
        401 => GatewayError::Authentication {
            adapter: adapter.into(),
            message: body_text,
        },
        429 => GatewayError::RateLimit {
            adapter: adapter.into(),
            retry_after_ms,
        },
        // 403 (and every other non-success) preserves the status + body so the
        // lockout classifier can disambiguate quota / credits / forbidden.
        code => GatewayError::ProviderError {
            adapter: adapter.into(),
            message: body_text,
            status: Some(code),
        },
    }
}

/// POST `body` as JSON with bearer auth and parse the response as `R`.
///
/// A non-success status maps to [`GatewayError::ProviderError`] tagged with
/// `adapter`, carrying the raw response body and the HTTP status; a JSON parse
/// failure maps the same way. This is the shared "submit" half of the async-job
/// (video) adapters — see [`get_json_bearer`] for the poll half.
pub async fn post_json_bearer<B, R>(
    client: &Client,
    url: &str,
    api_key: &str,
    adapter: &str,
    body: &B,
) -> Result<R, GatewayError>
where
    B: serde::Serialize,
    R: serde::de::DeserializeOwned,
{
    let resp = client
        .post(url)
        .json(body)
        .bearer_auth(api_key)
        .send()
        .await
        .map_err(|e| map_reqwest_error(adapter, "(unknown)", e))?;
    let status = resp.status();
    if !status.is_success() {
        let body_text = resp.text().await.unwrap_or_default();
        return Err(GatewayError::ProviderError {
            adapter: adapter.into(),
            message: body_text,
            status: Some(status.as_u16()),
        });
    }
    resp.json::<R>()
        .await
        .map_err(|e| GatewayError::ProviderError {
            adapter: adapter.into(),
            message: format!("failed to parse response: {e}"),
            status: Some(status.as_u16()),
        })
}

/// GET with bearer auth and parse the response as `R`.
///
/// A non-success status maps to [`GatewayError::ProviderError`] tagged with
/// `adapter` (raw body as the message, no HTTP status attached — matching the
/// poll-loop convention); a JSON parse failure maps the same way. This is the
/// shared "poll" half of the async-job adapters — see [`post_json_bearer`].
pub async fn get_json_bearer<R>(
    client: &Client,
    url: &str,
    api_key: &str,
    adapter: &str,
) -> Result<R, GatewayError>
where
    R: serde::de::DeserializeOwned,
{
    let resp = client
        .get(url)
        .bearer_auth(api_key)
        .send()
        .await
        .map_err(|e| map_reqwest_error(adapter, "(unknown)", e))?;
    if !resp.status().is_success() {
        let body_text = resp.text().await.unwrap_or_default();
        return Err(GatewayError::ProviderError {
            adapter: adapter.into(),
            message: body_text,
            status: None,
        });
    }
    resp.json::<R>()
        .await
        .map_err(|e| GatewayError::ProviderError {
            adapter: adapter.into(),
            message: format!("failed to parse response: {e}"),
            status: None,
        })
}

/// Extract error message from various provider JSON error formats.
pub(crate) fn extract_error_message(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    // OpenAI/Anthropic: { "error": { "message": "..." } }
    v.get("error")
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
        .map(|s| s.to_string())
        // Fallback: { "error": "string" }
        .or_else(|| {
            v.get("error")
                .and_then(|e| e.as_str())
                .map(|s| s.to_string())
        })
        // FastAPI: { "detail": "..." }
        .or_else(|| {
            v.get("detail")
                .and_then(|d| d.as_str())
                .map(|s| s.to_string())
        })
        // FastAPI validation (e.g. SGLang 422): { "detail": [{ "loc": [..], "msg": "..." }] }
        .or_else(|| {
            let items = v.get("detail")?.as_array()?;
            joined(items.iter().filter_map(|d| {
                let msg = d.get("msg")?.as_str()?;
                let loc: Vec<String> = d
                    .get("loc")
                    .and_then(|l| l.as_array())
                    .map(|l| {
                        l.iter()
                            .map(|p| p.as_str().map_or_else(|| p.to_string(), str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                Some(if loc.is_empty() {
                    msg.to_string()
                } else {
                    format!("{}: {msg}", loc.join("."))
                })
            }))
        })
        // Cloudflare v4 envelope: { "success": false, "errors": [{ "code", "message" }] }
        .or_else(|| {
            let items = v.get("errors")?.as_array()?;
            joined(
                items
                    .iter()
                    .filter_map(|e| e.get("message")?.as_str().map(str::to_string)),
            )
        })
        // OpenAI-legacy flat body (e.g. SGLang 400/500): { "object": "error", "message": "..." }
        .or_else(|| {
            v.get("message")
                .and_then(|m| m.as_str())
                .map(|s| s.to_string())
        })
}

/// `"a; b"` from the messages, or `None` when there are none — so an empty
/// `errors: []` on a success envelope never reads as an error message.
fn joined(messages: impl Iterator<Item = String>) -> Option<String> {
    let all: Vec<String> = messages.collect();
    (!all.is_empty()).then(|| all.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use kernel::types::config::RouterConfig;
    use kernel::types::request::StreamChunk;
    use std::collections::HashMap;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn fixture(api_key: Option<String>, env: Option<String>) -> RouterConfig {
        RouterConfig {
            adapter: None,
            url: "https://x".into(),
            api_key,
            bearer_token: None,
            api_key_env: env,
            enabled: true,
            timeout_ms: None,
            headers: HashMap::new(),
        }
    }

    #[test]
    fn literal_api_key_takes_precedence() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe { std::env::set_var("RESOLVE_TEST_KEY", "from-env") };
        let cfg = fixture(Some("from-literal".into()), Some("RESOLVE_TEST_KEY".into()));
        assert_eq!(resolve_api_key(&cfg).as_deref(), Some("from-literal"));
        unsafe { std::env::remove_var("RESOLVE_TEST_KEY") };
    }

    #[test]
    fn falls_back_to_env_var_when_literal_absent() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe { std::env::set_var("RESOLVE_TEST_FALLBACK", "from-env") };
        let cfg = fixture(None, Some("RESOLVE_TEST_FALLBACK".into()));
        assert_eq!(resolve_api_key(&cfg).as_deref(), Some("from-env"));
        unsafe { std::env::remove_var("RESOLVE_TEST_FALLBACK") };
    }

    #[test]
    fn returns_none_when_neither_source_has_a_key() {
        let _guard = ENV_LOCK.lock().unwrap();
        let cfg = fixture(None, Some("RESOLVE_TEST_MISSING".into()));
        assert_eq!(resolve_api_key(&cfg), None);
    }

    #[test]
    fn extract_error_message_openai_format() {
        let body = r#"{"error":{"message":"rate limit","type":"rate_limit_error"}}"#;
        assert_eq!(extract_error_message(body), Some("rate limit".to_string()),);
    }

    #[test]
    fn extract_error_message_string_format() {
        let body = r#"{"error":"bad request"}"#;
        assert_eq!(extract_error_message(body), Some("bad request".to_string()),);
    }

    /// SP-DEC-2 D4: the System One hosts' error bodies, verbatim from the
    /// verified research (Cloudflare live probe, SGLang + llama.cpp source).
    #[test]
    fn extract_error_message_reads_the_system_one_hosts_error_shapes() {
        // Cloudflare v4 envelope (live 401).
        let cf = r#"{"result":null,"success":false,"errors":[{"code":10000,"message":"Authentication error"}],"messages":[]}"#;
        assert_eq!(
            extract_error_message(cf).as_deref(),
            Some("Authentication error")
        );
        // Several v4 errors are all kept, in order.
        let cf2 = r#"{"result":null,"success":false,"errors":[{"code":5007,"message":"No such model"},{"code":3003,"message":"Incomplete request"}]}"#;
        assert_eq!(
            extract_error_message(cf2).as_deref(),
            Some("No such model; Incomplete request")
        );
        // SGLang 400/500: flat OpenAI-legacy body.
        let sglang = r#"{"object":"error","message":"model names the LoRA adapter 'qwen3:27b'","type":"BadRequestError","param":null,"code":400}"#;
        assert_eq!(
            extract_error_message(sglang).as_deref(),
            Some("model names the LoRA adapter 'qwen3:27b'")
        );
        // SGLang 422: FastAPI validation list.
        let fastapi = r#"{"detail":[{"type":"missing","loc":["body","questions"],"msg":"Field required"},{"type":"value_error","loc":["body","state"],"msg":"state must not be empty"}]}"#;
        assert_eq!(
            extract_error_message(fastapi).as_deref(),
            Some("body.questions: Field required; body.state: state must not be empty")
        );
        // llama.cpp: already the nested shape — unchanged.
        let llama = r#"{"error":{"code":501,"message":"This model is not a decision model","type":"not_supported_error"}}"#;
        assert_eq!(
            extract_error_message(llama).as_deref(),
            Some("This model is not a decision model")
        );
        // A success envelope or an empty errors array carries no message.
        assert_eq!(
            extract_error_message(r#"{"success":true,"errors":[]}"#),
            None
        );
    }

    #[test]
    fn extract_error_message_invalid_json() {
        let body = "not json";
        assert_eq!(extract_error_message(body), None);
    }

    #[test]
    fn map_status_error_maps_401_to_authentication_403_to_provider_error() {
        match map_status_error("acme", 401, "bad key".into(), None) {
            GatewayError::Authentication { adapter, message } => {
                assert_eq!(adapter, "acme");
                assert_eq!(message, "bad key");
            }
            other => panic!("expected Authentication for 401, got {other:?}"),
        }
        match map_status_error("acme", 403, "quota exceeded".into(), None) {
            GatewayError::ProviderError {
                adapter,
                message,
                status,
            } => {
                assert_eq!(adapter, "acme");
                assert_eq!(message, "quota exceeded");
                assert_eq!(status, Some(403));
            }
            other => panic!("expected ProviderError for 403, got {other:?}"),
        }
    }

    #[test]
    fn map_status_error_429_threads_retry_after() {
        match map_status_error("acme", 429, "slow down".into(), Some(1500)) {
            GatewayError::RateLimit {
                adapter,
                retry_after_ms,
            } => {
                assert_eq!(adapter, "acme");
                assert_eq!(retry_after_ms, Some(1500));
            }
            other => panic!("expected RateLimit, got {other:?}"),
        }
    }

    #[test]
    fn parse_retry_after_seconds_and_missing() {
        assert_eq!(parse_retry_after_ms(Some("2")), Some(2000));
        assert_eq!(parse_retry_after_ms(Some("0")), Some(0));
        // HTTP-date form unsupported → None (falls back to policy backoff)
        assert_eq!(parse_retry_after_ms(Some("not-a-number")), None);
        assert_eq!(parse_retry_after_ms(None), None);
        // Large-but-valid integer saturates on the * 1000 rather than
        // panicking (debug overflow-checks) or wrapping (release).
        assert_eq!(
            parse_retry_after_ms(Some("99999999999999999")),
            Some(u64::MAX)
        );
    }

    #[test]
    fn map_status_error_maps_other_codes_to_provider_error() {
        match map_status_error("acme", 500, "boom".into(), None) {
            GatewayError::ProviderError {
                adapter,
                message,
                status,
            } => {
                assert_eq!(adapter, "acme");
                assert_eq!(message, "boom");
                assert_eq!(status, Some(500));
            }
            other => panic!("expected ProviderError, got {other:?}"),
        }
    }

    /// What the bearer helper for `http_method` returns when the provider answers
    /// `response`: `post_json_bearer` for `"POST"`, `get_json_bearer` otherwise.
    async fn bearer_error(
        http_method: &'static str,
        response: wiremock::ResponseTemplate,
    ) -> GatewayError {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method(http_method))
            .and(wiremock::matchers::path("/job"))
            .respond_with(response)
            .mount(&server)
            .await;
        let url = format!("{}/job", server.uri());
        let client = default_client().unwrap();
        let outcome: Result<serde_json::Value, GatewayError> = if http_method == "POST" {
            post_json_bearer(&client, &url, "test-key", "acme", &serde_json::json!({})).await
        } else {
            get_json_bearer(&client, &url, "test-key", "acme").await
        };
        outcome.expect_err("the helper turns this response into an error")
    }

    fn refusal(status: u16) -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(status).set_body_string("refused")
    }

    /// gh#240 S0: the submit helper of the async-job adapters maps a refusal like
    /// `map_status_error`, so `classify` sees a 401 and a 429 for what they are.
    #[tokio::test]
    async fn post_json_bearer_maps_401_and_429_to_their_variants() {
        let unauthorized = bearer_error("POST", refusal(401)).await;
        assert!(
            matches!(
                &unauthorized,
                GatewayError::Authentication { adapter, message }
                    if adapter == "acme" && message == "refused"
            ),
            "expected Authentication for a 401, got {unauthorized:?}"
        );

        let limited = bearer_error("POST", refusal(429).insert_header("retry-after", "3")).await;
        assert!(
            matches!(
                &limited,
                GatewayError::RateLimit { adapter, retry_after_ms: Some(3000) }
                    if adapter == "acme"
            ),
            "expected RateLimit carrying the Retry-After for a 429, got {limited:?}"
        );

        let forbidden = bearer_error("POST", refusal(403)).await;
        assert!(
            matches!(
                &forbidden,
                GatewayError::ProviderError { adapter, message, status: Some(403) }
                    if adapter == "acme" && message == "refused"
            ),
            "expected ProviderError carrying the status for a 403, got {forbidden:?}"
        );
    }

    /// gh#240 S0: the poll helper used to drop the HTTP status, so no poll refusal could be
    /// classified. It maps like the submit helper; only a body that cannot be parsed, which
    /// is not an HTTP failure, still carries no status.
    #[tokio::test]
    async fn get_json_bearer_carries_the_status() {
        for status in [400, 402, 403, 500] {
            let err = bearer_error("GET", refusal(status)).await;
            assert!(
                matches!(
                    &err,
                    GatewayError::ProviderError { adapter, message, status: carried }
                        if adapter == "acme" && message == "refused" && *carried == Some(status)
                ),
                "expected ProviderError carrying {status}, got {err:?}"
            );
        }

        let unauthorized = bearer_error("GET", refusal(401)).await;
        assert!(
            matches!(
                &unauthorized,
                GatewayError::Authentication { adapter, message }
                    if adapter == "acme" && message == "refused"
            ),
            "expected Authentication for a 401, got {unauthorized:?}"
        );

        let limited = bearer_error("GET", refusal(429).insert_header("retry-after", "3")).await;
        assert!(
            matches!(
                &limited,
                GatewayError::RateLimit { adapter, retry_after_ms: Some(3000) }
                    if adapter == "acme"
            ),
            "expected RateLimit carrying the Retry-After for a 429, got {limited:?}"
        );

        let unparseable = bearer_error(
            "GET",
            wiremock::ResponseTemplate::new(200).set_body_string("not json"),
        )
        .await;
        assert!(
            matches!(
                &unparseable,
                GatewayError::ProviderError { status: None, .. }
            ),
            "a body that cannot be parsed carries no status, got {unparseable:?}"
        );
    }

    fn chunk(text: &str) -> StreamChunk {
        StreamChunk {
            content: text.to_string(),
            finish_reason: None,
            usage: None,
            tool_calls: Vec::new(),
        }
    }

    /// gh#194: a stream that keeps producing chunks outlives any total
    /// timeout — the wrapper only bounds the gap between chunks.
    #[tokio::test]
    async fn bounded_stream_passes_through_a_long_stream() {
        let inner: crate::openai_compat::ChunkStream =
            Box::pin(futures::stream::unfold(0u32, |i| async move {
                if i >= 5 {
                    return None;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                Some((Ok(chunk(&format!("c{i}"))), i + 1))
            }));
        let mut stream = bounded_stream(
            inner,
            std::time::Duration::from_millis(100),
            "acme",
            "model-x",
        );
        let mut collected = String::new();
        while let Some(item) = stream.next().await {
            collected.push_str(&item.expect("inner chunk").content);
        }
        assert_eq!(collected, "c0c1c2c3c4");
    }

    /// gh#194: a stream that stalls longer than the idle bound yields
    /// exactly one Timeout (tagged, with the idle duration) and then ends.
    #[tokio::test]
    async fn bounded_stream_yields_one_timeout_then_ends_on_stall() {
        let inner: crate::openai_compat::ChunkStream = Box::pin(
            futures::stream::once(async { Ok(chunk("Hello")) }).chain(futures::stream::pending()),
        );
        let start = std::time::Instant::now();
        let mut stream = bounded_stream(
            inner,
            std::time::Duration::from_millis(50),
            "acme",
            "model-x",
        );

        let first = stream
            .next()
            .await
            .expect("first chunk")
            .expect("first chunk is Ok");
        assert_eq!(first.content, "Hello");

        match stream.next().await.expect("an item after the stall") {
            Err(GatewayError::Timeout {
                adapter,
                model,
                duration_ms,
            }) => {
                assert_eq!(adapter, "acme");
                assert_eq!(model, "model-x");
                assert_eq!(duration_ms, 50);
            }
            other => panic!("expected GatewayError::Timeout after the stall, got {other:?}"),
        }
        assert!(
            stream.next().await.is_none(),
            "the wrapper must be fused after the Timeout"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "idle timeout must fire promptly"
        );
    }

    /// gh#194: errors the inner stream itself produces pass through
    /// unchanged — the idle bound only fires on silence.
    #[tokio::test]
    async fn bounded_stream_forwards_inner_errors_unchanged() {
        let inner: crate::openai_compat::ChunkStream = Box::pin(futures::stream::iter(vec![
            Err::<StreamChunk, GatewayError>(GatewayError::ProviderError {
                adapter: "acme".into(),
                message: "boom".into(),
                status: Some(500),
            }),
        ]));
        let mut stream =
            bounded_stream(inner, std::time::Duration::from_secs(5), "acme", "model-x");
        match stream.next().await.expect("the inner error") {
            Err(GatewayError::ProviderError {
                adapter,
                message,
                status,
            }) => {
                assert_eq!(adapter, "acme");
                assert_eq!(message, "boom");
                assert_eq!(status, Some(500));
            }
            other => panic!("expected the inner ProviderError, got {other:?}"),
        }
        assert!(stream.next().await.is_none());
    }
}
