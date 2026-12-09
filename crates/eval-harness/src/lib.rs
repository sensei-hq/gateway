//! Agent evaluation harness (gh#110): run `AgentExample`s through a policy
//! and report per-attempt USD / latency / tokens (the delta-library
//! replacement for sherlock's evaluation module).
//!
//! An [`AgentExample`] carries its `dict` (tasks), `task_prompt`,
//! `system_prompt`, `kind`, `via`, and `model` — matching the sherlock search
//! index terms one-for-one so a future ingestion maps keys exhaustively.
//! The [`run`] function maps each example through a caller policy closure
//! (example + attempt index → [`MockOutcome`]), times it with the injected
//! clock, and folds every attempt into an [`Attempt`] with aggregates in
//! [`ExampleReport`] / [`RunReport`].
//!
//! Determinism: the harness itself uses no clock rate limits or RNG —
//! `now_ns` is injected per attempt by the caller (a fake clock in tests),
//! so a recorded run replays identically.

use std::collections::HashMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// One evaluation case. Field set mirrors sherlock's `AgentExample` index
/// terms; `dict` holds the task payload the runner scores against.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentExample {
    /// Case id.
    pub example_id: String,
    /// Task payload (`dict` in sherlock terms).
    pub dict: serde_json::Value,
    /// The task prompt sent to the model.
    pub task_prompt: String,
    /// System prompt (may be empty).
    pub system_prompt: String,
    /// Task kind (e.g. `"chat"`, `"embed"`).
    pub kind: String,
    /// Routing tag the runner would dispatch over (e.g. `"chat_chain"`).
    pub via: String,
    /// Model the example was recorded against.
    pub model: String,
}

/// One policy attempt against an example.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attempt {
    pub example_id: String,
    pub model: String,
    pub latency: Duration,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub cost_usd: f64,
    pub ok: bool,
    pub error: Option<String>,
}

impl Attempt {
    pub fn tokens(&self) -> u32 {
        self.input_tokens + self.output_tokens
    }
}

/// Per-example aggregate across its attempts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExampleReport {
    pub example_id: String,
    pub attempts: Vec<Attempt>,
    pub mean_latency: Duration,
    pub mean_cost_usd: f64,
    pub mean_tokens: u32,
}

/// Full run aggregate: per-example reports + grand totals.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReport {
    pub examples: Vec<ExampleReport>,
    pub total_attempts: usize,
    pub failures: usize,
    pub mean_latency: Duration,
    pub mean_cost_usd: f64,
    pub mean_tokens: u32,
}

/// A policy under test: maps an example to a reply. Mock policies are
/// closures; live policies call the gateway (same shape, no harness change).
#[derive(Debug, Clone, Copy)]
pub struct MockOutcome {
    pub output: &'static str,
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub cost_usd: f64,
}

/// Run every example's attempts through `policy` and fold the report.
/// `now_ns` supplies attempt timestamps (injected for determinism in tests);
/// `latency` comes from the clock delta around the policy call.
pub fn run<F>(
    examples: &[AgentExample],
    attempts_per_example: usize,
    now_ns: impl Fn() -> u128,
    policy: F,
) -> RunReport
where
    F: Fn(&AgentExample, usize) -> MockOutcome,
{
    let mut reports = Vec::new();
    let mut all_latency_ns = 0u128;
    let mut all_cost = 0.0f64;
    let mut all_tokens = 0u32;
    let mut total = 0usize;
    let mut failures = 0usize;

    for example in examples {
        let mut attempts = Vec::new();
        let mut ex_latency_ns = 0u128;
        let mut ex_cost = 0.0f64;
        let mut ex_tokens = 0u32;
        for a in 0..attempts_per_example {
            let start = now_ns();
            let outcome = policy(example, a);
            let end = now_ns();
            let latency_ns = end.saturating_sub(start);
            // A mock never fails; the shape still records `ok`.
            let ok = !outcome.output.is_empty();
            if !ok {
                failures += 1;
            }
            let attempt = Attempt {
                example_id: example.example_id.clone(),
                model: example.model.clone(),
                latency: Duration::from_nanos(latency_ns.min(u64::MAX as u128) as u64),
                input_tokens: outcome.input_tokens,
                output_tokens: outcome.output_tokens,
                cost_usd: outcome.cost_usd,
                ok,
                error: if ok {
                    None
                } else {
                    Some("empty output".into())
                },
            };
            all_tokens += attempt.tokens();
            ex_tokens += attempt.tokens();
            all_cost += attempt.cost_usd;
            ex_cost += attempt.cost_usd;
            all_latency_ns += latency_ns;
            ex_latency_ns += latency_ns;
            attempts.push(attempt);
            total += 1;
        }
        let n = attempts.len().max(1) as f64;
        reports.push(ExampleReport {
            example_id: example.example_id.clone(),
            mean_latency: Duration::from_nanos(
                (ex_latency_ns / attempts.len().max(1) as u128) as u64,
            ),
            mean_cost_usd: ex_cost / n,
            mean_tokens: (ex_tokens as f64 / n) as u32,
            attempts,
        });
    }
    let n = total.max(1) as f64;
    RunReport {
        examples: reports,
        total_attempts: total,
        failures,
        mean_latency: Duration::from_nanos((all_latency_ns / total.max(1) as u128) as u64),
        mean_cost_usd: all_cost / n,
        mean_tokens: (all_tokens as f64 / n) as u32,
    }
}

/// Group examples by the sherlock index terms for a lossless mapping.
/// Returns the distinct `kind` / `via` / `model` values in first-seen order.
pub fn index_terms(examples: &[AgentExample]) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for ex in examples {
        for (key, value) in [("kind", &ex.kind), ("via", &ex.via), ("model", &ex.model)] {
            let entry = map.entry(key.to_string()).or_default();
            if !entry.contains(value) {
                entry.push(value.clone());
            }
        }
    }
    map
}
