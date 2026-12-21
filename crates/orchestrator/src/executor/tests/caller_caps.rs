//! gh#241 S19: orchestrator runs carry their caller.
//!
//! A run's model calls are stamped with the `AuthContext` its
//! [`CallerResolver`] returns for the run — charged to that subject/caller
//! at the gateway, counted against their caps, and (for a dollar-capped
//! caller) hold-bounded turn by turn. The two gateway call sites stamp;
//! the request builders are untouched.

use super::*;
use crate::test_support::{
    FIXTURE_CONTEXT_WINDOW, FakeClock, gated_gateway, price_single_chain,
    price_single_chain_with_output_limit, window_watching_clamp_gateway,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use gateway::Gateway;
use gateway::adapters::AdapterRegistry;
use gateway::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
use gateway::store::{
    GatewayStore, InMemoryStore, InferenceCall, Reservation, StoredTrace, UsageTotals,
};
use kernel::types::capability::Capability;
use kernel::types::config::{
    ChainEntry, FallbackChainConfig, GatewayConfig, MeterUnit, ModelConfig, QuotaLimit,
    RouterConfig, Window,
};
use kernel::types::cost::TokenUsage as WireUsage;
use kernel::types::error::GatewayError;
use kernel::types::io::{ChatRequest, ChatResponse};
use kernel::types::request::{AuthContext, CallerCaps, Message, Payload, StreamChunk};
use orchestrator_core::{OrchestratorError, SchedulerStore};
use orchestrator_store::InMemorySchedulerStore;
use std::collections::{HashMap, VecDeque};
use std::pin::Pin;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

/// `$0.1 / 1k` input, `$0.2 / 1k` output — 100 / 200 micro-dollars a token.
const IN_PER_1K: f64 = 0.1;
const OUT_PER_1K: f64 = 0.2;
const IN_MICRO: u64 = 100;
const OUT_MICRO: u64 = 200;

/// A [`CallerResolver`] keyed by run id (the spec's two-runs-one-scheduler
/// shape: one `Executor`, many runs, each charged to its own caller).
struct MapResolver {
    by_run: HashMap<uuid::Uuid, Option<AuthContext>>,
}

impl MapResolver {
    fn one(run: RunId, auth: Option<AuthContext>) -> Self {
        Self {
            by_run: HashMap::from([(run.0, auth)]),
        }
    }
}

#[async_trait]
impl CallerResolver for MapResolver {
    async fn caller(&self, run: RunId) -> Result<Option<AuthContext>, OrchestratorError> {
        Ok(self.by_run.get(&run.0).cloned().unwrap_or(None))
    }
}

/// A resolver that cannot answer: the node must fail and nothing dispatch.
struct FailingResolver;

#[async_trait]
impl CallerResolver for FailingResolver {
    async fn caller(&self, _run: RunId) -> Result<Option<AuthContext>, OrchestratorError> {
        Err(OrchestratorError::RegistryLoad(
            "no caller on file for this run".to_string(),
        ))
    }
}

fn requests_limit(n: u64) -> QuotaLimit {
    QuotaLimit {
        unit: MeterUnit::Requests,
        window: Window::Day,
        limit: n,
    }
}

/// A dollar cap in the config spelling (millis); the engine converts.
fn dollar_limit_millis(millis: u64) -> QuotaLimit {
    QuotaLimit {
        unit: MeterUnit::CostUsdMillis,
        window: Window::Day,
        limit: millis,
    }
}

fn caller_auth(subject: uuid::Uuid, caller: uuid::Uuid, limits: Vec<QuotaLimit>) -> AuthContext {
    AuthContext {
        subject_id: subject,
        tier: None,
        caller: Some(CallerCaps { id: caller, limits }),
    }
}

/// An [`InMemoryStore`] that also keeps every inserted row, so a test can
/// assert what the gateway actually charged, leg by leg. Enforcement is the
/// inner store's (hard caps hold); rows are the witness.
struct RowRecordingStore {
    inner: Arc<InMemoryStore>,
    rows: Mutex<Vec<InferenceCall>>,
}

impl RowRecordingStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(InMemoryStore::default()),
            rows: Mutex::new(Vec::new()),
        })
    }

    fn rows(&self) -> Vec<InferenceCall> {
        self.rows.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[async_trait]
impl GatewayStore for RowRecordingStore {
    async fn insert_inference_call(
        &self,
        call: &InferenceCall,
    ) -> Result<uuid::Uuid, GatewayError> {
        self.rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(call.clone());
        self.inner.insert_inference_call(call).await
    }

    async fn get_inference_calls_by_session(
        &self,
        session_id: uuid::Uuid,
    ) -> Result<Vec<InferenceCall>, GatewayError> {
        self.inner.get_inference_calls_by_session(session_id).await
    }

    async fn get_spend_since(&self, since: DateTime<Utc>) -> Result<f64, GatewayError> {
        self.inner.get_spend_since(since).await
    }

    async fn get_spend_by_model_since(
        &self,
        since: DateTime<Utc>,
    ) -> Result<Vec<(String, f64)>, GatewayError> {
        self.inner.get_spend_by_model_since(since).await
    }

    async fn get_usage_since(
        &self,
        subject_id: uuid::Uuid,
        since: DateTime<Utc>,
    ) -> Result<UsageTotals, GatewayError> {
        self.inner.get_usage_since(subject_id, since).await
    }

    fn enforces_hard_caps(&self) -> bool {
        self.inner.enforces_hard_caps()
    }

    async fn reserve(
        &self,
        subject: uuid::Uuid,
        deltas: &[(MeterUnit, Window, u64)],
        limits: &[QuotaLimit],
    ) -> Result<Reservation, GatewayError> {
        self.inner.reserve(subject, deltas, limits).await
    }

    async fn commit(
        &self,
        reservation: &Reservation,
        actual: &UsageTotals,
    ) -> Result<(), GatewayError> {
        self.inner.commit(reservation, actual).await
    }

    async fn release(&self, reservation: &Reservation) -> Result<(), GatewayError> {
        self.inner.release(reservation).await
    }

    async fn insert_execution_trace(
        &self,
        trace: &StoredTrace,
    ) -> Result<uuid::Uuid, GatewayError> {
        self.inner.insert_execution_trace(trace).await
    }

    async fn get_execution_trace(
        &self,
        id: uuid::Uuid,
    ) -> Result<Option<StoredTrace>, GatewayError> {
        self.inner.get_execution_trace(id).await
    }

    async fn get_traces_by_call(
        &self,
        inference_call_id: uuid::Uuid,
    ) -> Result<Vec<StoredTrace>, GatewayError> {
        self.inner.get_traces_by_call(inference_call_id).await
    }
}

/// A scripted adapter whose responses carry `usage` — unary AND streamed —
/// so dollar charges actually accrue turn by turn (the shared
/// `ScriptedAdapter` streams usage-less chunks, which settle unmetered).
struct UsageScriptedAdapter {
    script: Mutex<VecDeque<ChatResponse>>,
    calls: Arc<AtomicUsize>,
}

impl gateway::adapters::capability::Model for UsageScriptedAdapter {
    fn id(&self) -> &str {
        "r"
    }
}

#[async_trait]
impl gateway::adapters::capability::ChatModel for UsageScriptedAdapter {
    async fn chat(
        &self,
        _cfg: &RouterConfig,
        _req: &ChatRequest,
    ) -> Result<ChatResponse, GatewayError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.script
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .ok_or_else(|| GatewayError::ProviderError {
                adapter: "r".to_string(),
                message: "script exhausted".to_string(),
                status: Some(500),
            })
    }

    async fn chat_stream(
        &self,
        _cfg: &RouterConfig,
        _req: &ChatRequest,
    ) -> Result<
        Pin<Box<dyn futures::Stream<Item = Result<StreamChunk, GatewayError>> + Send>>,
        GatewayError,
    > {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let resp = self
            .script
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .ok_or_else(|| GatewayError::ProviderError {
                adapter: "r".to_string(),
                message: "script exhausted".to_string(),
                status: Some(500),
            })?;
        let chunk = StreamChunk {
            content: resp.content.clone().unwrap_or_default(),
            finish_reason: resp.finish_reason.as_ref().map(|f| f.as_str().to_string()),
            usage: resp.usage.clone(),
            tool_calls: resp.tool_calls.clone(),
        };
        Ok(Box::pin(futures::stream::iter(vec![Ok(chunk)])))
    }
}

/// The single-chain fixture shape (`test_support::single_chain_config` is
/// private there): chain `c` → model `m` on router `r`.
fn caller_caps_chain_config(max_output_tokens: u32) -> GatewayConfig {
    let mut routers = HashMap::new();
    routers.insert(
        "r".to_string(),
        RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: "http://localhost".to_string(),
            api_key_env: None,
            api_key: None,
            bearer_token: None,
            enabled: true,
            timeout_ms: None,
            headers: HashMap::new(),
        },
    );
    let mut models = HashMap::new();
    models.insert(
        "m".to_string(),
        ModelConfig {
            id: "m".to_string(),
            api_model_id: None,
            provider: "r".to_string(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: FIXTURE_CONTEXT_WINDOW,
            max_output_tokens,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        },
    );
    let mut chains = HashMap::new();
    chains.insert(
        "c".to_string(),
        FallbackChainConfig {
            id: "c".to_string(),
            capability: Capability::TextChat,
            models: vec![ChainEntry {
                model: "m".to_string(),
                router: Some("r".to_string()),
                api_model_id: None,
                priority: 1,
                plane: Default::default(),
            }],
            fallback_triggers: Vec::new(),
        },
    );
    GatewayConfig {
        routers,
        models,
        chains,
        constraints: Default::default(),
        panels: Default::default(),
        consensus: Default::default(),
    }
}

/// A gateway over the usage-scripted adapter with the row-recording store
/// attached, plus its dispatch counter.
async fn usage_scripted_gateway(
    script: Vec<ChatResponse>,
) -> (Gateway, Arc<RowRecordingStore>, Arc<AtomicUsize>) {
    let store = RowRecordingStore::new();
    let adapters = AdapterRegistry::new();
    let calls = Arc::new(AtomicUsize::new(0));
    adapters
        .register_chat(Arc::new(UsageScriptedAdapter {
            script: Mutex::new(script.into()),
            calls: calls.clone(),
        }))
        .await;
    let cb = CircuitBreakerManager::new(CircuitBreakerConfig::default());
    let gw = Gateway::new(
        caller_caps_chain_config(crate::test_support::FIXTURE_MAX_OUTPUT_TOKENS),
        adapters,
        cb,
    )
    .with_store(store.clone());
    (gw, store, calls)
}

fn wire_usage(input: u32, output: u32) -> WireUsage {
    WireUsage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: input + output,
        ..Default::default()
    }
}

fn usage_final(text: &str, input: u32, output: u32) -> ChatResponse {
    let mut resp = final_response(text);
    resp.usage = Some(wire_usage(input, output));
    resp
}

fn usage_tool_call(input: u32, output: u32) -> ChatResponse {
    let mut resp = tool_call_response("t1", "calc", "{\"op\":\"add\",\"a\":2,\"b\":3}");
    resp.usage = Some(wire_usage(input, output));
    resp
}

/// Two chained model calls on chain `c` (the unary dispatch producer).
fn two_model_graph() -> Graph {
    Graph {
        nodes: vec![
            Node {
                id: NodeId("n1".into()),
                kind: model_call("c", "p1"),
                deps: vec![],
            },
            Node {
                id: NodeId("n2".into()),
                kind: model_call("c", "p2"),
                deps: vec![Dep::hard("n1")],
            },
        ],
    }
}

fn one_model_graph() -> Graph {
    Graph {
        nodes: vec![Node {
            id: NodeId("n1".into()),
            kind: model_call("c", "go"),
            deps: vec![],
        }],
    }
}

fn exec_for(
    gateway: Gateway,
    journal: InMemoryJournal,
    resolver: Arc<dyn CallerResolver>,
) -> Executor {
    Executor::new(Arc::new(gateway), Arc::new(journal), "v1").with_caller_resolver(resolver)
}

fn assert_rows_charged_to(rows: &[InferenceCall], subject: uuid::Uuid, caller: uuid::Uuid) {
    assert!(!rows.is_empty(), "the drive left ledger rows");
    for row in rows {
        assert_eq!(row.subject_id, Some(subject), "row for {}", row.adapter);
        assert_eq!(row.caller_id, Some(caller), "row for {}", row.adapter);
    }
}

#[tokio::test]
async fn every_gateway_call_a_run_makes_carries_its_caller() {
    let (subject, caller) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let auth = caller_auth(subject, caller, vec![requests_limit(100)]);

    // Unary dispatch (the model-call producer through `dispatch_metered`).
    let (gw, store, _calls) = usage_scripted_gateway(vec![
        usage_final("one", 10, 100),
        usage_final("two", 10, 100),
    ])
    .await;
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let exec = exec_for(
        gw,
        journal.clone(),
        Arc::new(MapResolver::one(run, Some(auth.clone()))),
    );
    let out = exec.run(run, &two_model_graph()).await.expect("drives");
    assert!(out.failed.is_none() && out.paused.is_none(), "{out:?}");
    assert_rows_charged_to(&store.rows(), subject, caller);

    // Streamed dispatch (agent turns over `execute_stream`).
    let (gw, store, _calls) = usage_scripted_gateway(vec![
        usage_tool_call(10, 100),
        usage_final("the answer is 5", 10, 40),
    ])
    .await;
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let exec = exec_for(
        gw,
        journal.clone(),
        Arc::new(MapResolver::one(run, Some(auth.clone()))),
    )
    .with_registry(tool_agent_registry())
    .with_tools(calc_tools())
    .with_agent_streaming(true);
    let graph = Graph {
        nodes: vec![agent_node("n1", "a", "add 2 and 3")],
    };
    let out = exec.run(run, &graph).await.expect("drives");
    assert!(out.failed.is_none(), "{:?}", out.failed);
    assert_rows_charged_to(&store.rows(), subject, caller);

    // The chat/selector builder's request, dispatched through the same
    // unary site every builder feeds. (Builders unchanged; sites stamp.)
    let (gw, store, _calls) = usage_scripted_gateway(vec![usage_final("picked", 10, 100)]).await;
    let run = RunId(uuid::Uuid::new_v4());
    let exec = exec_for(
        gw,
        InMemoryJournal::new(),
        Arc::new(MapResolver::one(run, Some(auth))),
    );
    let request = super::super::support::build_chat_request(
        "c",
        "pick one",
        vec![Message::text(
            kernel::types::request::MessageRole::User,
            "goal".to_string(),
        )],
        vec![],
    );
    use std::sync::atomic::AtomicU64;
    let live = AtomicU64::new(0);
    let gate = tokio::sync::Mutex::new(());
    let meter = super::super::dispatch::Meter::new(0, None, &live, &gate);
    let dispatched =
        crate::metering::with_run(run, async { exec.dispatch_metered(&request, &meter).await })
            .await
            .expect("dispatch returns");
    match dispatched {
        Ok(_) => {}
        Err(_) => panic!("the builder's request must serve"),
    }
    assert_rows_charged_to(&store.rows(), subject, caller);
}

#[tokio::test]
async fn two_runs_on_one_scheduler_are_charged_to_their_own_callers() {
    use crate::Scheduler;
    use orchestrator_core::SystemClock;

    let (s1, c1, s2, c2) = (
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
    );
    let (gw, store, _calls) =
        usage_scripted_gateway(vec![usage_final("a", 10, 100), usage_final("b", 10, 100)]).await;
    let journal = InMemoryJournal::new();
    let (run1, run2) = (RunId(uuid::Uuid::new_v4()), RunId(uuid::Uuid::new_v4()));
    let resolver = Arc::new(MapResolver {
        by_run: HashMap::from([
            (run1.0, Some(caller_auth(s1, c1, vec![requests_limit(100)]))),
            (run2.0, Some(caller_auth(s2, c2, vec![requests_limit(100)]))),
        ]),
    });
    let exec = exec_for(gw, journal.clone(), resolver);
    let sched = Scheduler::new(
        Arc::new(InMemorySchedulerStore::new()),
        exec,
        Arc::new(journal.clone()),
        Arc::new(SystemClock),
    );
    sched.submit(run1, one_model_graph()).await.expect("run1");
    sched.submit(run2, one_model_graph()).await.expect("run2");

    let rows = store.rows();
    assert_eq!(rows.len(), 2, "one row per run: {rows:?}");
    let r1: Vec<_> = rows.iter().filter(|r| r.subject_id == Some(s1)).collect();
    let r2: Vec<_> = rows.iter().filter(|r| r.subject_id == Some(s2)).collect();
    assert_eq!(r1.len(), 1);
    assert_eq!(r1[0].caller_id, Some(c1), "run 1 charged to its own caller");
    assert_eq!(r2.len(), 1);
    assert_eq!(r2[0].caller_id, Some(c2), "run 2 charged to its own caller");
}

#[tokio::test]
async fn a_run_paused_and_redriven_by_tick_keeps_its_caller() {
    use crate::Scheduler;
    use orchestrator_core::RunStatus;

    let journal = InMemoryJournal::new();
    let store = Arc::new(InMemorySchedulerStore::new());
    let clock = FakeClock::new(DateTime::<Utc>::from_timestamp(1_000_000, 0).unwrap());
    let (subject, caller) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let auth = caller_auth(subject, caller, vec![requests_limit(100)]);
    let run = RunId(uuid::Uuid::new_v4());

    // Drive 1: the gated gateway pauses the run on the timed gate.
    let gw1 = gated_gateway().await.with_store(RowRecordingStore::new());
    let exec1 = Executor::new(Arc::new(gw1), Arc::new(journal.clone()), "v1")
        .with_clock(clock.clone())
        .with_caller_resolver(Arc::new(MapResolver::one(run, Some(auth.clone()))));
    let sched1 = Scheduler::new(
        store.clone(),
        exec1,
        Arc::new(journal.clone()),
        clock.clone(),
    );
    let o1 = sched1.submit(run, one_model_graph()).await.expect("submit");
    assert!(o1.paused.is_some(), "the run pauses on the timed gate");
    let deadline = store
        .status(run)
        .await
        .unwrap()
        .unwrap()
        .next_wake
        .expect("a timed pause has a next_wake");

    // Drive 2: a fresh, ungated scheduler redrives the wake by tick; the
    // resolver is wired exactly as on drive 1, so the redriven call is
    // charged to the same caller.
    let (gw2, calls2) = recording_gateway().await;
    let store2 = RowRecordingStore::new();
    let gw2 = gw2.with_store(store2.clone());
    let exec2 = Executor::new(Arc::new(gw2), Arc::new(journal.clone()), "v1")
        .with_clock(clock.clone())
        .with_caller_resolver(Arc::new(MapResolver::one(run, Some(auth))));
    let sched2 = Scheduler::new(
        store.clone(),
        exec2,
        Arc::new(journal.clone()),
        clock.clone(),
    );
    clock.set(deadline + chrono::Duration::seconds(1));
    assert_eq!(sched2.tick().await.unwrap(), 1, "the tick redrives it");
    assert_eq!(
        store.status(run).await.unwrap().unwrap().status,
        RunStatus::Completed
    );
    assert_eq!(calls2.lock().unwrap().len(), 1, "one call on the redrive");
    assert_rows_charged_to(&store2.rows(), subject, caller);
}

#[tokio::test]
async fn a_resolver_error_fails_the_node_and_dispatches_nothing() {
    let (gw, store, calls) = usage_scripted_gateway(vec![usage_final("x", 10, 10)]).await;
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let exec = exec_for(gw, journal, Arc::new(FailingResolver));
    let out = exec.run(run, &one_model_graph()).await.expect("drives");
    let (node, reason) = out.failed.expect("the node fails");
    assert_eq!(node.0, "n1");
    assert!(
        reason.contains("no caller on file"),
        "the resolver's reason reaches the node failure: {reason}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0, "nothing was dispatched");
    assert!(store.rows().is_empty(), "no ledger rows");
}

#[tokio::test]
async fn a_capped_callers_agent_loop_fails_closed_at_the_cap() {
    let (subject, caller) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let auth = caller_auth(subject, caller, vec![requests_limit(3)]);
    let script: Vec<ChatResponse> = (0..12).map(|_| usage_tool_call(10, 40)).collect();
    let (gw, store, calls) = usage_scripted_gateway(script).await;
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let exec = exec_for(gw, journal, Arc::new(MapResolver::one(run, Some(auth))))
        .with_registry(tool_agent_registry())
        .with_tools(calc_tools());
    let graph = Graph {
        nodes: vec![agent_node("n1", "a", "keep adding")],
    };
    let out = exec.run(run, &graph).await.expect("drives");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "exactly the cap's worth of provider calls went out"
    );
    let (_node, reason) = out.failed.expect("the loop fails closed");
    assert!(
        reason.to_lowercase().contains("quota"),
        "the node failure is the quota refusal: {reason}"
    );
    let rows = store.rows();
    assert_eq!(rows.len(), 3);
    assert_rows_charged_to(&rows, subject, caller);
}

#[tokio::test]
async fn a_dollar_capped_callers_streamed_agent_loop_stops_at_the_cap() {
    let (subject, caller) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    // $0.10 = 100_000 micro-dollars; each scripted turn charges
    // 10×100 + 100×200 = 21_000.
    let auth = caller_auth(subject, caller, vec![dollar_limit_millis(100)]);
    let script: Vec<ChatResponse> = (0..10).map(|_| usage_tool_call(10, 100)).collect();
    let (gw, store, calls) = usage_scripted_gateway(script).await;
    price_single_chain_with_output_limit(&gw, IN_PER_1K, OUT_PER_1K, 100).await;
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let exec = exec_for(gw, journal, Arc::new(MapResolver::one(run, Some(auth))))
        .with_registry(tool_agent_registry())
        .with_tools(calc_tools())
        .with_agent_streaming(true);
    let graph = Graph {
        nodes: vec![agent_node("n1", "a", "keep adding")],
    };
    let out = exec.run(run, &graph).await.expect("drives");

    let dispatched = calls.load(Ordering::SeqCst);
    assert!(
        (1..10).contains(&dispatched),
        "the loop stopped at the cap after {dispatched} streamed turns, not the script's 10"
    );
    let (_node, reason) = out.failed.expect("the loop stops at the cap");
    assert!(
        reason.to_lowercase().contains("quota"),
        "the stop is the caller's dollar cap: {reason}"
    );
    let rows = store.rows();
    assert_rows_charged_to(&rows, subject, caller);
    let charged: u64 = rows.iter().map(|r| r.charged_usd_micros.unwrap_or(0)).sum();
    assert!(charged > 0, "served turns charged the caller");
    assert!(
        charged <= 100_000,
        "total charged {charged} never exceeds the $0.10 cap"
    );
}

#[tokio::test]
async fn a_run_without_a_caller_is_refused_when_identity_is_required() {
    let (gw, store, calls) = usage_scripted_gateway(vec![usage_final("x", 10, 10)]).await;
    let mut config = caller_caps_chain_config(crate::test_support::FIXTURE_MAX_OUTPUT_TOKENS);
    config.constraints.require_auth = true;
    gw.update_config(config).await;
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    // The resolver answers "no caller" — the gateway must refuse.
    let exec = exec_for(gw, journal, Arc::new(MapResolver::one(run, None)));
    let out = exec.run(run, &one_model_graph()).await.expect("drives");
    let (_node, reason) = out.failed.expect("the node fails");
    assert!(
        reason.contains("authentication required"),
        "the refusal is require_auth's: {reason}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "nothing reached a provider"
    );
    assert!(store.rows().is_empty());
}

#[tokio::test]
async fn a_turns_hold_is_bounded_by_the_callers_cap() {
    let (gw, seen, ests) = window_watching_clamp_gateway(10, 100).await;
    price_single_chain(&gw, IN_PER_1K, OUT_PER_1K).await;
    let store = RowRecordingStore::new();
    let gw = gw.with_store(store);
    let (subject, caller) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    // $0.10 = 100_000 micro-dollars; the model's own ceiling is 1024 output
    // tokens (204_800 micro-dollars at the output price) — the caller's cap
    // is the smaller bound, and it must be the one the turn carries.
    let auth = caller_auth(subject, caller, vec![dollar_limit_millis(100)]);
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let exec = exec_for(gw, journal, Arc::new(MapResolver::one(run, Some(auth))));
    let out = exec.run(run, &one_model_graph()).await.expect("drives");
    assert!(out.failed.is_none() && out.paused.is_none(), "{out:?}");

    let seen = seen.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(seen.len(), 1, "one turn dispatched");
    let est = u64::from(ests.lock().unwrap_or_else(|e| e.into_inner())[0]);
    let affordable = (100_000 - est * IN_MICRO) / OUT_MICRO;
    let expected = affordable.min(u64::from(crate::test_support::FIXTURE_MAX_OUTPUT_TOKENS));
    assert_eq!(
        seen[0],
        Some(u32::try_from(expected).expect("fits")),
        "the turn carries the output the caller's cap affords (est {est})"
    );
    let requested = est * IN_MICRO + u64::from(seen[0].expect("clamped")) * OUT_MICRO;
    assert!(
        requested <= 100_000,
        "the turn's requested hold {requested} fits the caller's cap"
    );
}

#[tokio::test]
async fn the_cap_clamp_never_widens_a_callers_own_max_tokens() {
    let (gw, _store, _calls) = usage_scripted_gateway(vec![]).await;
    price_single_chain(&gw, IN_PER_1K, OUT_PER_1K).await;
    let (subject, caller) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let auth = caller_auth(subject, caller, vec![dollar_limit_millis(100)]);
    let journal = InMemoryJournal::new();
    let run = RunId(uuid::Uuid::new_v4());
    let exec = exec_for(gw, journal, Arc::new(MapResolver::one(run, Some(auth))));

    // A caller who set their own ceiling (7): the cap affords far more, and
    // the stamp must leave the caller's own value exactly as it was.
    let mut request = super::super::support::build_chat_request(
        "c",
        "s",
        vec![Message::text(
            kernel::types::request::MessageRole::User,
            "hi".to_string(),
        )],
        vec![],
    );
    if let Payload::Chat { max_tokens, .. } = &mut request.payload {
        *max_tokens = Some(7);
    }
    let stamped = crate::metering::with_run(run, async { exec.stamp_caller(&request).await })
        .await
        .expect("stamp resolves");
    assert!(stamped.auth.is_some(), "the caller is stamped");
    match &stamped.payload {
        Payload::Chat { max_tokens, .. } => {
            assert_eq!(*max_tokens, Some(7), "the caller's own ceiling stands");
        }
        other => panic!("expected a chat payload, got {other:?}"),
    }
}
