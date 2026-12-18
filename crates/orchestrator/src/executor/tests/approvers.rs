//! #193 (sensei-hq/gateway, engine half of torii#47): gate, signal and
//! human-turn authorization — approver lists, the run issuer, identity-checked
//! answers.
//!
//! The contract under test, per answer API: the principal is authorized BEFORE
//! anything is journaled, and on refusal the journal length is UNCHANGED — that
//! unchanged length is the load-bearing proof, because a refusal that appended
//! a row would leave the row for the next drive to fold. On success the event
//! is appended with `actor` = the principal's id and the node's answer lands.
//!
//! The fixtures are the four waiting kinds' own (in-memory engine, an
//! `InMemoryJournal`, one drive per `start` — the shape `torii` has when it
//! answers between drives), shared rather than copied: `human_gate::at`,
//! `human_agent::{exec_at, human_registry}`. What is NEW per test is only the
//! approver list and the principal.

use super::human_agent::{exec_at, human_registry};
use super::human_gate::at;
use super::*;
use orchestrator_core::{Authorizer, GateOption, GateOutcome, LoopGateOption, Principal};

/// A principal with no role.
fn p(id: &str) -> Principal {
    Principal::new(id)
}

/// A principal with a role.
fn r(id: &str, role: &str) -> Principal {
    Principal::with_role(id, role)
}

fn release() -> NodeId {
    NodeId("release".into())
}

fn opt(name: &str, outcome: GateOutcome) -> GateOption {
    GateOption {
        name: name.to_string(),
        outcome,
    }
}

fn menu() -> Vec<GateOption> {
    vec![
        opt("ship", GateOutcome::Complete),
        opt("reject", GateOutcome::Fail),
    ]
}

fn gate_graph(approvers: Option<Vec<Principal>>) -> Graph {
    Graph {
        nodes: vec![Node {
            id: release(),
            kind: NodeKind::HumanGate {
                options: menu(),
                timeout: None,
                approvers,
            },
            deps: vec![],
        }],
    }
}

fn signal_graph(approvers: Option<Vec<Principal>>) -> Graph {
    Graph {
        nodes: vec![Node {
            id: release(),
            kind: NodeKind::AwaitSignal {
                timeout: None,
                key: None,
                approvers,
            },
            deps: vec![],
        }],
    }
}

fn keyed_signal_graph(approvers: Option<Vec<Principal>>) -> Graph {
    Graph {
        nodes: vec![Node {
            id: release(),
            kind: NodeKind::AwaitSignal {
                timeout: None,
                key: Some("order-42".into()),
                approvers,
            },
            deps: vec![],
        }],
    }
}

fn agent_graph(approvers: Option<Vec<Principal>>) -> Graph {
    Graph {
        nodes: vec![Node {
            id: release(),
            kind: NodeKind::Agent {
                agent: AgentRef("reviewer".into()),
                input: serde_json::json!("the Acme MSA"),
                phase: None,
                approvers,
            },
            deps: vec![],
        }],
    }
}

fn lp() -> NodeId {
    NodeId("lp".into())
}

fn gate_path(i: usize) -> NodeId {
    NodeId(format!("lp/{i}/__gate__"))
}

fn loop_menu() -> Vec<LoopGateOption> {
    vec![
        LoopGateOption {
            name: "revise".into(),
            stops: false,
        },
        LoopGateOption {
            name: "ship".into(),
            stops: true,
        },
    ]
}

fn human_loop_graph(approvers: Option<Vec<Principal>>) -> Graph {
    Graph {
        nodes: vec![Node {
            id: lp(),
            kind: NodeKind::Loop {
                body: LoopBody::ModelCall { chain: "c".into() },
                input: serde_json::json!({ "prompt": "draft it" }),
                gate: GateSpec::Human {
                    agent: AgentRef("reviewer".into()),
                    menu: loop_menu(),
                    approvers,
                },
                max_iters: 3,
                budget_micro_usd: None,
                synthesis_reserve_micro_usd: None,
            },
            deps: vec![],
        }],
    }
}

fn once_loop_graph(approvers: Option<Vec<Principal>>) -> Graph {
    Graph {
        nodes: vec![Node {
            id: lp(),
            kind: NodeKind::Loop {
                body: LoopBody::ModelCall { chain: "c".into() },
                input: serde_json::json!({ "prompt": "draft it" }),
                gate: GateSpec::HumanOnce {
                    agent: AgentRef("reviewer".into()),
                    approvers,
                },
                max_iters: 3,
                budget_micro_usd: None,
                synthesis_reserve_micro_usd: None,
            },
            deps: vec![],
        }],
    }
}

/// Journal length — the count a refusal must NOT move.
async fn journal_len(journal: &InMemoryJournal, run: RunId) -> usize {
    journal.load(run).await.unwrap().len()
}

/// The `RunStarted.issuer` this run journaled, if any.
async fn journaled_issuer(journal: &InMemoryJournal, run: RunId) -> Option<Principal> {
    for (_, e) in journal.load(run).await.unwrap() {
        if let JournalEvent::RunStarted { issuer, .. } = e {
            return issuer;
        }
    }
    None
}

/// An authorizer that validates every principal it sees — so a success
/// proves the list/issuer half, not the identity half.
struct AllowAll;

#[async_trait::async_trait]
impl Authorizer for AllowAll {
    async fn authorize(&self, _principal: &Principal) -> Result<(), OrchestratorError> {
        Ok(())
    }
}

/// An authorizer that validates nothing — every identity is refused.
struct RefuseAll;

#[async_trait::async_trait]
impl Authorizer for RefuseAll {
    async fn authorize(&self, _principal: &Principal) -> Result<(), OrchestratorError> {
        Err(OrchestratorError::InvalidGraph("unknown identity".into()))
    }
}

// ===== the run issuer is stamped at submit =================================

/// `with_issuer` lands on `RunStarted.issuer`, on BOTH the `run` and the
/// fresh-`start` paths (they funnel through the same append).
#[tokio::test]
async fn the_issuer_is_stamped_onto_run_started() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (gw, _calls) = recording_gateway().await;
    let ex =
        Executor::new(Arc::new(gw), Arc::new(journal.clone()), "v1").with_issuer(r("jerry", "ops"));

    ex.run(run, &gate_graph(None)).await.unwrap();
    assert_eq!(
        journaled_issuer(&journal, run).await,
        Some(r("jerry", "ops")),
        "the issuer is journaled at submit"
    );

    let journal2 = InMemoryJournal::new();
    let run2 = RunId(uuid::Uuid::new_v4());
    let (gw2, _calls2) = recording_gateway().await;
    let ex2 = Executor::new(Arc::new(gw2), Arc::new(journal2.clone()), "v1")
        .with_issuer(r("jerry", "ops"));

    ex2.start(run2, &gate_graph(None)).await.unwrap();
    assert_eq!(
        journaled_issuer(&journal2, run2).await,
        Some(r("jerry", "ops")),
        "and on the fresh start path too"
    );
}

/// No issuer wired ⇒ no issuer journaled (byte-identical to before), and a
/// plain `run` still starts.
#[tokio::test]
async fn no_issuer_wired_journals_no_issuer() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (gw, _calls) = recording_gateway().await;
    let ex = Executor::new(Arc::new(gw), Arc::new(journal.clone()), "v1");

    ex.run(run, &signal_graph(None)).await.unwrap();
    assert_eq!(
        journaled_issuer(&journal, run).await,
        None,
        "absent issuer reads as absent"
    );
}

// ===== the gate: happy, refusal, issuer, open, authorizer, empty list ====

/// A listed approver answers: the event is appended with `actor` = their id
/// and the node completes on the next drive.
#[tokio::test]
async fn a_listed_approver_answers_and_the_node_completes() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let graph = gate_graph(Some(vec![r("alice", "ops")]));

    ex.start(run, &graph).await.expect("asks");
    let seq = ex
        .answer_gate(
            run,
            &graph,
            &release(),
            "ship",
            Some("go".into()),
            r("alice", "ops"),
        )
        .await
        .expect("the listed approver answers");
    assert!(seq > 0, "the append returned a real Seq");

    let o = ex.start(run, &graph).await.expect("resumes");
    let out = o.outputs.get(&release()).expect("the gate produced output");
    assert_eq!(out["decision"], serde_json::json!("ship"));
    assert_eq!(out["actor"], serde_json::json!("alice"));
}

/// A stranger is refused with `NotAuthorized` and the journal length is
/// UNCHANGED — the load-bearing proof (a refusal that appended a row would
/// leave it for the next drive to fold).
#[tokio::test]
async fn a_stranger_is_refused_and_nothing_is_journaled() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let graph = gate_graph(Some(vec![r("alice", "ops")]));

    ex.start(run, &graph).await.expect("asks");
    let before = journal_len(&journal, run).await;

    let err = ex
        .answer_gate(run, &graph, &release(), "ship", None, r("bob", "ops"))
        .await
        .expect_err("a stranger must be refused");
    assert!(
        matches!(
            &err,
            OrchestratorError::NotAuthorized { principal, node }
                if principal == &r("bob", "ops") && node == &release()
        ),
        "the refusal names the principal and the node: {err:?}"
    );
    assert_eq!(
        journal_len(&journal, run).await,
        before,
        "a refusal appends NOTHING"
    );

    // And the node is still waiting — the refusal did not answer or kill it.
    let o = ex.start(run, &graph).await.expect("resumes");
    assert!(
        o.paused.is_some(),
        "still waiting after a refused answer: {o:?}"
    );
}

/// Role matters exactly: the same id with the wrong role is a stranger, and
/// the same id with no role is a stranger too.
#[tokio::test]
async fn the_same_id_with_the_wrong_role_is_refused() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let graph = gate_graph(Some(vec![r("alice", "ops")]));
    ex.start(run, &graph).await.expect("asks");
    let before = journal_len(&journal, run).await;

    assert!(matches!(
        ex.answer_gate(run, &graph, &release(), "ship", None, p("alice"))
            .await,
        Err(OrchestratorError::NotAuthorized { .. })
    ));
    assert!(matches!(
        ex.answer_gate(run, &graph, &release(), "ship", None, r("alice", "dev"))
            .await,
        Err(OrchestratorError::NotAuthorized { .. })
    ));
    assert_eq!(journal_len(&journal, run).await, before);
}

/// The issuer is never refused, even when it is not on the list: the run's
/// submitter answers what they submitted.
#[tokio::test]
async fn the_issuer_is_not_refused_even_when_not_listed() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let ex = ex.with_issuer(p("jerry"));
    let graph = gate_graph(Some(vec![r("alice", "ops")]));

    ex.start(run, &graph).await.expect("asks");
    assert_eq!(
        journaled_issuer(&journal, run).await,
        Some(p("jerry")),
        "the issuer was stamped at submit"
    );
    ex.answer_gate(run, &graph, &release(), "ship", None, p("jerry"))
        .await
        .expect("the issuer may answer");

    let o = ex.start(run, &graph).await.expect("resumes");
    assert_eq!(
        o.outputs.get(&release()).expect("completed")["actor"],
        serde_json::json!("jerry")
    );
}

/// Back-compat: no list and no authorizer — the open gate of today — still
/// answers, with the principal's id as the actor.
#[tokio::test]
async fn an_open_gate_with_no_authorizer_still_answers() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let graph = gate_graph(None);

    ex.start(run, &graph).await.expect("asks");
    ex.answer_gate(run, &graph, &release(), "ship", None, p("whoever"))
        .await
        .expect("open answers");

    let o = ex.start(run, &graph).await.expect("resumes");
    assert_eq!(
        o.outputs.get(&release()).expect("completed")["actor"],
        serde_json::json!("whoever")
    );
}

/// An authorizer that refuses (unknown/unvalidated identity) fails the check
/// even on an OPEN gate — and appends nothing.
#[tokio::test]
async fn an_authorizer_refusal_journals_nothing() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (gw, _calls) = recording_gateway().await;
    let ex = Executor::new(Arc::new(gw), Arc::new(journal.clone()), "v1")
        .with_clock(crate::test_support::FakeClock::new(at(1_000)))
        .with_authorizer(Arc::new(RefuseAll));
    let graph = gate_graph(None);

    ex.start(run, &graph).await.expect("asks");
    let before = journal_len(&journal, run).await;
    let err = ex
        .answer_gate(run, &graph, &release(), "ship", None, p("alice"))
        .await
        .expect_err("an unvalidated identity must be refused");
    assert!(matches!(err, OrchestratorError::NotAuthorized { .. }));
    assert_eq!(
        journal_len(&journal, run).await,
        before,
        "a refused identity journals nothing"
    );
}

/// A wired authorizer that accepts does not change the list half: a listed
/// stranger of the list is still refused.
#[tokio::test]
async fn an_accepting_authorizer_still_checks_the_list() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (gw, _calls) = recording_gateway().await;
    let ex = Executor::new(Arc::new(gw), Arc::new(journal.clone()), "v1")
        .with_clock(crate::test_support::FakeClock::new(at(1_000)))
        .with_authorizer(Arc::new(AllowAll));
    let graph = gate_graph(Some(vec![r("alice", "ops")]));

    ex.start(run, &graph).await.expect("asks");
    let before = journal_len(&journal, run).await;
    assert!(matches!(
        ex.answer_gate(run, &graph, &release(), "ship", None, r("bob", "ops"))
            .await,
        Err(OrchestratorError::NotAuthorized { .. })
    ));
    assert_eq!(journal_len(&journal, run).await, before);
    ex.answer_gate(run, &graph, &release(), "ship", None, r("alice", "ops"))
        .await
        .expect("a validated, listed principal answers");
}

/// `Some(vec![])` refuses everything EXCEPT the issuer — the documented
/// degenerate. The stranger is refused (journal unchanged); the issuer is
/// admitted.
#[tokio::test]
async fn an_empty_approver_list_refuses_everyone_except_the_issuer() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let ex = ex.with_issuer(p("jerry"));
    let graph = gate_graph(Some(vec![]));

    ex.start(run, &graph).await.expect("asks");
    let before = journal_len(&journal, run).await;
    assert!(matches!(
        ex.answer_gate(run, &graph, &release(), "ship", None, r("alice", "ops"))
            .await,
        Err(OrchestratorError::NotAuthorized { .. })
    ));
    assert_eq!(journal_len(&journal, run).await, before);

    ex.answer_gate(run, &graph, &release(), "ship", None, p("jerry"))
        .await
        .expect("the issuer is the one admitted by an empty list");
    let o = ex.start(run, &graph).await.expect("resumes");
    assert_eq!(
        o.outputs.get(&release()).expect("completed")["actor"],
        serde_json::json!("jerry")
    );
}

/// The comparison reads the graph it is HANDED, not the journaled one: an
/// author who edits the list between submit and answer moves the list.
#[tokio::test]
async fn the_approver_list_is_read_from_the_handed_graph() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let as_submitted = gate_graph(Some(vec![r("alice", "ops")]));
    ex.start(run, &as_submitted).await.expect("asks");

    // The author edited the graph: now bob is listed, alice is not.
    let edited = gate_graph(Some(vec![r("bob", "ops")]));
    assert!(matches!(
        ex.answer_gate(run, &edited, &release(), "ship", None, r("alice", "ops"))
            .await,
        Err(OrchestratorError::NotAuthorized { .. })
    ));
    ex.answer_gate(run, &edited, &release(), "ship", None, r("bob", "ops"))
        .await
        .expect("the handed list rules");
}

// ===== signals and keyed signals ===========================================

/// A listed approver answers a signal by node id; the node completes with
/// the payload as its output.
#[tokio::test]
async fn a_listed_approver_answers_a_signal() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let graph = signal_graph(Some(vec![r("alice", "ops")]));

    ex.start(run, &graph).await.expect("asks");
    ex.answer_signal(
        run,
        &graph,
        &release(),
        serde_json::json!({"ok": true}),
        r("alice", "ops"),
    )
    .await
    .expect("the listed approver answers");

    let o = ex.start(run, &graph).await.expect("resumes");
    assert_eq!(
        o.outputs.get(&release()).expect("completed"),
        &serde_json::json!({"ok": true}),
        "the payload is the output, as today"
    );
}

/// #193-followup: the engine-owned `answer_signal` records the decider.
/// The journal row carries `actor: Some(by.id)`; a machine append keeps `None`.
#[tokio::test]
async fn answer_signal_records_the_authenticated_decider() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let graph = signal_graph(Some(vec![r("alice", "ops")]));

    ex.start(run, &graph).await.expect("asks");
    ex.answer_signal(
        run,
        &graph,
        &release(),
        serde_json::json!({"ok": true}),
        r("alice", "ops"),
    )
    .await
    .expect("the listed approver answers");

    let events = journal.load(run).await.unwrap();
    let signal = events
        .iter()
        .find_map(|(_, e)| match e {
            JournalEvent::SignalReceived { actor, .. } => Some(actor.clone()),
            _ => None,
        })
        .expect("a SignalReceived was journaled");
    assert_eq!(signal.as_deref(), Some("alice"), "the decider is journaled");
}

/// #193-followup: the keyed answer records its decider the same way.
#[tokio::test]
async fn answer_signal_key_records_the_authenticated_decider() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let graph = keyed_signal_graph(Some(vec![r("alice", "ops")]));

    ex.start(run, &graph).await.expect("asks");
    ex.answer_signal_key(
        run,
        &graph,
        "order-42",
        serde_json::json!("x"),
        r("alice", "ops"),
    )
    .await
    .expect("the listed approver answers by key");

    let events = journal.load(run).await.unwrap();
    let signal = events
        .iter()
        .find_map(|(_, e)| match e {
            JournalEvent::SignalReceivedKey { actor, .. } => Some(actor.clone()),
            _ => None,
        })
        .expect("a SignalReceivedKey was journaled");
    assert_eq!(
        signal.as_deref(),
        Some("alice"),
        "the keyed decider is journaled"
    );
}

/// A stranger answering a signal is refused and the journal is unchanged.
#[tokio::test]
async fn a_stranger_answering_a_signal_is_refused() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let graph = signal_graph(Some(vec![r("alice", "ops")]));

    ex.start(run, &graph).await.expect("asks");
    let before = journal_len(&journal, run).await;
    assert!(matches!(
        ex.answer_signal(
            run,
            &graph,
            &release(),
            serde_json::json!({"ok": true}),
            r("bob", "ops")
        )
        .await,
        Err(OrchestratorError::NotAuthorized { .. })
    ));
    assert_eq!(journal_len(&journal, run).await, before);
}

/// A key-addressed answer is authorized against the node that DECLARES the
/// key — and an unknown key is a graph error, not a refusal.
#[tokio::test]
async fn a_keyed_answer_checks_the_declaring_node() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let graph = keyed_signal_graph(Some(vec![r("alice", "ops")]));

    ex.start(run, &graph).await.expect("asks");
    let before = journal_len(&journal, run).await;
    assert!(matches!(
        ex.answer_signal_key(
            run,
            &graph,
            "order-42",
            serde_json::json!("x"),
            r("bob", "ops")
        )
        .await,
        Err(OrchestratorError::NotAuthorized { .. })
    ));
    assert_eq!(journal_len(&journal, run).await, before);

    ex.answer_signal_key(
        run,
        &graph,
        "order-42",
        serde_json::json!("x"),
        r("alice", "ops"),
    )
    .await
    .expect("the listed approver answers by key");
    let o = ex.start(run, &graph).await.expect("resumes");
    assert_eq!(
        o.outputs.get(&release()).expect("completed"),
        &serde_json::json!("x")
    );

    assert!(matches!(
        ex.answer_signal_key(
            run,
            &graph,
            "nope",
            serde_json::json!("x"),
            r("alice", "ops")
        )
        .await,
        Err(OrchestratorError::InvalidGraph(_))
    ));
}

// ===== the agent answer and the tool confirm ===============================

/// A listed approver answers a human-backed agent; the node completes with
/// `{text, actor}` as today.
#[tokio::test]
async fn a_listed_approver_answers_a_human_agent() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let graph = agent_graph(Some(vec![r("alice", "ops")]));

    ex.start(run, &graph).await.expect("asks");
    ex.answer_agent(
        run,
        &graph,
        &release(),
        "it permits it".into(),
        r("alice", "ops"),
    )
    .await
    .expect("the listed approver answers");

    let o = ex.start(run, &graph).await.expect("resumes");
    let out = o.outputs.get(&release()).expect("completed");
    assert_eq!(out["text"], serde_json::json!("it permits it"));
    assert_eq!(out["actor"], serde_json::json!("alice"));
}

/// A stranger answering the agent is refused and the journal is unchanged.
#[tokio::test]
async fn a_stranger_answering_an_agent_is_refused() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let graph = agent_graph(Some(vec![r("alice", "ops")]));

    ex.start(run, &graph).await.expect("asks");
    let before = journal_len(&journal, run).await;
    assert!(matches!(
        ex.answer_agent(run, &graph, &release(), "x".into(), r("bob", "ops"))
            .await,
        Err(OrchestratorError::NotAuthorized { .. })
    ));
    assert_eq!(journal_len(&journal, run).await, before);
}

/// A tool-confirm decision is authorized against the AGENT node's list, at
/// the call's effect id — the happy path appends, the stranger appends
/// nothing.
#[tokio::test]
async fn a_tool_confirm_decision_checks_the_agent_node() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let graph = agent_graph(Some(vec![r("alice", "ops")]));
    let call = orchestrator_core::effect_id(&release().0, 0, 1);

    ex.start(run, &graph)
        .await
        .expect("asks nothing but stays live");
    let before = journal_len(&journal, run).await;
    assert!(matches!(
        ex.answer_tool_confirm(run, &graph, &release(), &call, true, None, r("bob", "ops"))
            .await,
        Err(OrchestratorError::NotAuthorized { .. })
    ));
    assert_eq!(journal_len(&journal, run).await, before);

    ex.answer_tool_confirm(
        run,
        &graph,
        &release(),
        &call,
        true,
        None,
        r("alice", "ops"),
    )
    .await
    .expect("the listed approver confirms");
    let events = journal.load(run).await.unwrap();
    assert!(
        events.iter().any(|(_, e)| matches!(
            e,
            JournalEvent::ToolConfirmDecided { node, effect_id, approved: true, actor, .. }
                if node == &release() && effect_id == &call && actor == "alice"
        )),
        "the decision is journaled with the principal's id: {events:?}"
    );
}

// ===== the loop gates =======================================================

/// A listed approver picks from a per-iteration loop-gate menu; the loop
/// converges on the `ship` it picks.
#[tokio::test]
async fn a_listed_approver_answers_a_loop_gate() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let graph = human_loop_graph(Some(vec![r("alice", "ops")]));

    ex.start(run, &graph).await.expect("asks");
    ex.answer_loop_gate(run, &graph, &lp(), &gate_path(0), "ship", r("alice", "ops"))
        .await
        .expect("the listed approver answers");

    let o = ex.start(run, &graph).await.expect("resumes");
    assert!(
        o.paused.is_none() && o.failed.is_none(),
        "the loop converged on the approved stop: {o:?}"
    );
}

/// A stranger picking from the loop-gate menu is refused and the journal is
/// unchanged — the refusal names the GATE PATH, not the loop id.
#[tokio::test]
async fn a_stranger_answering_a_loop_gate_is_refused() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let graph = human_loop_graph(Some(vec![r("alice", "ops")]));

    ex.start(run, &graph).await.expect("asks");
    let before = journal_len(&journal, run).await;
    let err = ex
        .answer_loop_gate(run, &graph, &lp(), &gate_path(0), "ship", r("bob", "ops"))
        .await
        .expect_err("a stranger must be refused");
    assert!(
        matches!(
            &err,
            OrchestratorError::NotAuthorized { node, .. } if node == &gate_path(0)
        ),
        "the refusal names the gate path: {err:?}"
    );
    assert_eq!(journal_len(&journal, run).await, before);
}

/// A listed approver names the whole-loop stop condition (HumanOnce): the
/// decision lands at the LOOP node id and the loop stops when it appears.
#[tokio::test]
async fn a_listed_approver_answers_a_human_once_loop() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let graph = once_loop_graph(Some(vec![r("alice", "ops")]));

    ex.start(run, &graph).await.expect("asks");
    ex.answer_loop_once(run, &graph, &lp(), "zzz-never", r("alice", "ops"))
        .await
        .expect("the listed approver answers");

    let o = ex.start(run, &graph).await.expect("resumes");
    assert!(
        o.paused.is_none() && o.failed.is_none(),
        "the loop ran its iterations out: {o:?}"
    );
}

/// A stranger naming the stop condition is refused and the journal is
/// unchanged; the refusal names the LOOP node id (that is where the once
/// decision lives).
#[tokio::test]
async fn a_stranger_answering_a_human_once_loop_is_refused() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let graph = once_loop_graph(Some(vec![r("alice", "ops")]));

    ex.start(run, &graph).await.expect("asks");
    let before = journal_len(&journal, run).await;
    let err = ex
        .answer_loop_once(run, &graph, &lp(), "zzz-never", r("bob", "ops"))
        .await
        .expect_err("a stranger must be refused");
    assert!(
        matches!(
            &err,
            OrchestratorError::NotAuthorized { node, .. } if node == &lp()
        ),
        "the refusal names the loop node: {err:?}"
    );
    assert_eq!(journal_len(&journal, run).await, before);
}

// ===== cross-kind ============================================================

/// Answering the WRONG kind is a caller bug (`InvalidGraph`), not an
/// authorization refusal — and it too appends nothing.
#[tokio::test]
async fn answering_the_wrong_kind_is_a_graph_error_not_a_refusal() {
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let (ex, _clock, _calls) = exec_at(&journal, human_registry(None), at(1_000)).await;
    let graph = signal_graph(Some(vec![r("alice", "ops")]));

    ex.start(run, &graph).await.expect("asks");
    let before = journal_len(&journal, run).await;
    let err = ex
        .answer_gate(run, &graph, &release(), "ship", None, r("alice", "ops"))
        .await
        .expect_err("a GateDecided at a signal node must be refused");
    assert!(
        matches!(err, OrchestratorError::InvalidGraph(_)),
        "wrong kind is InvalidGraph, not NotAuthorized: {err:?}"
    );
    assert_eq!(journal_len(&journal, run).await, before);

    // A node that is not in the graph at all is the same class of error.
    let err = ex
        .answer_signal(
            run,
            &graph,
            &NodeId("ghost".into()),
            serde_json::json!(1),
            r("alice", "ops"),
        )
        .await
        .expect_err("an absent node must be refused");
    assert!(matches!(err, OrchestratorError::InvalidGraph(_)));
    assert_eq!(journal_len(&journal, run).await, before);
}
