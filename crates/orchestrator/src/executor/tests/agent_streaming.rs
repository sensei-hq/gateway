//! #205 (sensei-hq/gateway): opt-in streaming agent turns.
//!
//! A run with streaming on journals EXACTLY what a unary run over the same
//! script journals — the streamed chunks are observation only, never the
//! journaled source of truth — while the hooks see every chunk and every
//! model attempt LIVE. Default off: a streaming-less executor changes nothing.

use super::*;
use crate::test_support::{fallover_gateway, final_response, scripted_gateway, tool_call_response};
use orchestrator_core::ModelAttempt;

/// `(turn, sequence, adapter, model, succeeded, fallback_triggered)` per
/// `on_agent_model_attempt`; `(turn, delta)` per `on_agent_stream_chunk`.
type AttemptLog = (usize, u8, String, String, bool, bool);

struct StreamSpy {
    chunks: Arc<std::sync::Mutex<Vec<(usize, String)>>>,
    attempts: Arc<std::sync::Mutex<Vec<AttemptLog>>>,
}

impl StreamSpy {
    fn new() -> Self {
        Self {
            chunks: Arc::new(std::sync::Mutex::new(Vec::new())),
            attempts: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    fn chunks(&self) -> Vec<(usize, String)> {
        self.chunks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn attempts(&self) -> Vec<AttemptLog> {
        self.attempts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[async_trait::async_trait]
impl OrchestratorHooks for StreamSpy {
    async fn on_agent_stream_chunk(&self, _r: RunId, _n: &NodeId, turn: usize, delta: &str) {
        self.chunks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((turn, delta.to_string()));
    }

    async fn on_agent_model_attempt(&self, _r: RunId, _n: &NodeId, turn: usize, a: &ModelAttempt) {
        self.attempts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((
                turn,
                a.sequence,
                a.adapter.clone(),
                a.model.clone(),
                a.succeeded,
                a.fallback_triggered,
            ));
    }
}

struct AgentTurnRun {
    journal: String,
    text: String,
    chunks: Vec<(usize, String)>,
    attempts: Vec<AttemptLog>,
}

/// One two-turn agent run (a `calc` tool call, then the final answer) over a
/// fresh scripted gateway, with streaming on or off. The journal debug render
/// is the byte-identity surface the headline test compares.
async fn run_scripted_turn(streaming: bool) -> AgentTurnRun {
    let (gateway, _calls) = scripted_gateway(vec![
        tool_call_response("t1", "calc", "{\"op\":\"add\",\"a\":2,\"b\":3}"),
        final_response("the answer is 5"),
    ])
    .await;
    let journal = InMemoryJournal::new();
    let spy = Arc::new(StreamSpy::new());
    let mut exec = Executor::new(Arc::new(gateway), Arc::new(journal.clone()), "v1")
        .with_registry(tool_agent_registry())
        .with_tools(calc_tools())
        .with_hooks(spy.clone());
    if streaming {
        exec = exec.with_agent_streaming(true);
    }
    let n1 = NodeId("n1".into());
    let graph = Graph {
        nodes: vec![agent_node("n1", "a", "add 2 and 3")],
    };
    let run = RunId(uuid::Uuid::new_v4());
    let outcome = exec.run(run, &graph).await.expect("run");
    assert!(outcome.failed.is_none(), "{:?}", outcome.failed);
    let events = journal.load(run).await.expect("load");
    AgentTurnRun {
        journal: format!("{events:?}"),
        text: outcome.outputs[&n1]["text"].as_str().unwrap().to_string(),
        chunks: spy.chunks(),
        attempts: spy.attempts(),
    }
}

/// Headline (#205 DONE WHEN 2): streaming is OBSERVABLE ONLY. Stream on and
/// the journaled turn is byte-identical to stream off, while the hooks carry
/// the chunks live and the attempts for both turns.
#[tokio::test]
async fn streamed_agent_turn_journals_identically_to_unary_and_surfaces_chunks_and_attempts() {
    let unary = run_scripted_turn(false).await;
    let streamed = run_scripted_turn(true).await;

    assert_eq!(
        streamed.journal, unary.journal,
        "streamed journal must equal the unary journal byte for byte:\nstreamed: {}\nunary: {}",
        streamed.journal, unary.journal
    );
    assert_eq!(streamed.text, "the answer is 5");
    assert_eq!(unary.text, "the answer is 5");

    assert!(
        unary.chunks.is_empty(),
        "no streaming, no chunks: {:?}",
        unary.chunks
    );
    assert!(
        streamed.chunks.len() >= 2,
        "a streamed turn splits into chunks: {:?}",
        streamed.chunks
    );
    let concatenated: String = streamed.chunks.iter().map(|(_, d)| d.clone()).collect();
    assert_eq!(
        concatenated, "the answer is 5",
        "chunks concatenate to the journaled text, live"
    );
    assert!(
        streamed.chunks.iter().all(|(t, _)| *t == 1),
        "only the final (text) turn carries token chunks; the tool-call turn carries none: {:?}",
        streamed.chunks
    );

    assert_eq!(
        unary.attempts.len(),
        2,
        "one attempt per turn: {:?}",
        unary.attempts
    );
    assert_eq!(
        streamed.attempts.len(),
        2,
        "one attempt per turn: {:?}",
        streamed.attempts
    );
    for (tag, attempts) in [("unary", &unary.attempts), ("streamed", &streamed.attempts)] {
        assert!(
            attempts.iter().all(|(_, _, _, m, ok, _)| m == "m" && *ok),
            "{tag} attempts all succeed on m: {attempts:?}"
        );
    }
}

/// Fallover (DONE WHEN 1): `fable` rate-limits, `opus` serves. Both dispatch
/// shapes journal the same turn and report BOTH attempts.
struct FalloverRun {
    journal: String,
    text: String,
    chunks: Vec<(usize, String)>,
    attempts: Vec<AttemptLog>,
}

async fn run_fallover_turn(streaming: bool) -> FalloverRun {
    let (gateway, calls) = fallover_gateway().await;
    let journal = InMemoryJournal::new();
    let spy = Arc::new(StreamSpy::new());
    let registry = Arc::new(Registry::default().with_agent(agent_def("c")));
    let mut exec = Executor::new(Arc::new(gateway), Arc::new(journal.clone()), "v1")
        .with_registry(registry)
        .with_hooks(spy.clone());
    if streaming {
        exec = exec.with_agent_streaming(true);
    }
    let n1 = NodeId("n1".into());
    let graph = Graph {
        nodes: vec![agent_node("n1", "a", "hello")],
    };
    let run = RunId(uuid::Uuid::new_v4());
    let outcome = exec.run(run, &graph).await.expect("run");
    assert!(outcome.failed.is_none(), "{:?}", outcome.failed);
    assert_eq!(
        calls.lock().unwrap_or_else(|e| e.into_inner()).len(),
        2,
        "both candidates attempted"
    );
    let events = journal.load(run).await.expect("load");
    FalloverRun {
        journal: format!("{events:?}"),
        text: outcome.outputs[&n1]["text"].as_str().unwrap().to_string(),
        chunks: spy.chunks(),
        attempts: spy.attempts(),
    }
}

#[tokio::test]
async fn streamed_fallover_reports_both_attempts_and_journals_identically() {
    let unary = run_fallover_turn(false).await;
    let streamed = run_fallover_turn(true).await;

    assert_eq!(
        streamed.journal, unary.journal,
        "fallover journal identical across shapes"
    );
    assert_eq!(streamed.text, "from opus");
    assert_eq!(unary.text, "from opus");

    for (tag, run) in [("unary", &unary), ("streamed", &streamed)] {
        assert_eq!(
            run.attempts.len(),
            2,
            "{tag} reports both attempts: {:?}",
            run.attempts
        );
        let (t0, s0, a0, m0, ok0, f0) = &run.attempts[0];
        let (t1, s1, a1, m1, ok1, f1) = &run.attempts[1];
        assert_eq!(
            (*t0, *s0, &a0[..], &m0[..], *ok0, *f0),
            (0, 1, "r", "fable", false, true),
            "{tag} fable attempt: {:?}",
            run.attempts
        );
        assert_eq!(
            (*t1, *s1, &a1[..], &m1[..], *ok1, *f1),
            (0, 2, "r", "opus", true, false),
            "{tag} opus attempt: {:?}",
            run.attempts
        );
    }

    assert!(unary.chunks.is_empty());
    let concatenated: String = streamed.chunks.iter().map(|(_, d)| d.clone()).collect();
    assert_eq!(concatenated, "from opus");
}

/// Observability-only replay contract (DONE WHEN 2): a memoized replay fires
/// no chunk or attempt hooks — the second drive reads the answer back
/// without touching the gateway.
#[tokio::test]
async fn streamed_turn_does_not_refire_chunk_or_attempt_hooks_on_replay() {
    let (gateway, calls) = scripted_gateway(vec![final_response("the answer is 5")]).await;
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let n1 = NodeId("n1".into());
    let graph = Graph {
        nodes: vec![agent_node("n1", "a", "add 2 and 3")],
    };
    let gw = Arc::new(gateway);
    let spy = Arc::new(StreamSpy::new());
    let exec = Executor::new(gw.clone(), Arc::new(journal.clone()), "v1")
        .with_registry(tool_agent_registry())
        .with_tools(calc_tools())
        .with_hooks(spy.clone())
        .with_agent_streaming(true);
    let outcome = exec.run(run, &graph).await.expect("run");
    assert_eq!(outcome.outputs[&n1]["text"], "the answer is 5");
    assert!(!spy.chunks().is_empty());
    assert_eq!(calls.lock().unwrap_or_else(|e| e.into_inner()).len(), 1);

    let spy2 = Arc::new(StreamSpy::new());
    let exec2 = Executor::new(gw.clone(), Arc::new(journal.clone()), "v1")
        .with_registry(tool_agent_registry())
        .with_tools(calc_tools())
        .with_hooks(spy2.clone())
        .with_agent_streaming(true);
    let outcome2 = exec2.start(run, &graph).await.expect("resume");
    assert_eq!(outcome2.outputs[&n1]["text"], "the answer is 5");
    assert!(
        spy2.chunks().is_empty(),
        "a memoized replay streams nothing"
    );
    assert!(
        spy2.attempts().is_empty(),
        "a memoized replay attempts nothing"
    );
    assert_eq!(
        calls.lock().unwrap_or_else(|e| e.into_inner()).len(),
        1,
        "the resume never re-dispatches"
    );
}

/// The streamed dispatch's gate/clamp prelude duplicates the unary chokepoint
/// (stack parity — see `dispatch_metered_stream`); this pins the verdict to
/// the unary one so the copies cannot drift: an already-spent cap pauses the
/// run BEFORE dispatch on both shapes, journals identically, and spends
/// nothing (no hook, no adapter call).
#[tokio::test]
async fn streamed_budget_gate_refuses_with_the_unary_verdict_before_dispatch() {
    async fn run_exhausted(streaming: bool) -> (String, Option<String>, usize, usize, usize) {
        let (gateway, calls) = scripted_gateway(vec![final_response("the answer is 5")]).await;
        let journal = InMemoryJournal::new();
        let run = RunId(uuid::Uuid::new_v4());
        let graph = Graph {
            nodes: vec![agent_node("n1", "a", "hi")],
        };
        let ih = input_hash("c", &serde_json::json!("hi")).unwrap();
        journal
            .append(run, run_started_with_budget(100))
            .await
            .unwrap();
        journal
            .append(run, spent_effect("n0", effect_id("n0", 0, 0), ih, 120))
            .await
            .unwrap();
        let spy = Arc::new(StreamSpy::new());
        let mut exec = Executor::new(Arc::new(gateway), Arc::new(journal.clone()), "v1")
            .with_registry(tool_agent_registry())
            .with_tools(calc_tools())
            .with_hooks(spy.clone());
        if streaming {
            exec = exec.with_agent_streaming(true);
        }
        let out = exec.start(run, &graph).await.expect("drives");
        let reason = out.paused.as_ref().map(|p| p.reason.clone());
        let calls_len = calls.lock().unwrap_or_else(|e| e.into_inner()).len();
        let journal_debug = format!("{:?}", journal.load(run).await.expect("load"));
        (
            journal_debug,
            reason,
            calls_len,
            spy.chunks().len(),
            spy.attempts().len(),
        )
    }

    let unary = run_exhausted(false).await;
    let streamed = run_exhausted(true).await;

    assert_eq!(
        streamed.0, unary.0,
        "exhausted-cap journals identical across shapes"
    );
    let reason = streamed.1.clone().unwrap();
    assert!(
        reason.starts_with("budget: "),
        "the refusal is the budget Spent verdict: {reason}"
    );
    assert_eq!(streamed.1, unary.1, "same pause reason");
    assert_eq!(streamed.2, 0, "no dispatch happened (streamed)");
    assert_eq!(unary.2, 0, "no dispatch happened (unary)");
    assert_eq!(streamed.3, 0, "no chunks without a dispatch");
    assert_eq!(streamed.4, 0, "no attempts without a dispatch");
}
