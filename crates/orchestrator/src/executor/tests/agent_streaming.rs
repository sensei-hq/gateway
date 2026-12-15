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
    fn new() -> (
        Self,
        Arc<std::sync::Mutex<Vec<(usize, String)>>>,
        Arc<std::sync::Mutex<Vec<AttemptLog>>>,
    ) {
        let chunks = Arc::new(std::sync::Mutex::new(Vec::new()));
        let attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Self {
                chunks: chunks.clone(),
                attempts: attempts.clone(),
            },
            chunks,
            attempts,
        )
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
    let (spy, chunks, attempts) = StreamSpy::new();
    let mut exec = Executor::new(Arc::new(gateway), Arc::new(journal.clone()), "v1")
        .with_registry(tool_agent_registry())
        .with_tools(calc_tools())
        .with_hooks(Arc::new(spy));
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
        chunks: chunks.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        attempts: attempts.lock().unwrap_or_else(|e| e.into_inner()).clone(),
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
    let (spy, chunks, attempts) = StreamSpy::new();
    let registry = Arc::new(Registry::default().with_agent(agent_def("c")));
    let mut exec = Executor::new(Arc::new(gateway), Arc::new(journal.clone()), "v1")
        .with_registry(registry)
        .with_hooks(Arc::new(spy));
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
        chunks: chunks.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        attempts: attempts.lock().unwrap_or_else(|e| e.into_inner()).clone(),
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
    let (spy, chunks, _attempts) = StreamSpy::new();
    let exec = Executor::new(gw.clone(), Arc::new(journal.clone()), "v1")
        .with_registry(tool_agent_registry())
        .with_tools(calc_tools())
        .with_hooks(Arc::new(spy))
        .with_agent_streaming(true);
    let outcome = exec.run(run, &graph).await.expect("run");
    assert_eq!(outcome.outputs[&n1]["text"], "the answer is 5");
    assert!(!chunks.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    assert_eq!(calls.lock().unwrap_or_else(|e| e.into_inner()).len(), 1);

    let (spy2, chunks2, attempts2) = StreamSpy::new();
    let exec2 = Executor::new(gw.clone(), Arc::new(journal.clone()), "v1")
        .with_registry(tool_agent_registry())
        .with_tools(calc_tools())
        .with_hooks(Arc::new(spy2))
        .with_agent_streaming(true);
    let outcome2 = exec2.start(run, &graph).await.expect("resume");
    assert_eq!(outcome2.outputs[&n1]["text"], "the answer is 5");
    assert!(
        chunks2.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
        "a memoized replay streams nothing"
    );
    assert!(
        attempts2
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty(),
        "a memoized replay attempts nothing"
    );
    assert_eq!(
        calls.lock().unwrap_or_else(|e| e.into_inner()).len(),
        1,
        "the resume never re-dispatches"
    );
}
