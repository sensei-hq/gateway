//! gh#239 S0: live structured-output dialect probes.
//!
//! Each probe sends one reference verdict schema through the real adapter
//! (or, for Gemini `responseJsonSchema`, a raw request — the adapter has
//! no knob for that field yet) and asserts the provider accepts it and
//! the reply parses with the required keys present. No model is
//! hardcoded: every probe reads its key and model id from the
//! environment and skips silently when either is absent.
//!
//! | Probe | Key env | Model env |
//! |---|---|
//! | OpenAI (strict) | `OPENAI_API_KEY` | `GH239_OPENAI_MODEL` |
//! | Anthropic (`output_config.format`, needs gh#239 S8) | `ANTHROPIC_API_KEY` | `GH239_ANTHROPIC_MODEL` |
//! | Gemini (`responseSchema`) | `GEMINI_API_KEY` | `GH239_GEMINI_MODEL` |
//! | Gemini (`responseJsonSchema`, raw) | `GEMINI_API_KEY` | `GH239_GEMINI_MODEL` |
//! | Gemini `JsonObject` + array-inviting prompt | `GEMINI_API_KEY` | `GH239_GEMINI_MODEL` |
//!
//! Run one row at a time, e.g.:
//! `OPENAI_API_KEY=… GH239_OPENAI_MODEL=gpt-4o-mini cargo test -p sensei-cloud-providers --test structured_output_live -- --ignored openai`
//!
//! Results go into the provider table in
//! `docs/features/inference/structured-output.md`.

use std::collections::HashMap;

use kernel::adapters::capability::ChatModel;
use kernel::types::config::RouterConfig;
use kernel::types::io::ChatRequest;
use kernel::types::request::{Message, MessageRole, ResponseFormat};

use cloud_providers::anthropic::AnthropicAdapter;
use cloud_providers::gemini::GeminiAdapter;
use cloud_providers::openai::OpenAIAdapter;

/// The reference verdict schema every probe sends (gh#239 S0).
fn reference_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["verdict", "confidence", "reasons", "note"],
        "properties": {
            "verdict": {"type": "string", "enum": ["pass", "fail", "inconclusive"]},
            "confidence": {"type": "number"},
            "reasons": {"type": "array", "items": {
                "type": "object",
                "additionalProperties": false,
                "required": ["code", "detail"],
                "properties": {
                    "code": {"type": "string"},
                    "detail": {"type": "string"}
                }
            }},
            "note": {"type": ["string", "null"]}
        }
    })
}

fn env_pair(key_var: &str, model_var: &str) -> Option<(String, String)> {
    let key = std::env::var(key_var).ok().filter(|v| !v.is_empty())?;
    let model = std::env::var(model_var).ok().filter(|v| !v.is_empty())?;
    Some((key, model))
}

fn router(url: &str, key: String) -> RouterConfig {
    RouterConfig {
        adapter: None,
        plane: Default::default(),
        url: url.to_string(),
        api_key_env: None,
        api_key: Some(key),
        bearer_token: None,
        enabled: true,
        timeout_ms: Some(60_000),
        headers: HashMap::new(),
    }
}

fn verdict_req(model: &str, strict: bool) -> ChatRequest {
    ChatRequest {
        model: Some(model.to_string()),
        messages: vec![Message::text(
            MessageRole::User,
            "Score the claim 'the sky is blue'. Reply with the verdict JSON only.",
        )],
        system: None,
        max_tokens: Some(512),
        temperature: Some(0.0),
        tools: Vec::new(),
        response_format: Some(ResponseFormat::JsonSchema {
            name: "verdict".to_string(),
            schema: reference_schema(),
            strict,
        }),
        tool_choice: None,
        top_p: None,
        stop: Vec::new(),
        seed: None,
        cacheable: false,
        thinking: None,
    }
}

/// Hand check: parses as JSON, is an object, and carries the required
/// keys with the wired types. Returns the parsed document.
fn check_verdict(content: &str) -> serde_json::Value {
    let doc: serde_json::Value = serde_json::from_str(content).expect("reply must parse as JSON");
    let obj = doc.as_object().expect("reply must be a JSON object");
    for key in ["verdict", "confidence", "reasons", "note"] {
        assert!(
            obj.contains_key(key),
            "reply missing required key {key}: {doc}"
        );
    }
    assert!(
        obj["verdict"].is_string(),
        "verdict must be a string: {doc}"
    );
    assert!(
        obj["confidence"].is_number(),
        "confidence must be a number: {doc}"
    );
    assert!(obj["reasons"].is_array(), "reasons must be an array: {doc}");
    doc
}

#[tokio::test]
#[ignore = "live probe: needs OPENAI_API_KEY + GH239_OPENAI_MODEL"]
async fn openai_strict_accepts_the_reference_schema() {
    let Some((key, model)) = env_pair("OPENAI_API_KEY", "GH239_OPENAI_MODEL") else {
        return;
    };
    let adapter = OpenAIAdapter::new().unwrap();
    let resp = adapter
        .chat(
            &router("https://api.openai.com/v1", key),
            &verdict_req(&model, true),
        )
        .await
        .expect("OpenAI must accept the strict reference schema");
    check_verdict(resp.content.as_deref().expect("content present"));
}

#[tokio::test]
#[ignore = "live probe: needs ANTHROPIC_API_KEY + GH239_ANTHROPIC_MODEL (and gh#239 S8)"]
async fn anthropic_output_config_accepts_the_reference_schema() {
    let Some((key, model)) = env_pair("ANTHROPIC_API_KEY", "GH239_ANTHROPIC_MODEL") else {
        return;
    };
    let adapter = AnthropicAdapter::new().unwrap();
    let resp = adapter
        .chat(
            &router("https://api.anthropic.com", key),
            &verdict_req(&model, false),
        )
        .await
        .expect("Anthropic must accept output_config.format with the reference schema");
    check_verdict(resp.content.as_deref().expect("content present"));
}

#[tokio::test]
#[ignore = "live probe: needs GEMINI_API_KEY + GH239_GEMINI_MODEL"]
async fn gemini_response_schema_accepts_the_reference_schema() {
    let Some((key, model)) = env_pair("GEMINI_API_KEY", "GH239_GEMINI_MODEL") else {
        return;
    };
    let adapter = GeminiAdapter::new().unwrap();
    let resp = adapter
        .chat(
            &router("https://generativelanguage.googleapis.com/v1beta", key),
            &verdict_req(&model, false),
        )
        .await
        .expect("Gemini must accept responseSchema with the reference schema");
    check_verdict(resp.content.as_deref().expect("content present"));
}

#[tokio::test]
#[ignore = "live probe: needs GEMINI_API_KEY + GH239_GEMINI_MODEL"]
async fn gemini_response_json_schema_accepts_the_reference_schema() {
    let Some((key, model)) = env_pair("GEMINI_API_KEY", "GH239_GEMINI_MODEL") else {
        return;
    };
    // Raw request: the adapter sends `responseSchema` today, so the
    // `responseJsonSchema` dialect can only be probed off-adapter.
    let url =
        format!("https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent");
    let body = serde_json::json!({
        "contents": [{"parts": [{"text": "Score the claim 'the sky is blue'. Reply with the verdict JSON only."}]}],
        "generationConfig": {
            "responseMimeType": "application/json",
            "responseJsonSchema": reference_schema()
        }
    });
    let resp = reqwest::Client::new()
        .post(&url)
        .header("x-goog-api-key", &key)
        .json(&body)
        .send()
        .await
        .expect("Gemini request must be sent");
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    assert!(
        status.is_success(),
        "Gemini must accept responseJsonSchema (status {status}): {text}"
    );
    let doc: serde_json::Value =
        serde_json::from_str(&text).expect("Gemini reply must parse as JSON");
    let content = doc["candidates"][0]["content"]["parts"][0]["text"]
        .as_str()
        .expect("candidate text present");
    check_verdict(content);
}

#[tokio::test]
#[ignore = "live probe: needs GEMINI_API_KEY + GH239_GEMINI_MODEL"]
async fn gemini_json_object_reply_parses_when_the_prompt_invites_an_array() {
    let Some((key, model)) = env_pair("GEMINI_API_KEY", "GH239_GEMINI_MODEL") else {
        return;
    };
    let adapter = GeminiAdapter::new().unwrap();
    let mut req = verdict_req(&model, false);
    req.response_format = Some(ResponseFormat::JsonObject);
    req.messages = vec![Message::text(
        MessageRole::User,
        "Reply with a JSON array of three short strings about the sea.",
    )];
    let resp = adapter
        .chat(
            &router("https://generativelanguage.googleapis.com/v1beta", key),
            &req,
        )
        .await
        .expect("Gemini JsonObject request must be accepted");
    let content = resp.content.as_deref().expect("content present");
    // Recorded either way: gh#239 S9 pins whatever this returns. A JSON
    // array here is the known mime-type-only behaviour.
    let doc: serde_json::Value =
        serde_json::from_str(content).expect("JsonObject reply must parse as JSON");
    assert!(
        doc.is_object() || doc.is_array(),
        "JsonObject reply must be JSON (object expected by gh#239, array is the recorded dialect): {doc}"
    );
}
