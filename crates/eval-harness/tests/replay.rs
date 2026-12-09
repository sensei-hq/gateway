//! gh#110: deterministic replay over a fixed example set — same input, same
//! report (injected clock, mock policy, no RNG, no network).

use eval_harness::{AgentExample, index_terms, run};
use std::cell::Cell;

fn examples() -> Vec<AgentExample> {
    vec![
        AgentExample {
            example_id: "chat-1".into(),
            dict: serde_json::json!({"task": "greet"}),
            task_prompt: "say hi".into(),
            system_prompt: "be brief".into(),
            kind: "chat".into(),
            via: "chat_chain".into(),
            model: "noop".into(),
        },
        AgentExample {
            example_id: "chat-2".into(),
            dict: serde_json::json!({"task": "count"}),
            task_prompt: "count to 3".into(),
            system_prompt: "be brief".into(),
            kind: "chat".into(),
            via: "chat_chain".into(),
            model: "noop".into(),
        },
    ]
}

#[test]
fn replay_is_deterministic_with_injected_clock() {
    let clock = Cell::new(0u128);
    let now = || {
        let v = clock.get();
        clock.set(v + 1_000);
        v
    };
    let policy = |_ex: &AgentExample, _a: usize| eval_harness::MockOutcome {
        output: "ok",
        input_tokens: 10,
        output_tokens: 5,
        cost_usd: 0.001,
    };
    let first = run(&examples(), 3, now, policy);
    assert_eq!(first.total_attempts, 6);
    assert_eq!(first.failures, 0);
    let clock2 = Cell::new(0u128);
    let now2 = || {
        let v = clock2.get();
        clock2.set(v + 1_000);
        v
    };
    let second = run(&examples(), 3, now2, policy);
    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap(),
        "identical input must produce an identical report"
    );
}

#[test]
fn index_terms_cover_all_index_fields() {
    let terms = index_terms(&examples());
    assert_eq!(terms["kind"], vec!["chat".to_string()]);
    assert_eq!(terms["via"], vec!["chat_chain".to_string()]);
    assert_eq!(terms["model"], vec!["noop".to_string()]);
}
