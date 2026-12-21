use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::RwLock;
use uuid::Uuid;

use crate::adapters::AdapterRegistry;
use crate::circuit_breaker::CircuitBreakerManager;
use crate::dispatch::{
    from_chat_response, from_decision_response, from_embed_response, from_image_response,
    from_rerank_response, from_stt_response, from_tts_response, from_video_response,
    to_chat_request, to_decision_request, to_embed_request, to_image_request, to_rerank_request,
    to_stt_request, to_tts_request, to_video_request,
};
use crate::pruning::{Availability, ChainWarning};
use crate::selection::{CallerCredentialScope, ModelSelectionService, SelectionCriteria};
use crate::store::{
    CallStatus, GatewayStore, InferenceCall, Reservation, StoredTrace, UsageTotals,
};
use crate::types::capability::Capability;
use crate::types::config::{FallbackChainConfig, GatewayConfig, MeterUnit, QuotaLimit};
use crate::types::cost::{Cost, TokenUsage};
use crate::types::error::GatewayError;
use crate::types::request::{InferenceRequest, InferenceResponse, StreamEvent};
use crate::types::trace::AttemptStatus;
#[allow(unused_imports)] // glob-imported by engine children and their tests
use chrono::Utc;

mod attribution;
mod consensus;
mod credential;
mod dispatch;
mod execute;
pub(crate) mod exhaustion;
pub mod observe;
mod panel;
pub mod redact;
mod stream;
pub(crate) mod util;
/// The window estimator, re-exported out of the crate for the orchestrator's budget
/// clamp. Its own doc carries why the surface is worth it: the clamp bounds `max_tokens`
/// by [`Gateway::min_serving_context_window`] on this figure, and a SECOND estimator
/// computing "the same" number was a live defect for a day. One function, two callers.
pub use util::estimate_input_tokens_pessimistic;
use util::{call_estimate, estimate_input_tokens, request_input_text, stream_error_code};

/// A shareable snapshot of all three health stores (breaker, cooldown,
/// lockout), exported from one `Gateway` and applied to another (gh#197).
///
/// Applying REPLACES each store's contents with the snapshot's per-store
/// contents. With no sharing wired (`export_health_snapshot` /
/// `apply_health_snapshot` never called) behavior is exactly today's
/// per-process state.
#[derive(Debug, Clone)]
pub struct GatewayHealthSnapshot {
    pub breaker: crate::circuit_breaker::BreakerSnapshot,
    pub cooldown: crate::gates::cooldown::CooldownSnapshot,
    pub lockout: crate::gates::lockout::LockoutSnapshot,
}

/// Core gateway orchestrator.
///
/// Resolves model candidates via [`ModelSelectionService`], walks fallback
/// chains, records attempts, and integrates the circuit breaker.
pub struct Gateway {
    config: Arc<RwLock<GatewayConfig>>,
    pub(crate) adapters: AdapterRegistry,
    circuit_breaker: CircuitBreakerManager,
    /// Optional persistence for recorded calls (burn-rate / quota). `None` ⇒
    /// nothing is recorded and behaviour is exactly as before the AUTH track
    /// — except that quota limits configured WITHOUT a store now fail closed
    /// (construction refuses them on the checked paths, requests refuse them
    /// on the unchecked one; gh#198) instead of never engaging.
    store: Option<Arc<dyn GatewayStore>>,
    /// Optional readiness probe (the local engine's provisioning supervisor).
    /// Consulted only at chain exhaustion to degrade a still-provisioning model
    /// to [`GatewayError::ModelNotReady`]. `None` ⇒ behaviour is byte-identical
    /// to before this seam.
    probe: Option<Arc<dyn kernel::ReadinessProbe>>,
    /// Write-side health recorders fanned out on every attempt outcome
    /// (currently just the circuit breaker sink; more land in later plans).
    recorders: Vec<Arc<dyn crate::gates::HealthRecorder>>,
    /// Router-level connection cooldown read/write state: read side wired into
    /// selection, write side is [`crate::gates::cooldown::ConnectionCooldownSink`]
    /// in `recorders` — both share this one store (see [`Gateway::new`]).
    cooldown: crate::gates::cooldown::ConnectionCooldownStore,
    /// Endpoint model-lockout read/write state: read side wired into selection,
    /// write side is [`crate::gates::lockout::ModelLockoutSink`] in `recorders` —
    /// both share this one store (see [`Gateway::new`]) so the gate skips what
    /// the sink locked.
    model_lockout: crate::gates::lockout::ModelLockoutStore,
    /// Best-effort lockout observers the sink fires into (§5c: the gateway
    /// announces, the caller persists). Registered via [`Gateway::with_observer`]
    /// and shared — one Arc-backed registry — with the
    /// [`crate::gates::lockout::ModelLockoutSink`] in `recorders` (see
    /// [`Gateway::new`]) so a registered observer sees every lock the sink writes.
    lockout_observers: crate::gates::lockout::LockoutBroadcaster,
    /// Best-effort breaker observers the sink fires into (gh#197, mirroring
    /// the lockout observers above). Registered via
    /// [`Gateway::with_breaker_observer`] and shared — one Arc-backed
    /// registry — with the breaker sink in `recorders` so a registered
    /// observer sees every breaker state change the sink writes.
    breaker_observers: crate::circuit_breaker::BreakerBroadcaster,
    /// Best-effort cooldown observers the sink fires into (gh#197, mirroring
    /// the lockout observers). Registered via
    /// [`Gateway::with_cooldown_observer`] and shared — one Arc-backed
    /// registry — with the cooldown sink in `recorders` so a registered
    /// observer sees every cooldown the sink writes.
    cooldown_observers: crate::gates::cooldown::CooldownBroadcaster,
    /// Rolling per-endpoint performance window: read side wired into selection
    /// from Task 7, write side is the `PerformanceRecorder` in `recorders` —
    /// both share this one store, exactly as `cooldown` and `model_lockout` do.
    performance: crate::gates::performance::PerformanceStore,
    /// Execution-trace observers (gh#106): notified on every recorded
    /// `ExecutionTrace` (success and failure). Empty ⇒ no notifications;
    /// the store write in `record_trace` is unchanged. Sink/reporting
    /// surface for dashboards and alerts — see `ExecutionObserver`.
    trace_observers: Vec<std::sync::Arc<dyn crate::engine::observe::ExecutionObserver>>,
    /// Chunk-level stream redactor (gh#208): applied to each yielded chunk's
    /// content at dispatch on the streaming path. `None` ⇒ chunks pass
    /// through verbatim (identity — today's behaviour for every unwired
    /// gateway). See [`crate::engine::redact`] for the chunk-boundary limit.
    stream_redactor: Option<std::sync::Arc<dyn crate::engine::redact::StreamRedactor>>,
    /// Randomness for weighted routing, handed to every selection via
    /// [`Self::selection_service`].
    ///
    /// **Entropy-seeded, so two workers do not make the same first choice.** The
    /// alternative — `ModelSelectionService`'s fixed-seed `DEFAULT_RNG` — gives
    /// every process in the fleet the identical draw sequence, so weighted
    /// routing SYNCHRONISES rather than spreads and "load balancing" sends the
    /// whole fleet at whichever provider won the first draw. Pinned by
    /// `tests::production_selection_never_uses_the_fixed_seed_default`, which
    /// asserts pointer identity against that static rather than comparing
    /// values — two separately-seeded sources with the same seed must still
    /// count as "not the default".
    ///
    /// `Arc` so the source (whose state advances through `&self`) is shared by
    /// every request this gateway serves, rather than restarting per call.
    rng: Arc<crate::random::SplitMix64>,
    /// Minimum live observations before a metric sort trusts a candidate's mean
    /// (see [`crate::resilience::ResilienceConfig::min_samples`]). Read per
    /// request, so unlike the performance store's capacity/window this needs no
    /// rebuild when `with_resilience` changes it.
    resilience_min_samples: u32,
}

/// The subject's limit set and the caller's, as resolved by
/// `Gateway::effective_limits` (gh#241 S16).
type LimitSets = (Vec<QuotaLimit>, Vec<QuotaLimit>);

impl Gateway {
    pub fn new(
        config: GatewayConfig,
        adapters: AdapterRegistry,
        circuit_breaker: CircuitBreakerManager,
    ) -> Self {
        // Built before `recorders` so the gate's read-side field and the sink's
        // write-side handle share the SAME store (Arc-backed `Clone`).
        let cooldown = crate::gates::cooldown::ConnectionCooldownStore::new();
        let model_lockout = crate::gates::lockout::ModelLockoutStore::new();
        // Empty registry the sink fires into (a no-op until `with_observer`
        // registers one). Built here and retained on the `Gateway` so the
        // read/write sides share ONE Arc-backed registry: `with_observer`
        // registers into this handle, and the sink below is handed a clone of
        // the SAME registry — so a registered observer sees every lock the
        // sink writes (§5c: the gateway announces, the caller persists).
        let lockout_observers = crate::gates::lockout::LockoutBroadcaster::new();
        // Empty breaker/cooldown registries (gh#197, mirroring the lockout
        // registry above): no-ops until `with_*_observer` registers one, and
        // shared with the matching sinks so a registered observer sees every
        // state change the sink writes.
        let breaker_observers = crate::circuit_breaker::BreakerBroadcaster::new();
        let cooldown_observers = crate::gates::cooldown::CooldownBroadcaster::new();
        let resilience = crate::resilience::ResilienceConfig::default();
        // Built here so the sink's write handle (in `recorders`) and this
        // read-side field share the SAME Arc-backed store, mirroring
        // `cooldown`/`model_lockout` above. Unlike those two, the store's OWN
        // capacity/window is baked in at construction (no setter), so
        // `with_resilience` must rebuild rather than reuse this store when an
        // operator tunes `perf_samples`/`perf_window`.
        let performance = crate::gates::performance::PerformanceStore::new(
            resilience.perf_samples,
            resilience.perf_window,
        );
        // Built AFTER `model_lockout` so the sink's write handle and the gate's
        // read-side field share the SAME Arc-backed store (the gate skips what
        // the sink locked). The default config reproduces today's constants
        // (30s cooldown, 60s/1h/6h lockout) — `with_resilience` rebuilds this
        // from a tuned config while preserving the same shared handles.
        let recorders = build_recorders(RecorderDeps {
            breaker: &circuit_breaker,
            cooldown: &cooldown,
            model_lockout: &model_lockout,
            lockout_observers: &lockout_observers,
            breaker_observers: &breaker_observers,
            cooldown_observers: &cooldown_observers,
            performance: &performance,
            resilience: &resilience,
        });
        Self {
            config: Arc::new(RwLock::new(config)),
            adapters,
            circuit_breaker,
            store: None,
            probe: None,
            recorders,
            cooldown,
            model_lockout,
            lockout_observers,
            breaker_observers,
            cooldown_observers,
            performance,
            rng: Arc::new(crate::random::SplitMix64::from_entropy()),
            resilience_min_samples: resilience.min_samples,
            trace_observers: Vec::new(),
            stream_redactor: None,
        }
    }

    /// Builds the [`ModelSelectionService`] used by BOTH `execute` and
    /// The [`SelectionCriteria`] for `request` — the ONE construction site for
    /// the three selection entry points (`execute`, stream setup,
    /// [`Self::selected_pricing`]). Was three hand-mirrored builders; a criteria
    /// field added to two and not the third is a silent routing difference
    /// between entry points, and the engine tests pin parity between the first
    /// two already. The probe is the reason the third exists: it must judge the
    /// request exactly as `execute` would, or its answer prices a selection
    /// that was never going to happen.
    pub fn selection_criteria_for(request: &InferenceRequest) -> SelectionCriteria {
        // TWO size estimates over one payload, for two gates that want opposite
        // biases: `input_tokens` is the cost figure the `BudgetGate` prices
        // from, and `input_tokens_pessimistic` is the window figure the
        // `ContextWindowGate` judges fit by. They must not be swapped — the cost
        // one omits tool schemas and divides by 4, so feeding it to the window
        // gate admits exactly the requests that gate exists to catch, and it
        // compiles. Pinned by
        // `tests::the_engine_selects_on_the_pessimistic_estimate_not_the_cost_one`.
        let input_tokens = estimate_input_tokens(&request.payload);
        let input_tokens_pessimistic = estimate_input_tokens_pessimistic(&request.payload);
        // The request's output cap feeds the budget estimate (gh#107): price
        // the output the caller will actually buy, not the model ceiling.
        let max_output_tokens = match &request.payload {
            crate::types::request::Payload::Chat { max_tokens, .. } => *max_tokens,
            _ => None,
        };
        // Feature needs for the capability gate (gh#97/#103): schema-constrained,
        // tool-bearing, or image-bearing requests only admit models that honor them.
        let (needs_structured_output, needs_tool_calling, needs_vision) = match &request.payload {
            crate::types::request::Payload::Chat {
                messages,
                response_format,
                tools,
                ..
            } => {
                use crate::types::request::MediaAttachment;
                let has_image = messages.iter().any(|m| {
                    m.attachments
                        .iter()
                        .any(|a| matches!(a, MediaAttachment::Image { .. }))
                });
                (response_format.is_some(), !tools.is_empty(), has_image)
            }
            _ => (false, false, false),
        };
        SelectionCriteria {
            capability: request.capability.clone(),
            model: request.model.clone(),
            router: request.router.clone(),
            chain: request.chain.clone(),
            budget: request.budget,
            input_tokens: Some(input_tokens),
            input_tokens_pessimistic: Some(input_tokens_pessimistic),
            max_output_tokens,
            needs_structured_output,
            needs_tool_calling,
            needs_vision,
            // One of the TWO sites (with `stream.rs`) where a caller's routing
            // preferences enter selection. `None` here made the whole of
            // SP-ROUTE-1 inert with a green suite — `only`/`ignore` never
            // reached the `RoutingPolicyGate` and no `sort` selected anything.
            // Pinned by `tests::a_requests_routing_preferences_reach_selection`.
            preferences: request.routing.clone(),
            caller_credentials: CallerCredentialScope {
                routers: request.credentials.keys().cloned().collect(),
                policy: request.credential_policy,
            },
        }
    }

    /// `execute_stream` — the single construction site, so Task 9/10's
    /// performance + entropy wiring lands in exactly one place instead of two
    /// copies drifting apart, and so a test can inspect the service this
    /// gateway actually builds (see
    /// `tests::production_selection_never_uses_the_fixed_seed_default`)
    /// without hand-mirroring the construction.
    fn selection_service<'a>(&'a self, config: &'a GatewayConfig) -> ModelSelectionService<'a> {
        ModelSelectionService::new(
            config,
            &self.circuit_breaker,
            &self.cooldown,
            &self.model_lockout,
        )
        // The READ side of the store the `PerformanceRecorder` writes. Without
        // it selection sees the null port, and `sort: latency|throughput` would
        // silently degrade to priority order on every request — the feature
        // compiling and doing nothing. Pinned by
        // `tests::production_selection_reads_the_gateways_live_performance_store`,
        // which moves the LIVE store and requires the route to follow.
        .with_performance(&self.performance, self.resilience_min_samples)
        // Entropy-seeded — see the `rng` field's doc for why the fixed-seed
        // default is a fleet-wide hazard rather than a test detail.
        .with_random(self.rng.as_ref())
    }

    /// Attach a [`GatewayStore`] so each terminal call is persisted (enabling
    /// burn-rate/spend queries and, on the AUTH track, quota enforcement).
    /// Builder-style; without it the gateway records nothing. The CHECKED
    /// counterpart of this split (config validation + the quota/store tie)
    /// is [`Gateway::try_new_with_store`].
    /// Register an [`observe::ExecutionObserver`] notified on every recorded
    /// `ExecutionTrace` (gh#106). Builder-style; empty by default.
    pub fn with_execution_observer(
        mut self,
        observer: Arc<dyn observe::ExecutionObserver>,
    ) -> Self {
        self.trace_observers.push(observer);
        self
    }

    pub fn with_store(mut self, store: Arc<dyn GatewayStore>) -> Self {
        self.store = Some(store);
        self
    }

    /// Wire a chunk-level stream redactor (gh#208): each chunk's content on
    /// the streaming path passes through it at dispatch, immediately before
    /// the event is yielded. Builder-style; without it chunks pass through
    /// verbatim. See [`crate::engine::redact::StreamRedactor`].
    pub fn with_stream_redactor(
        mut self,
        redactor: Arc<dyn crate::engine::redact::StreamRedactor>,
    ) -> Self {
        self.stream_redactor = Some(redactor);
        self
    }

    /// Register a best-effort lockout observer (the caller persists what the
    /// gateway announces). Builder-style; the core never persists (§5c). The
    /// observer is fired on every lock the [`crate::gates::lockout::ModelLockoutSink`]
    /// writes, since both share one Arc-backed registry (see [`Gateway::new`]).
    pub fn with_observer(
        self,
        observer: Arc<dyn crate::gates::lockout::SelectionObserver>,
    ) -> Self {
        self.lockout_observers.register(observer);
        self
    }

    /// Register a best-effort breaker observer (gh#197, mirroring
    /// [`Self::with_observer`]). Builder-style; the core never persists. The
    /// observer is fired on every breaker state change the breaker sink
    /// writes, since both share one Arc-backed registry (see
    /// [`Gateway::new`]).
    pub fn with_breaker_observer(
        self,
        observer: Arc<dyn crate::circuit_breaker::BreakerObserver>,
    ) -> Self {
        self.breaker_observers.register(observer);
        self
    }

    /// Register a best-effort cooldown observer (gh#197, mirroring
    /// [`Self::with_observer`]). Builder-style; the core never persists. The
    /// observer is fired on every cooldown the cooldown sink writes, since
    /// both share one Arc-backed registry (see [`Gateway::new`]).
    pub fn with_cooldown_observer(
        self,
        observer: Arc<dyn crate::gates::cooldown::CooldownObserver>,
    ) -> Self {
        self.cooldown_observers.register(observer);
        self
    }

    /// Tune the health gates (cooldown/lockout durations, eviction cap,
    /// deterministic per-endpoint jitter, and the performance window).
    /// Builder-style; rebuilds the recorder pipeline from `resilience` while
    /// preserving the SAME Arc-backed cooldown/lockout stores/observers/breaker,
    /// so THEIR read-side gates keep reading what their sinks write. Absent ⇒
    /// [`ResilienceConfig::default`] (today's behavior). Construction-time only —
    /// NOT hot-swappable via `update_config` (which carries routing config, not
    /// resilience policy).
    ///
    /// `performance` is the one store this REBUILDS rather than reuses: its
    /// capacity/window are fixed at construction (no setter), so a tuned
    /// `perf_samples`/`perf_window` requires a fresh, empty
    /// `PerformanceStore` — this call therefore discards any samples recorded
    /// before it, unlike the cooldown/lockout stores it leaves untouched.
    ///
    /// [`ResilienceConfig::default`]: crate::resilience::ResilienceConfig::default
    pub fn with_resilience(mut self, resilience: crate::resilience::ResilienceConfig) -> Self {
        self.performance = crate::gates::performance::PerformanceStore::new(
            resilience.perf_samples,
            resilience.perf_window,
        );
        self.recorders = build_recorders(RecorderDeps {
            breaker: &self.circuit_breaker,
            cooldown: &self.cooldown,
            model_lockout: &self.model_lockout,
            lockout_observers: &self.lockout_observers,
            breaker_observers: &self.breaker_observers,
            cooldown_observers: &self.cooldown_observers,
            performance: &self.performance,
            resilience: &resilience,
        });
        // Read per request rather than baked into a sink, so unlike the store
        // above this is a plain replacement with no rebuild.
        self.resilience_min_samples = resilience.min_samples;
        self
    }

    /// Re-seed a persisted lockout on this instance (caller → gateway, §5c).
    /// Tenant scoping is the caller's — this touches only this instance's
    /// in-memory store; the gateway itself persists nothing.
    pub fn apply_lockout(
        &self,
        endpoint: &str,
        reason: crate::gates::lockout::LockReason,
        until: Option<Instant>,
    ) {
        self.model_lockout.set(endpoint, reason, until, 0);
    }

    /// Clear a lockout (caller-driven suspend release / manual override).
    pub fn clear_lockout(&self, endpoint: &str) {
        self.model_lockout.clear(endpoint);
    }

    /// Re-seed a persisted breaker state on this instance (caller → gateway,
    /// gh#197, the breaker analogue of [`Self::apply_lockout`]).
    /// Tenant scoping is the caller's — this touches only this instance's
    /// in-memory store; the gateway itself persists nothing.
    pub fn apply_breaker_state(&self, endpoint: &str, state: crate::circuit_breaker::BreakerState) {
        self.circuit_breaker.set_breaker_state(endpoint, state);
    }

    /// Remove a single endpoint's breaker state, resetting it to the default
    /// `Closed` (gh#197, the breaker analogue of [`Self::clear_lockout`]).
    pub fn clear_breaker_state(&self, endpoint: &str) {
        self.circuit_breaker.reset(endpoint);
    }

    /// Re-seed a persisted connection cooldown on this instance (caller →
    /// gateway, gh#197, the cooldown analogue of [`Self::apply_lockout`]).
    /// Tenant scoping is the caller's — this touches only this instance's
    /// in-memory store; the gateway itself persists nothing.
    pub fn apply_cooldown(&self, router: &str, until: Instant) {
        self.cooldown.start(router, until);
    }

    /// Clear a cooldown (caller-driven release / manual override, the
    /// cooldown analogue of [`Self::clear_lockout`]).
    pub fn clear_cooldown(&self, router: &str) {
        self.cooldown.clear(router);
    }

    /// Export a snapshot of the breaker state (gh#197). Apply it to a fresh
    /// instance via [`Self::apply_breaker_snapshot`] to share health state
    /// across `Gateway` instances.
    pub fn export_breaker_snapshot(&self) -> crate::circuit_breaker::BreakerSnapshot {
        self.circuit_breaker.export_snapshot()
    }

    /// Replace this instance's breaker state with `snapshot`'s contents
    /// (gh#197). Pure write of the existing map; the circuit logic is
    /// untouched.
    pub fn apply_breaker_snapshot(&self, snapshot: crate::circuit_breaker::BreakerSnapshot) {
        self.circuit_breaker.apply_snapshot(snapshot);
    }

    /// Export a snapshot of the cooldown state (gh#197). Apply it to a fresh
    /// instance via [`Self::apply_cooldown_snapshot`] to share health state
    /// across `Gateway` instances.
    pub fn export_cooldown_snapshot(&self) -> crate::gates::cooldown::CooldownSnapshot {
        self.cooldown.export_snapshot()
    }

    /// Replace this instance's cooldown state with `snapshot`'s contents
    /// (gh#197). Pure write of the existing map; cooldown behavior is
    /// untouched.
    pub fn apply_cooldown_snapshot(&self, snapshot: crate::gates::cooldown::CooldownSnapshot) {
        self.cooldown.apply_snapshot(snapshot);
    }

    /// Export a snapshot of the lockout state (gh#197). Apply it to a fresh
    /// instance via [`Self::apply_lockout_snapshot`] to share health state
    /// across `Gateway` instances.
    pub fn export_lockout_snapshot(&self) -> crate::gates::lockout::LockoutSnapshot {
        self.model_lockout.export_snapshot()
    }

    /// Replace this instance's lockout state with `snapshot`'s contents
    /// (gh#197). Pure write of the existing map; lockout thresholds, policy,
    /// and escalation logic are untouched.
    pub fn apply_lockout_snapshot(&self, snapshot: crate::gates::lockout::LockoutSnapshot) {
        self.model_lockout.apply_snapshot(snapshot);
    }

    /// Export a snapshot of all three health stores (breaker, cooldown,
    /// lockout) in one call (gh#197). Apply it to a fresh instance via
    /// [`Self::apply_health_snapshot`] to share health state across `Gateway`
    /// instances in a single round trip.
    pub fn export_health_snapshot(&self) -> GatewayHealthSnapshot {
        GatewayHealthSnapshot {
            breaker: self.export_breaker_snapshot(),
            cooldown: self.export_cooldown_snapshot(),
            lockout: self.export_lockout_snapshot(),
        }
    }

    /// Replace this instance's breaker, cooldown, and lockout state with
    /// `snapshot`'s contents (gh#197). Pure writes of the existing maps; no
    /// gate logic is changed.
    pub fn apply_health_snapshot(&self, snapshot: GatewayHealthSnapshot) {
        self.apply_breaker_snapshot(snapshot.breaker);
        self.apply_cooldown_snapshot(snapshot.cooldown);
        self.apply_lockout_snapshot(snapshot.lockout);
    }

    /// The smallest `context_window` among a chain's models (read-only; folds the
    /// chain's `ChainEntry`s against the model table). `None` if the chain is
    /// unknown or has no resolvable models.
    ///
    /// **It has NO production caller, and that is the point of the sibling below.** Its
    /// last one was the SP-DATA-5 budget clamp (`executor/dispatch.rs`), which subtracted
    /// its input estimate from this figure to get a `max_tokens` ceiling respecting
    /// `prompt + max_tokens <= context_window`. That bound was safe and far too strong:
    /// on a `[128k, 8k]` chain a 20k prompt gave `8192 − 20000`, saturated to 0, fell
    /// under `MIN_OUTPUT_TOKENS`, and the run was refused inside the orchestrator BEFORE
    /// `Gateway::execute` — so [`gates::context_window::ContextWindowGate`], which would
    /// have admitted the 128k entry, never ran. The clamp now takes
    /// [`Self::min_serving_context_window`] instead.
    ///
    /// [`gates::context_window::ContextWindowGate`]: crate::gates::context_window::ContextWindowGate
    ///
    /// **It is NOT how a candidate's window is judged, and this doc said the opposite
    /// until SP-7a's review.** It read "used by the agent runtime to budget a prompt to
    /// the model it might fall over to — selection is untouched": both halves are now
    /// false. SP-7a deleted the agent runtime's pre-dispatch check (this accessor is
    /// exactly the chain-minimum guess that slice exists to stop trusting), and selection
    /// is emphatically no longer untouched — the gate asks the window question per
    /// CANDIDATE, which is the only place it has a correct answer. Reach for the gate.
    ///
    /// **Why it is still here with nothing calling it**, stated so the next reader does
    /// not have to re-derive it: it is a `pub` read accessor on a library type, deleting
    /// it is a breaking change to that surface for no gain, and it is the contrast the
    /// sibling's argument is made against — its own test pins the chain-minimum answer, so
    /// the suite holds both numbers for one chain and the difference between the two folds
    /// stays legible. (What catches a CLAMP reverting to this fold is not that test but
    /// `a_budgeted_run_serves_a_prompt_only_the_larger_model_can_hold` in the
    /// orchestrator, which is where the consequence lives.) If a third accessor ever wants
    /// this fold, that is the moment to reconsider; a new caller reaching for it should
    /// read [`Self::min_serving_context_window`] first and say why the weaker bound is
    /// right.
    pub async fn min_context_window(&self, chain: &str) -> Option<u32> {
        let cfg = self.config.read().await;
        let chain = cfg.chains.get(chain)?;
        chain
            .models
            .iter()
            .filter_map(|entry| cfg.models.get(&entry.model))
            .map(|m| m.context_window)
            .min()
    }

    /// The smallest `context_window` among a chain's models that can **hold `est`** —
    /// i.e. the minimum over `{ m in chain : m.context_window >= est }`. `None` when no
    /// entry qualifies, and `None` if the chain is unknown or has no resolvable models.
    ///
    /// [`Self::min_context_window`] with one filter, and the filter is the whole slice.
    ///
    /// **One production caller: the SP-DATA-5 budget clamp** (`executor/dispatch.rs`),
    /// which subtracts `est` from this to bound `max_tokens` so the provider's
    /// `prompt + max_tokens <= context_window` rule holds. The clamp sets `max_tokens`
    /// BEFORE selection, so it must pick a value safe for whichever candidate wins
    /// without knowing which — and the set above is exactly the set
    /// [`gates::context_window::ContextWindowGate`] admits.
    ///
    /// [`gates::context_window::ContextWindowGate`]: crate::gates::context_window::ContextWindowGate
    ///
    /// # Why the bound is sound
    ///
    /// Let `S = { m in chain : m.context_window >= est }`, **for the one `est` the caller
    /// and the gate share** — see the section below, which is not a caveat but the
    /// premise every bullet here rests on.
    ///
    /// - Selection can only return a member of `S` — the gate skips every non-member,
    ///   on that same `est`.
    /// - This returns `min { m.context_window : m in S }`.
    /// - Every `m in S` has `m.context_window >= min(S)`, so bounding output by
    ///   `min(S) − est` leaves at least that much room in EVERY admissible candidate,
    ///   including the one that wins.
    /// - Every member satisfies `context_window >= est`, so `min(S) − est >= 0`. The
    ///   saturation that produced the original defect — `8192 − 20000 → 0`, under the
    ///   output floor, refused — cannot occur.
    ///
    /// `S` empty ⇒ `None` ⇒ the caller contributes no window bound at all, and selection
    /// will admit nothing, so the request is refused by the gate with per-candidate
    /// diagnostics rather than by an upstream guess. That handover is deliberate: two
    /// components refusing one condition in two vocabularies means the one that fires
    /// first is the one that misdirects.
    ///
    /// # The premise: ONE `est`, and it shipped violated
    ///
    /// Every bullet above says `est`, and for a day the two halves computed two different
    /// numbers. The clamp had its own estimator (`dispatch::est_input_tokens`) applying
    /// `ceil` per string and summing over CHARACTERS; the gate judged on
    /// [`crate::estimate_input_tokens_pessimistic`], summing BYTES and applying `ceil`
    /// once. On ASCII `Σ ceil(Lᵢ/3) >= ceil(Σ Lᵢ/3)`, so the clamp's figure was the
    /// LARGER one and `S_clamp` a strict SUBSET of the set selection drew from — which
    /// falsifies the first bullet outright and, with it, the `S`-empty handover ("nothing
    /// can serve it" was decided on a number the gate did not use). Both reachable
    /// consequences ended at a provider 400 on a budgeted run: an empty `S_clamp` against
    /// a non-empty `S_gate` dropped the window term entirely, and a `S_clamp` missing the
    /// small candidate bound by a big model's window and sent it to the small one.
    ///
    /// It is closed structurally rather than by agreement: the clamp calls the gate's own
    /// estimator, on the very `Payload` it is about to dispatch, so `est_clamp` and
    /// `est_gate` are one value and cannot drift. That is what the `pub` on
    /// [`crate::estimate_input_tokens_pessimistic`] is for, and it is why aligning the two
    /// formulas by hand was rejected — the drift ran the OTHER way on multi-byte text
    /// (bytes here, chars there), so neither figure bounded the other and no slack
    /// constant could have covered it. Pinned across the crate boundary by the
    /// orchestrator's `the_clamp_bounds_max_tokens_by_the_estimate_the_gate_will_judge_by`
    /// and `the_serving_window_bound_is_safe_for_the_smallest_candidate_the_gate_admits`.
    ///
    /// # The coupling that remains, stated plainly
    ///
    /// Soundness still depends on the gate being REGISTERED. Remove it and this bound
    /// could name a window belonging to a model selection would then return without it
    /// fitting. That is a real dependency between two crates, and it is why "bound by the
    /// chain's LARGEST window" — the other one-call change that fixes the reported
    /// symptom — was rejected: this version degrades to OVER-bounding if the coupling
    /// breaks, because `min(S) >= min(chain)`, where the largest would under-bound and
    /// send a big model's `max_tokens` to a small one.
    ///
    /// The boundary is `>=`, mirroring the gate's `est > window` skip exactly. A request
    /// of precisely `window` tokens is held by that model, so it belongs to `S`; the two
    /// must agree on the edge or the set this reasons over stops being the set selection
    /// draws from.
    ///
    /// **The one degenerate case, stated so it is not mistaken for a guarantee.** For any
    /// `est > 0` a mis-configured `context_window: 0` entry is simply filtered out and no
    /// longer drags the caller's bound down — a genuine improvement over the plain `min`,
    /// which such an entry poisoned for every request on the chain. At `est == 0` (an
    /// empty prompt) that entry qualifies, `0 >= 0`, and the bound is `Some(0)` again.
    /// Not special-cased here: `collect_validation_errors`' Rule 6 rejects a zero
    /// `context_window` outright, so this is narrowed to the documented unchecked
    /// `Gateway::new` / `update_config` path rather than defended against per reader.
    ///
    /// Bounding by the SELECTED candidate instead — strictly more precise than any
    /// chain-wide fold — remains the clamp spec's §8 item. It needs the run's budget
    /// plumbed into the gateway, across a boundary the two crates keep clean.
    pub async fn min_serving_context_window(&self, chain: &str, est: u32) -> Option<u32> {
        let cfg = self.config.read().await;
        let chain = cfg.chains.get(chain)?;
        chain
            .models
            .iter()
            .filter_map(|entry| cfg.models.get(&entry.model))
            .map(|m| m.context_window)
            .filter(|window| *window >= est)
            .min()
    }

    /// The LARGEST `context_window` among a chain's models. `None` if the chain is unknown or
    /// has no resolvable models.
    ///
    /// The SP-7b context budget's target, and the fold is `max` for a reason worth stating
    /// because every sibling accessor here folds `min`. Those bound a value that must be safe
    /// for whichever candidate selection eventually returns, so they take the worst case. This
    /// one answers a different question — "how much prompt could ANY model on this chain hold?"
    /// — and shrinking a prompt to that figure is the LEAST cutting that still fits somebody.
    ///
    /// Safe despite being the most permissive fold, because it does not decide admission:
    /// [`gates::context_window::ContextWindowGate`] still asks per candidate afterwards, so a
    /// prompt budgeted to 128k on a `[128k, 8k]` chain simply gets the 8k entry skipped and
    /// lands on the 128k one — which is exactly SP-7a's designed behaviour. This is NOT the
    /// "bound by the chain's largest" alternative the SP-7a follow-on spec rejected for the
    /// CLAMP (§3): that one was rejected because `max_tokens` must be safe for the SELECTED
    /// candidate and nothing re-checks it after selection, so a `max` fold there would hand a
    /// big model's output allowance to a small one. Here the input is being shrunk so that at
    /// least one candidate can hold it, and the per-candidate check still runs.
    ///
    /// [`gates::context_window::ContextWindowGate`]: crate::gates::context_window::ContextWindowGate
    pub async fn max_context_window(&self, chain: &str) -> Option<u32> {
        let cfg = self.config.read().await;
        let chain = cfg.chains.get(chain)?;
        chain
            .models
            .iter()
            .filter_map(|entry| cfg.models.get(&entry.model))
            .map(|m| m.context_window)
            .max()
    }

    /// The smallest `max_output_tokens` among a chain's models (read-only; the output
    /// twin of [`Self::min_context_window`], folded the same way). `None` if the chain
    /// is unknown or has no resolvable models.
    ///
    /// Added for the SP-DATA-5 budget clamp, which sets `max_tokens` on a budgeted
    /// request from what the remaining budget affords. That number is a BUDGET figure
    /// and knows nothing about the model: with a whole-run cap of 100k it can easily
    /// exceed a model's own output limit, and the providers do not treat that kindly —
    /// Anthropic rejects a `max_tokens` above the model's maximum with a 400, and the
    /// adapters in this repo forward the value verbatim
    /// (`cloud-providers/src/anthropic/mod.rs`, `gemini.rs`, `bedrock/mod.rs`,
    /// `openai_compat/mod.rs`). So the clamp bounds itself by this before emitting.
    ///
    /// `min` over the chain rather than the selected model's own figure, for exactly the
    /// reason [`Self::min_serving_context_window`] takes a `min`: the caller sets
    /// `max_tokens` before selection, a request that fails over lands on a DIFFERENT
    /// entry, and a value the fallback model would reject turns a survivable failover
    /// into a hard 400. The smallest limit in the chain is the only one safe for every
    /// entry in it.
    ///
    /// **But it is a `min` over the WHOLE chain, where its window sibling folds over a
    /// SUBSET, and that asymmetry is forced rather than chosen.** The serving-window bound
    /// can narrow to `{ m : m.context_window >= est }` only because
    /// [`gates::context_window::ContextWindowGate`] skips exactly the complement on
    /// exactly that `est` — so the fold and selection reason over one set. There is no
    /// counterpart gate for the output limit: nothing skips a candidate for declaring a
    /// small `max_output_tokens`, so every entry stays reachable and the plain chain
    /// minimum is the only fold safe for all of them. Adding a filter here without adding
    /// the gate that justifies it would send a value the surviving entries reject.
    ///
    /// [`gates::context_window::ContextWindowGate`]: crate::gates::context_window::ContextWindowGate
    ///
    /// (This paragraph named `min_context_window` until the serving-window follow-on. That
    /// accessor is still the plain chain fold and still `pub`, but it has no production
    /// caller: the clamp's window term is the serving one now, so citing it here pointed a
    /// reader at the shape the clamp had stopped using.)
    ///
    /// **The cost of that `min` on a HETEROGENEOUS chain, stated plainly.** A budgeted
    /// run on `[gpt-4o 16384, small-fallback 4096]` has its replies capped at 4096 on the
    /// PRIMARY, from the very first call and however much budget remains — while the same
    /// run unbudgeted sends `max_tokens: None` and, on an `openai_compat` router, gets the
    /// selected model's own 16384. So this is a narrowing that is independent of how near
    /// the cap the run is, which is a different effect from the clamp's "replies get
    /// shorter as the budget runs down". Visible rather than silent (the clamp emits a
    /// `tracing::info!` naming both bounds), and recorded in the clamp design's §6. The
    /// alternative — bounding by the SELECTED model after selection — needs the clamp to
    /// move downstream of the selector and is §8 work.
    ///
    /// **`Some(0)` is possible and is a config bug, not a limit.** One entry with
    /// `max_output_tokens: 0` makes the whole chain's ceiling zero, and the budget clamp
    /// would then emit `max_tokens: Some(0)` — "generate nothing" — on every budgeted
    /// `Chat` call. `collect_validation_errors` rejects such a model, so it cannot arrive
    /// through `GatewayBuilder::build`, `Gateway::try_new` or `try_update_config`; the
    /// unchecked `Gateway::new` / `update_config` pair validate nothing by their own
    /// documented design, so this is narrowed rather than made unrepresentable.
    ///
    /// Selection, gates and `execute` are untouched — this is a read of the same config
    /// table they read.
    pub async fn min_max_output_tokens(&self, chain: &str) -> Option<u32> {
        let cfg = self.config.read().await;
        let chain = cfg.chains.get(chain)?;
        chain
            .models
            .iter()
            .filter_map(|entry| cfg.models.get(&entry.model))
            .map(|m| m.max_output_tokens)
            .min()
    }

    /// The WORST-CASE price of a chain: the component-wise maximum of every entry's
    /// [`ModelPricing`](kernel::types::config::ModelPricing) — the largest
    /// `input_per_1k`, the largest `output_per_1k`, and the largest `per_request` fee.
    ///
    /// Added for the AG-12 money clamp in the orchestrator, which must turn a run's
    /// remaining micro-dollars into a `max_tokens` BEFORE selection, exactly as the
    /// SP-DATA-5 token clamp does, and so cannot know which entry will serve. A bound
    /// computed from the most expensive price on every axis is safe for whichever entry
    /// wins — the same argument [`Self::min_max_output_tokens`] makes with its `min`.
    /// The axes are maximised independently, so the composite may be dearer than any
    /// single entry; that only biases the clamp toward asking for less.
    ///
    /// AG-8 #155: the orchestrator's money clamp no longer calls this — it
    /// probes [`Self::selected_pricing`] and prices at the serving model. Kept
    /// (public API, conservative bound for callers that want one).
    ///
    /// **`None` when ANY resolvable entry has `pricing: None`**, as well as for an
    /// unknown chain or one with no resolvable models. `pricing: None` means "free" to
    /// routing (it sorts first under `sort: price`), but to a money cap it means
    /// "unmeasured": the gateway reports no `actual_cost` for such a call, so the cap
    /// could not see what it spent. The caller fails closed on `None`; a genuinely free
    /// model declares an explicit zero price, which this returns as `Some`.
    pub async fn worst_case_pricing(
        &self,
        chain: &str,
    ) -> Option<kernel::types::config::ModelPricing> {
        let cfg = self.config.read().await;
        let chain = cfg.chains.get(chain)?;
        let mut worst: Option<kernel::types::config::ModelPricing> = None;
        for model in chain
            .models
            .iter()
            .filter_map(|entry| cfg.models.get(&entry.model))
        {
            // One unpriced entry ⇒ the whole chain is unpriced (see the doc above).
            let p = model.pricing.as_ref()?;
            worst = Some(match worst {
                None => p.clone(),
                Some(w) => kernel::types::config::ModelPricing {
                    input_per_1k: w.input_per_1k.max(p.input_per_1k),
                    output_per_1k: w.output_per_1k.max(p.output_per_1k),
                    per_request: match (w.per_request, p.per_request) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (a, b) => a.or(b),
                    },
                    cached_input_per_1k: match (w.cached_input_per_1k, p.cached_input_per_1k) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (a, b) => a.or(b),
                    },
                    cache_write_per_1k: match (w.cache_write_per_1k, p.cache_write_per_1k) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (a, b) => a.or(b),
                    },
                },
            });
        }
        worst
    }

    /// AG-8 #155: the price of the model that would serve `request` — the
    /// selected candidate's own
    /// [`ModelPricing`](kernel::types::config::ModelPricing), as opposed to
    /// [`Self::worst_case_pricing`]'s chain-wide maximum. Lets a pre-selection
    /// clamp convert a budget at the price the call will actually pay.
    ///
    /// Runs the same admission + strategy `execute` runs
    /// ([`Self::selection_criteria_for`]) on the request AS GIVEN — so the
    /// caller probes BEFORE clamping, on the unclamped request. Two honest
    /// races, both bounded: health/cooldown state read here can change between
    /// the probe and the real dispatch (the pick moves and the price goes with
    /// it), and a failover that lands on a dearer entry overshoots the clamp by
    /// the price spread. A composite worst case cannot move either way; this
    /// trades that absolute bound for the tighter one.
    ///
    /// **`None` when the selection would serve an unpriced model** (same
    /// fail-closed shape as [`Self::worst_case_pricing`]: `pricing: None` is
    /// unmeasured spend) and when nothing would serve at all (unknown chain,
    /// no candidates — the call itself will report why).
    pub async fn selected_pricing(
        &self,
        request: &InferenceRequest,
    ) -> Option<kernel::types::config::ModelPricing> {
        let config = self.config.read().await;
        let criteria = Self::selection_criteria_for(request);
        let result = self.selection_service(&config).select(&criteria);
        result.selected.and_then(|s| s.model_config.pricing)
    }

    /// Attach a readiness probe (the local engine's provisioning supervisor).
    /// Builder-style, mirroring [`Self::with_store`]. When set, chain exhaustion
    /// consults the probe and degrades a still-provisioning candidate to a
    /// terminal [`GatewayError::ModelNotReady`] instead of the generic
    /// `AllAttemptsFailed`; the selection algorithm is otherwise untouched.
    pub fn with_readiness(mut self, probe: Arc<dyn kernel::ReadinessProbe>) -> Self {
        self.probe = Some(probe);
        self
    }

    /// Prune permanently-unavailable candidates from the live config's chains
    /// and return the dropped-and-why report. Write-locks the config, applies
    /// [`crate::pruning::prune_unavailable`], and returns the warnings. The
    /// `judge` encodes availability the library can't see from config alone
    /// (e.g. "cloud router has no API key"); disabled/unknown routers and
    /// unknown models are dropped without it. Provisioning (`Pending`)
    /// candidates are kept.
    pub async fn prune_unavailable(
        &self,
        judge: impl Fn(&str, &str) -> Availability,
    ) -> Vec<ChainWarning> {
        let mut cfg = self.config.write().await;
        crate::pruning::prune_unavailable(&mut cfg, judge)
    }

    /// Best-effort persist a recorded call. Metering must never take down the
    /// hot path, so a store error is logged and swallowed. No-op without a store.
    ///
    /// The call is taken by REFERENCE so the caller can keep it: `execute` writes
    /// the call's trace after its walk, and the trace names this row
    /// ([`Self::record_trace`]).
    /// Persist one ledger row; `true` when the store accepted it
    /// (gh#241 S13) — the caller settles the reservation from this:
    /// accepted → commit, refused → leave the hold to expire. No
    /// store attached counts as accepted (no reservation exists then
    /// either, so nothing is left dangling).
    async fn record_call(&self, call: &InferenceCall) -> bool {
        match &self.store {
            None => true,
            Some(store) => store.insert_inference_call(call).await.is_ok(),
        }
    }

    /// Best-effort persist a call's execution trace, linked to its ledger row by
    /// [`StoredTrace::inference_call_id`].
    ///
    /// Same stance as [`Self::record_call`] — a store error is logged and
    /// swallowed, because observability must not fail the call it describes, and
    /// no store means no write, so every store-less configuration is unchanged.
    /// Deliberately without a budget of its own: `record_call` on this path has
    /// none, and a second timeout policy for the same class of write would be a
    /// rule nobody asked for. The number to watch is `execution_traces`' size (one
    /// object per call), not this write's latency.
    async fn record_trace(&self, trace: StoredTrace) {
        // Observer surface first (gh#106): sinks for dashboards/alerts see
        // the trace whether or not a store is configured.
        for observer in &self.trace_observers {
            observer.on_trace(&trace.trace);
        }
        #[cfg(feature = "metrics")]
        {
            metrics::counter!("gateway.calls").increment(1);
            if trace.trace.status == crate::types::trace::TraceStatus::Success {
                metrics::counter!("gateway.calls.success").increment(1);
            } else {
                metrics::counter!("gateway.calls.failed").increment(1);
            }
            // Labelled series (gh#204) — emitted from the trace, beside the
            // unlabelled counters above. Labels carry no secrets (router/model
            // ids only) and are bounded by the gateway config, so cardinality
            // is one series per configured endpoint.
            for attempt in &trace.trace.attempts {
                let status = match attempt.status {
                    AttemptStatus::Success => "success",
                    AttemptStatus::Failed => "failed",
                };
                metrics::counter!(
                    "gateway.attempts",
                    "router" => attempt.adapter.clone(),
                    "model" => attempt.model.clone(),
                    "status" => status
                )
                .increment(1);
                metrics::histogram!(
                    "gateway.attempt_latency_ms",
                    "router" => attempt.adapter.clone(),
                    "model" => attempt.model.clone(),
                    "status" => status
                )
                .record(attempt.duration_ms as f64);
                if let Some(usage) = &attempt.tokens {
                    metrics::counter!(
                        "gateway.tokens_total",
                        "router" => attempt.adapter.clone(),
                        "model" => attempt.model.clone(),
                        "kind" => "input"
                    )
                    .increment(u64::from(usage.input_tokens));
                    metrics::counter!(
                        "gateway.tokens_total",
                        "router" => attempt.adapter.clone(),
                        "model" => attempt.model.clone(),
                        "kind" => "output"
                    )
                    .increment(u64::from(usage.output_tokens));
                    metrics::counter!(
                        "gateway.tokens_total",
                        "router" => attempt.adapter.clone(),
                        "model" => attempt.model.clone(),
                        "kind" => "total"
                    )
                    .increment(u64::from(usage.total_tokens));
                }
                // Dollars are fractional but `metrics` counters are u64, so
                // cost counts micro-dollars (`cost * 1e6`, rounded).
                if let Some(cost) = attempt.cost {
                    metrics::counter!(
                        "gateway.cost_micro_usd_total",
                        "router" => attempt.adapter.clone(),
                        "model" => attempt.model.clone()
                    )
                    .increment((cost * 1_000_000.0).round() as u64);
                }
                if attempt.fallback_triggered {
                    metrics::counter!(
                        "gateway.fallbacks",
                        "router" => attempt.adapter.clone(),
                        "model" => attempt.model.clone()
                    )
                    .increment(1);
                }
            }
            for skipped in &trace.trace.skipped {
                metrics::counter!(
                    "gateway.gates.decisions",
                    "gate" => Self::gate_label(&skipped.reason),
                    "router" => skipped.router.clone(),
                    "model" => skipped.model.clone()
                )
                .increment(1);
            }
        }
        if let Some(store) = &self.store
            && let Err(e) = store.insert_execution_trace(&trace).await
        {
            tracing::warn!(error = %e, "failed to record execution trace (metering is best-effort)");
        }
    }

    /// Map a rendered skip reason back to the gate that refused the
    /// candidate (gh#204). The rendered strings are `SkipReason`'s
    /// `Display` forms (`skip_reason.rs`), so this matches on their stable
    /// prefixes; every structural skip (misconfig / wrong capability /
    /// caller policy) folds into `structural`.
    #[cfg(feature = "metrics")]
    fn gate_label(reason: &str) -> &'static str {
        if reason.starts_with("circuit breaker") {
            "circuit_breaker"
        } else if reason.starts_with("router cooling") {
            "cooldown"
        } else if reason.starts_with("model locked out") {
            "lockout"
        } else if reason.starts_with("over budget") || reason.starts_with("model has no pricing") {
            "budget"
        } else if reason.starts_with("estimated ") {
            "context_window"
        } else {
            "structural"
        }
    }

    /// Pre-flight subscription-quota reservation (AUTH, gh#198). Resolves the
    /// request's tier constraints into effective limits and atomically holds
    /// this call's pre-call deltas against every one of them via
    /// [`GatewayStore::reserve`], refusing the call with
    /// [`GatewayError::QuotaExceeded`] BEFORE any provider is contacted when
    /// a limit would be crossed. The caller ends the returned reservation
    /// with `commit` (its row recorded) or `release` (nothing recorded).
    ///
    /// No-op (`Ok(None)`) when there is no `request.auth`, no matching tier
    /// constraints, or no limits — so unauthenticated callers and
    /// unconfigured tiers behave exactly as before (quota is per-subject;
    /// a subject-less request has nothing to charge). FAILS CLOSED instead
    /// of passing silently when limits ARE configured but no store is
    /// attached: such a gateway can never enforce its own declared hard
    /// limits, and the checked constructors refuse to build it
    /// ([`Gateway::try_new_with_store`]) — the unchecked `Gateway::new`
    /// path reaches here instead, and must fail loudly rather than serve
    /// unenforced (gh#198). `OutputTokens`/`CostUsdMillis` have no pre-call
    /// estimate (delta 0), so those caps engage once the recorded usage
    /// already crosses the line — unchanged from the soft check.
    async fn reserve_quota(
        &self,
        config: &GatewayConfig,
        request: &InferenceRequest,
        input_tokens: u32,
        attemptable: &[crate::selection::SelectedModel],
    ) -> Result<Vec<Reservation>, GatewayError> {
        let Some(auth) = &request.auth else {
            return Ok(Vec::new());
        };
        let Some((subject_limits, caller_limits)) = self.preflight_limits(config, request)? else {
            return Ok(Vec::new());
        };
        let store = self.store.as_ref().expect("preflight_limits checked");

        // The dollar hold (gh#241 S14): when a dollar limit is in
        // effect — subject OR caller — this call reserves the DEAREST
        // attemptable candidate's hold before dispatch — the walk may
        // land on any of them. Computed only when a dollar limit
        // applies, so non-dollar paths pay nothing. Settlement (S13)
        // frees the unused part when the row lands at actuals.
        let any_dollar = subject_limits
            .iter()
            .chain(caller_limits.iter())
            .any(|l| l.unit == MeterUnit::CostUsdMillis);
        let hold_micros = if any_dollar {
            let max_output = match &request.payload {
                crate::types::request::Payload::Chat { max_tokens, .. } => *max_tokens,
                _ => None,
            };
            util::hold_cost_micros(
                attemptable,
                util::estimate_input_tokens_pessimistic(&request.payload),
                max_output,
            )
        } else {
            0
        };

        // One pre-call delta per limit; the store's `reserve` checks
        // each set atomically (a hold for impls that override it, the
        // soft read-then-check for those that don't). Subject set
        // first, then the caller's set against the caller's own key
        // (gh#241 S16): a caller refusal releases the subject hold
        // taken moments before, so a refused call holds nothing.
        let deltas_for = |limits: &[QuotaLimit]| {
            limits
                .iter()
                .map(|l| {
                    (
                        l.unit,
                        l.window,
                        call_estimate(l.unit, input_tokens, hold_micros),
                    )
                })
                .collect::<Vec<_>>()
        };
        let mut reservations = Vec::new();
        if !subject_limits.is_empty() {
            let deltas = deltas_for(&subject_limits);
            reservations.push(
                store
                    .reserve(auth.subject_id, &deltas, &subject_limits)
                    .await?,
            );
        }
        if !caller_limits.is_empty() {
            let caller = auth.caller.as_ref().expect("caller limits imply a caller");
            let deltas = deltas_for(&caller_limits);
            match store.reserve(caller.id, &deltas, &caller_limits).await {
                Ok(r) => reservations.push(r),
                Err(e) => {
                    for r in &reservations {
                        release_quota(&self.store, &Some(r.clone())).await;
                    }
                    return Err(e);
                }
            }
        }
        Ok(reservations)
    }

    /// The limits that apply to `request` (gh#241 S12/S16): the
    /// subject's set — the named tier's quota (else the default
    /// tier's) plus this capability's overrides — and the caller's
    /// own set when the auth carries per-caller caps. Pure — no
    /// store, no refusal — so every consumer reads the same sets.
    /// Either set is empty when it does not apply (no auth, no
    /// matching tier, no caller).
    fn effective_limits(config: &GatewayConfig, request: &InferenceRequest) -> LimitSets {
        let caller_limits = request
            .auth
            .as_ref()
            .and_then(|a| a.caller.as_ref())
            .map(|c| c.limits.clone())
            .unwrap_or_default();
        let subject_limits = {
            let Some(auth) = &request.auth else {
                return (Vec::new(), caller_limits);
            };
            let constraints = auth
                .tier
                .as_deref()
                .and_then(|t| config.constraints.tiers.get(t))
                .or(config.constraints.default.as_ref());
            let Some(constraints) = constraints else {
                return (Vec::new(), caller_limits);
            };
            let mut limits: Vec<QuotaLimit> = constraints.quota.clone();
            if let Some(extra) = constraints.per_capability.get(&request.capability) {
                limits.extend(extra.iter().cloned());
            }
            limits
        };
        (subject_limits, caller_limits)
    }

    /// Withhold unpriced candidates under a dollar cap (gh#241 S14):
    /// a candidate with no pricing has no computable hold, so a
    /// dollar-capped call must not start on it — it moves to
    /// `skipped` with `UnpricedUnderCostCap` (gated
    /// `Terminal(DeclarePricing)`), priced candidates stay in order,
    /// and the selection decision is left exactly as produced. No
    /// dollar limit in effect → no-op: unpriced chains keep serving
    /// under requests/token caps.
    fn withhold_unpriced(
        result: &mut crate::selection::SelectionResult,
        config: &GatewayConfig,
        request: &InferenceRequest,
    ) {
        let (subject_limits, caller_limits) = Self::effective_limits(config, request);
        if !subject_limits
            .iter()
            .chain(caller_limits.iter())
            .any(|l| l.unit == MeterUnit::CostUsdMillis)
        {
            return;
        }
        let mut withheld: Vec<crate::selection::SelectedModel> = Vec::new();
        result.all_candidates.retain(|c| {
            if c.model_config.pricing.is_none() {
                withheld.push(c.clone());
                false
            } else {
                true
            }
        });
        for c in withheld {
            result.skipped.push(crate::selection::SkippedCandidate {
                model: c.model.clone(),
                router: c.router.clone(),
                reason: crate::skip_reason::SkipReason::UnpricedUnderCostCap,
            });
        }
    }

    /// Whether `limits` may be enforced at all (gh#241 S12): `Ok(None)`
    /// when nothing applies; `InvalidConfig` when limits apply but no
    /// store is attached (the gh#198 fail-open), or when a DOLLAR limit
    /// meets a store that does not hold reservations — the soft check
    /// would let concurrent calls jointly overshoot it. No path reaches
    /// `reserve` past this gate.
    fn preflight_limits(
        &self,
        config: &GatewayConfig,
        request: &InferenceRequest,
    ) -> Result<Option<LimitSets>, GatewayError> {
        let (subject_limits, caller_limits) = Self::effective_limits(config, request);
        if subject_limits.is_empty() && caller_limits.is_empty() {
            return Ok(None);
        }
        // Limits configured, nothing to enforce them against: fail closed.
        // (Before gh#198 this returned `Ok` — a hard limit that silently
        // never engaged, the #198 fail-open.)
        let Some(store) = &self.store else {
            return Err(GatewayError::InvalidConfig(
                "quota constraints are configured but no GatewayStore is attached — attach one \
                 (see Gateway::try_new_with_store) or remove the limits"
                    .to_string(),
            ));
        };
        // Caller caps need a holding store for ANY unit (gh#241 S16):
        // settlement applies to both reservations, and a soft check
        // would let a caller's concurrent calls jointly overshoot.
        if !caller_limits.is_empty() && !store.enforces_hard_caps() {
            return Err(GatewayError::InvalidConfig(
                "per-caller quota limits require a store that holds reservations \
                 atomically — this GatewayStore does not; attach a holding store or \
                 remove the caller limits"
                    .to_string(),
            ));
        }
        if !store.enforces_hard_caps()
            && subject_limits
                .iter()
                .any(|l| l.unit == MeterUnit::CostUsdMillis)
        {
            return Err(GatewayError::InvalidConfig(
                "a dollar (CostUsdMillis) quota limit requires a store that holds \
                 reservations atomically — this GatewayStore does not; attach a holding \
                 store or remove the dollar limits"
                    .to_string(),
            ));
        }
        Ok(Some((subject_limits, caller_limits)))
    }

    /// Like [`Gateway::new`], but with a store: validate `config` first and
    /// tie configured quota constraints to the store's presence.
    ///
    /// Returns [`GatewayError::InvalidConfig`] if the config fails the same
    /// rules enforced by [`GatewayBuilder`](crate::config::GatewayBuilder)
    /// (at least one router, non-empty router URLs, chain model references
    /// resolve, model providers have a router) — OR if the config declares
    /// quota limits but `store` is `None`. A gateway with hard limits and
    /// nothing to enforce them against fails open silently (gh#198), so the
    /// pairing is refused at the checked build site. `None` with NO quota
    /// constraints stays legal (the common store-less configuration).
    pub fn try_new_with_store(
        config: GatewayConfig,
        adapters: AdapterRegistry,
        circuit_breaker: CircuitBreakerManager,
        store: Option<Arc<dyn GatewayStore>>,
    ) -> Result<Self, GatewayError> {
        crate::config::validate_config(&config)?;
        crate::config::validate_quota_store_pair(&config.constraints, store.as_deref())?;
        let gateway = Self::new(config, adapters, circuit_breaker);
        Ok(match store {
            Some(store) => gateway.with_store(store),
            None => gateway,
        })
    }

    /// Like [`Gateway::new`], but validates `config` first.
    ///
    /// Returns [`GatewayError::InvalidConfig`] if the config fails the same
    /// rules enforced by [`GatewayBuilder`](crate::config::GatewayBuilder)
    /// (at least one router, non-empty router URLs, chain model references
    /// resolve, model providers have a router). `new` remains unchecked.
    /// Note this does NOT see the store (attached later via
    /// [`Gateway::with_store`]), so it cannot tie quotas to store presence —
    /// use [`Gateway::try_new_with_store`] for that.
    pub fn try_new(
        config: GatewayConfig,
        adapters: AdapterRegistry,
        circuit_breaker: CircuitBreakerManager,
    ) -> Result<Self, GatewayError> {
        crate::config::validate_config(&config)?;
        Ok(Self::new(config, adapters, circuit_breaker))
    }

    /// Replace the gateway configuration at runtime.
    pub async fn update_config(&self, config: GatewayConfig) {
        let mut guard = self.config.write().await;
        *guard = config;
    }

    /// Like [`Gateway::update_config`], but validates `config` before swapping.
    ///
    /// Returns [`GatewayError::InvalidConfig`] (leaving the current config in
    /// place) if validation fails. `update_config` remains unchecked.
    pub async fn try_update_config(&self, config: GatewayConfig) -> Result<(), GatewayError> {
        crate::config::validate_config(&config)?;
        self.update_config(config).await;
        Ok(())
    }

    /// Return a sorted list of all registered adapter ids.
    pub async fn list_adapters(&self) -> Vec<String> {
        self.adapters.list().await
    }

    /// The configured fallback chains (AG-8 #151), by chain id — a live clone
    /// of `config.chains`, mirroring `list_models`/`list_adapters`: read under
    /// the same lock, so a config swapped via `update_config` is what the next
    /// call returns. Each chain carries its full config (capability, models,
    /// fallback triggers), so enumeration and inspection go through one call.
    pub async fn chains(&self) -> HashMap<String, FallbackChainConfig> {
        self.config.read().await.chains.clone()
    }

    /// Flat list of all configured models, each entry router-qualified.
    pub async fn list_models(&self) -> Result<Vec<serde_json::Value>, GatewayError> {
        let config = self.config.read().await;
        let mut out = Vec::with_capacity(config.models.len());
        for (id, m) in config.models.iter() {
            out.push(serde_json::json!({
                "id":               id,
                "api_model_id":     m.api_model_id,
                "provider":         m.provider,
                "capabilities":     m.capabilities,
                "context_window":   m.context_window,
                "max_output_tokens": m.max_output_tokens,
            }));
        }
        Ok(out)
    }

    /// Models reachable through a specific router. Walks fallback chains
    /// for any entry whose `router` matches, plus any model whose default
    /// provider matches the router id (single-provider routers).
    pub async fn list_models_for_router(
        &self,
        router_id: &str,
    ) -> Result<Vec<serde_json::Value>, GatewayError> {
        let config = self.config.read().await;
        let mut model_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        // Single-provider routers: model.provider == router id.
        for (id, m) in config.models.iter() {
            if m.provider == router_id {
                model_ids.insert(id.clone());
            }
        }
        // Explicit chain router pins.
        for chain in config.chains.values() {
            for entry in &chain.models {
                if entry.router.as_deref() == Some(router_id) {
                    model_ids.insert(entry.model.clone());
                }
            }
        }
        let mut out = Vec::with_capacity(model_ids.len());
        for id in model_ids {
            if let Some(m) = config.models.get(&id) {
                out.push(serde_json::json!({
                    "id":               id,
                    "api_model_id":     m.api_model_id,
                    "provider":         m.provider,
                    "capabilities":     m.capabilities,
                }));
            }
        }
        Ok(out)
    }

    /// Whether the gateway has any configuration (routers, models, chains).
    /// Returns false if the config is empty — callers should not attempt
    /// execute() until config has been set via update_config().
    pub async fn is_configured(&self) -> bool {
        let config = self.config.read().await;
        !config.routers.is_empty() || !config.models.is_empty() || !config.chains.is_empty()
    }

    /// Re-resolve `api_key` for every router from a caller-supplied
    /// resolver function. Used after a key is set/cleared so the next
    /// request picks up the change without a daemon restart.
    pub async fn refresh_router_keys<F>(&self, resolver: F)
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut config = self.config.write().await;
        for (id, router) in config.routers.iter_mut() {
            router.api_key = resolver(id);
        }
        // A refreshed credential may fix an auth/credits lock on any of that
        // router's endpoints, so clear its terminal locks — the model is
        // eligible again next request. Timed (rate/quota) locks are unrelated
        // to the key and are left intact. `model_lockout` is a separate,
        // Arc-backed field, so this coexists with the `config` write guard.
        for id in config.routers.keys() {
            self.model_lockout.clear_terminal_for_router(id);
        }
    }

    /// Dispatch one attempt's outcome to every registered recorder (reliable
    /// write-side) and return the earliest `Instant` any recorder just wrote as
    /// this endpoint's unavailability deadline, or `None` if none did. Takes
    /// the whole [`crate::gates::AttemptOutcome`] rather than its fields
    /// spread across separate parameters — the outcome IS the "timing/outcome
    /// struct" a longer parameter list would otherwise need, and every field
    /// call sites need (`phase` included) already lives there.
    pub(super) fn record_outcome(
        &self,
        outcome: &crate::gates::AttemptOutcome<'_>,
    ) -> Option<std::time::Instant> {
        dispatch_outcome(&self.recorders, outcome)
    }

    /// Observed performance for an endpoint (`"{router}:{model}"`). `None` until
    /// the endpoint has a live sample.
    pub fn performance_stats(
        &self,
        endpoint: &str,
    ) -> Option<crate::gates::performance::EndpointStats> {
        use crate::gates::performance::EndpointPerformanceRead;
        self.performance.stats(endpoint)
    }
}

/// End a quota reservation after its call row was recorded (gh#198).
/// Best-effort, like `record_call`: a store error is warned, never fails
/// the user's inference — metering must not take down the hot path.
///
/// Free functions (not `Gateway` methods) because BOTH entry points end
/// reservations and the streaming closure owns a cloned `store`, not a
/// `&self`.
pub(super) async fn commit_quota(
    store: &Option<Arc<dyn GatewayStore>>,
    reservation: &Option<Reservation>,
    recorded: &InferenceCall,
) {
    let (Some(store), Some(r)) = (store, reservation) else {
        return;
    };
    let actual = UsageTotals {
        requests: 1,
        input_tokens: recorded.input_tokens.unwrap_or(0) as u64,
        output_tokens: recorded.output_tokens.unwrap_or(0) as u64,
        total_tokens: recorded.input_tokens.unwrap_or(0) as u64
            + recorded.output_tokens.unwrap_or(0) as u64,
        cost_usd_micros: recorded
            .charged_usd_micros
            .unwrap_or_else(|| kernel::types::cost::usd_to_micros_ceil(recorded.cost_usd.max(0.0))),
    };
    if let Err(e) = store.commit(r, &actual).await {
        tracing::warn!(error = %e, "failed to commit quota reservation (metering is best-effort)");
    }
}

/// Settle a reservation from its row's write outcome (gh#241 S13):
/// row accepted → `commit` (the row names the reservation, so for a
/// holding store the insert already ended the hold and this commit
/// is the no-op clause 4 promises); row built but the write failed
/// or timed out → leave the hold (it ends when the row lands or the
/// hold expires) and warn naming the reservation ids and call; no
/// row built → `release`. The ONE settlement rule both entry points
/// read through.
pub(super) async fn settle_quota(
    store: &Option<Arc<dyn GatewayStore>>,
    reservations: &[Reservation],
    row: Option<&InferenceCall>,
    accepted: bool,
) {
    match (row, accepted) {
        (Some(call), true) => {
            for r in reservations {
                commit_quota(store, &Some(r.clone()), call).await;
            }
        }
        (Some(call), false) => {
            tracing::warn!(
                call_id = %call.id,
                reservations = ?call.reservations,
                "ledger row write failed or timed out; quota hold left to expire (gh#241 S13)"
            );
        }
        (None, _) => {
            for r in reservations {
                release_quota(store, &Some(r.clone())).await;
            }
        }
    }
}

/// End a quota reservation whose call recorded NOTHING (gh#198).
/// Best-effort, like [`commit_quota`].
pub(super) async fn release_quota(
    store: &Option<Arc<dyn GatewayStore>>,
    reservation: &Option<Reservation>,
) {
    let (Some(store), Some(r)) = (store, reservation) else {
        return;
    };
    if let Err(e) = store.release(r).await {
        tracing::warn!(error = %e, "failed to release quota reservation (metering is best-effort)");
    }
}

/// Build the write-side health recorder pipeline from a [`ResilienceConfig`].
///
/// The single sink-construction site, shared by [`Gateway::new`] (with
/// [`ResilienceConfig::default`]) and [`Gateway::with_resilience`]. Each sink is
/// handed a **clone** of the caller's Arc-backed store/observers/breaker, so the
/// rebuilt sinks write to the SAME shared handles the read-side gates read —
/// only the tunable durations (cooldown base, lockout policy) change.
///
/// [`ResilienceConfig`]: crate::resilience::ResilienceConfig
/// [`ResilienceConfig::default`]: crate::resilience::ResilienceConfig::default
///
/// The shared Arc-backed handles the sinks are handed (cloned, never rebuilt)
/// so a rebuilt recorder pipeline writes to the SAME stores the read-side
/// gates read. Bundled into one struct so the call stays within the lint's
/// argument limit after the gh#197 observer handles joined the list.
struct RecorderDeps<'a> {
    breaker: &'a CircuitBreakerManager,
    cooldown: &'a crate::gates::cooldown::ConnectionCooldownStore,
    model_lockout: &'a crate::gates::lockout::ModelLockoutStore,
    lockout_observers: &'a crate::gates::lockout::LockoutBroadcaster,
    breaker_observers: &'a crate::circuit_breaker::BreakerBroadcaster,
    cooldown_observers: &'a crate::gates::cooldown::CooldownBroadcaster,
    performance: &'a crate::gates::performance::PerformanceStore,
    resilience: &'a crate::resilience::ResilienceConfig,
}

fn build_recorders(deps: RecorderDeps<'_>) -> Vec<Arc<dyn crate::gates::HealthRecorder>> {
    let RecorderDeps {
        breaker,
        cooldown,
        model_lockout,
        lockout_observers,
        breaker_observers,
        cooldown_observers,
        performance,
        resilience,
    } = deps;
    vec![
        Arc::new(crate::gates::circuit_breaker_gate::CircuitBreakerSink::new(
            breaker.clone(),
            breaker_observers.clone(),
        )),
        Arc::new(crate::gates::cooldown::ConnectionCooldownSink::new(
            cooldown.clone(),
            resilience.cooldown_base,
            resilience.eviction_cap,
            resilience.jitter_fraction,
            cooldown_observers.clone(),
        )),
        Arc::new(crate::gates::lockout::ModelLockoutSink::new(
            model_lockout.clone(),
            resilience.lockout.clone(),
            lockout_observers.clone(),
            resilience.eviction_cap,
            resilience.jitter_fraction,
        )),
        Arc::new(crate::gates::performance::PerformanceRecorder::new(
            performance.clone(),
            resilience.eviction_cap,
        )),
    ]
}

/// Dispatch an attempt outcome to every recorder. Free fn so the `'static`
/// stream closure can own a cloned recorder set (where `&self` is unavailable).
/// Returns the earliest deadline any recorder just wrote (min-fanned), or `None`.
///
/// An `InputRejected` outcome reaches NO recorder (SP-DEC-3 D5): the endpoint is
/// healthy and only this request's input is ineligible, so it must not count toward
/// the breaker, a lockout, a cooldown or the performance stats — otherwise one
/// image-bearing request opens the breaker for every valid one behind it. Filtered
/// here, at the one fan-out every call site (`execute`, stream setup, mid-stream)
/// goes through, so no path can forget it.
pub(super) fn dispatch_outcome(
    recorders: &[std::sync::Arc<dyn crate::gates::HealthRecorder>],
    outcome: &crate::gates::AttemptOutcome<'_>,
) -> Option<std::time::Instant> {
    if matches!(
        outcome.error,
        Some(kernel::types::error::GatewayError::InputRejected { .. })
    ) {
        return None;
    }
    recorders.iter().filter_map(|r| r.on_outcome(outcome)).min()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod caller_policy_tests;

#[cfg(test)]
mod credential_source_tests;

#[cfg(test)]
mod credential_tests;

#[cfg(all(test, feature = "cloud"))]
mod credential_wire_tests;

#[cfg(test)]
mod decision_tests;

#[cfg(test)]
mod reservation_tests;

#[cfg(all(test, feature = "cloud"))]
mod async_job_tests;

#[cfg(test)]
mod min_window_tests {
    use super::*;
    use crate::adapters::AdapterRegistry;
    use crate::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
    use kernel::types::capability::Capability;
    use kernel::types::config::{
        ChainEntry, FallbackChainConfig, GatewayConfig, ModelConfig, RouterConfig,
    };
    use std::collections::HashMap;

    fn model(id: &str, window: u32) -> ModelConfig {
        model_with_output(id, window, 1024)
    }

    fn model_with_output(id: &str, window: u32, max_output_tokens: u32) -> ModelConfig {
        ModelConfig {
            id: id.into(),
            api_model_id: None,
            provider: "r".into(),
            family: None,
            capabilities: vec![Capability::TextChat],
            context_window: window,
            max_output_tokens,
            pricing: None,
            catalog: None,
            supports_structured_output: true,
            supports_tool_calling: true,
            supports_vision: true,
        }
    }

    /// Build a two-model chain `"c"` from a pair of `ModelConfig`s, for the chain-wide
    /// accessor tests below — the three `min` folds and, since SP-7b, the `max` one.
    /// Factored out so they cannot drift apart on topology and disagree for a reason that
    /// has nothing to do with what they read.
    fn two_model_chain(a: ModelConfig, b: ModelConfig) -> GatewayConfig {
        let mut routers = HashMap::new();
        routers.insert(
            "r".into(),
            RouterConfig {
                adapter: None,
                plane: Default::default(),
                url: "http://x".into(),
                api_key_env: None,
                api_key: None,
                bearer_token: None,
                enabled: true,
                timeout_ms: None,
                headers: HashMap::new(),
            },
        );
        let entries = vec![
            ChainEntry {
                model: a.id.clone(),
                router: Some("r".into()),
                api_model_id: None,
                priority: 1,
                plane: Default::default(),
            },
            ChainEntry {
                model: b.id.clone(),
                router: Some("r".into()),
                api_model_id: None,
                priority: 2,
                plane: Default::default(),
            },
        ];
        let mut models = HashMap::new();
        models.insert(a.id.clone(), a);
        models.insert(b.id.clone(), b);
        let mut chains = HashMap::new();
        chains.insert(
            "c".into(),
            FallbackChainConfig {
                id: "c".into(),
                capability: Capability::TextChat,
                models: entries,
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

    /// The output half of the SP-DATA-5 clamp's ceiling — **one of two terms, not the
    /// ceiling itself.** The clamp takes `min(this, min_serving_context_window − est)`,
    /// so a test that pins only this number says nothing about which term binds; the
    /// window half is pinned by
    /// `min_serving_context_window_is_the_smallest_window_that_can_hold_the_estimate`
    /// here and by the orchestrator's
    /// `the_serving_window_bound_is_safe_for_the_smallest_candidate_the_gate_admits`.
    ///
    /// `min` over the chain rather than the selected model's own figure, for the same
    /// reason the window accessor takes a `min`: the caller does not know which entry
    /// the request will land on, and a fallback to the smaller model must not carry a
    /// `max_tokens` that model would reject. Unlike the window accessor it cannot narrow
    /// to a serving SUBSET — see the production doc for why the absent gate is what
    /// forbids it.
    ///
    /// The unknown-chain leg is asserted too, because it is the leg the clamp treats as
    /// "no ceiling from here" — a `Some(0)` or a panic there would silently refuse or
    /// truncate every budgeted call on an unregistered chain.
    #[tokio::test]
    async fn min_max_output_tokens_is_the_smallest_output_limit_in_the_chain() {
        let gw = Gateway::new(
            two_model_chain(
                model_with_output("big", 200_000, 8_192),
                model_with_output("small", 8_000, 4_096),
            ),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        );

        assert_eq!(gw.min_max_output_tokens("c").await, Some(4_096));
        assert_eq!(gw.min_max_output_tokens("nope").await, None);
    }

    fn priced(
        mut m: ModelConfig,
        input_per_1k: f64,
        output_per_1k: f64,
        per_request: Option<f64>,
    ) -> ModelConfig {
        m.pricing = Some(kernel::types::config::ModelPricing {
            input_per_1k,
            output_per_1k,
            per_request,
            cached_input_per_1k: None,
            cache_write_per_1k: None,
        });
        m
    }

    /// AG-12 — the money clamp's price is the chain's WORST case on every axis, because
    /// it is applied before selection and must hold for whichever entry serves. The two
    /// entries are dearer on DIFFERENT axes, so a fold that picked one whole entry (the
    /// "most expensive model") would get one axis wrong and this assertion catches it.
    #[tokio::test]
    async fn worst_case_pricing_is_the_componentwise_maximum_of_the_chain() {
        let gw = Gateway::new(
            two_model_chain(
                priced(model("a", 8_000), 1.0, 2.0, None),
                priced(model("b", 8_000), 0.5, 3.0, Some(0.01)),
            ),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        );
        let p = gw
            .worst_case_pricing("c")
            .await
            .expect("every entry is priced, so the chain is");
        assert_eq!(
            (p.input_per_1k, p.output_per_1k, p.per_request),
            (1.0, 3.0, Some(0.01))
        );
        assert!(gw.worst_case_pricing("nope").await.is_none());
    }

    /// AG-12 — ONE unpriced entry makes the whole chain unpriced: the clamp cannot bound
    /// a call that might land on a model whose spend the gateway will not report. An
    /// explicit zero price is a price, and is returned.
    #[tokio::test]
    async fn an_unpriced_entry_makes_the_chain_unpriced_but_an_explicit_zero_does_not() {
        let unpriced = Gateway::new(
            two_model_chain(
                priced(model("a", 8_000), 1.0, 2.0, None),
                model("free", 8_000),
            ),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        );
        assert!(unpriced.worst_case_pricing("c").await.is_none());

        let zero = Gateway::new(
            two_model_chain(
                priced(model("a", 8_000), 0.0, 0.0, None),
                priced(model("b", 8_000), 0.0, 0.0, None),
            ),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        );
        let p = zero
            .worst_case_pricing("c")
            .await
            .expect("an explicit zero price is a price");
        assert_eq!(
            (p.input_per_1k, p.output_per_1k, p.per_request),
            (0.0, 0.0, None)
        );
    }

    fn probe_request(chain: &str) -> kernel::types::request::InferenceRequest {
        kernel::types::request::InferenceRequest {
            capability: Capability::TextChat,
            model: None,
            router: None,
            chain: Some(chain.into()),
            payload: kernel::types::request::Payload::Chat {
                messages: vec![kernel::types::request::Message::text(
                    kernel::types::request::MessageRole::User,
                    "hi",
                )],
                system: None,
                max_tokens: None,
                temperature: None,
                tools: Vec::new(),
                response_format: None,
                tool_choice: None,
                top_p: None,
                stop: Vec::new(),
                seed: None,
                cacheable: false,
                thinking: None,
            },
            budget: None,
            auth: None,
            panel: None,
            consensus: None,
            allow_fallback: true,
            credentials: Default::default(),
            credential_policy: Default::default(),
            routing: None,
            correlation_id: None,
            timeout_ms: None,
            session_id: None,
            project_id: None,
        }
    }

    /// AG-8 #155: the probe names the SERVING model, not the chain worst case.
    /// Priority 1 serves by default, so its pricing answers even though the
    /// other entry is dearer on the output axis.
    #[tokio::test]
    async fn selected_pricing_is_the_serving_models_pricing() {
        let gw = Gateway::new(
            two_model_chain(
                priced(model("a", 8_000), 1.0, 2.0, None),
                priced(model("b", 8_000), 0.5, 3.0, Some(0.01)),
            ),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        );
        let p = gw
            .selected_pricing(&probe_request("c"))
            .await
            .expect("the serving model is priced");
        assert_eq!(
            (p.input_per_1k, p.output_per_1k, p.per_request),
            (1.0, 2.0, None),
            "priority 1 serves — its own pricing, not the worst case"
        );
    }

    /// A selection that would serve an unpriced model has no bounded price:
    /// `None`, same fail-closed shape as `worst_case_pricing`.
    #[tokio::test]
    async fn selected_pricing_of_an_unpriced_selection_is_none() {
        let gw = Gateway::new(
            two_model_chain(model("a", 8_000), priced(model("b", 8_000), 1.0, 2.0, None)),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        );
        assert!(gw.selected_pricing(&probe_request("c")).await.is_none());
    }

    #[tokio::test]
    async fn selected_pricing_unknown_chain_is_none() {
        let gw = Gateway::new(
            two_model_chain(
                priced(model("a", 8_000), 1.0, 2.0, None),
                priced(model("b", 8_000), 0.5, 3.0, Some(0.01)),
            ),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        );
        assert!(gw.selected_pricing(&probe_request("nope")).await.is_none());
    }

    #[tokio::test]
    async fn min_context_window_is_the_smallest_model_in_the_chain() {
        let gw = Gateway::new(
            two_model_chain(model("big", 200_000), model("small", 8_000)),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        );

        assert_eq!(gw.min_context_window("c").await, Some(8_000));
        assert_eq!(gw.min_context_window("nope").await, None);
    }

    /// **AC1** — the SP-7b context budget's target is the chain's LARGEST window.
    ///
    /// Shrinking a prompt to the largest window is the least cutting that still fits something,
    /// and it stays safe because this fold does not decide admission: `ContextWindowGate` asks
    /// the window question per CANDIDATE afterwards, so a smaller entry is skipped rather than
    /// handed a prompt it cannot hold.
    ///
    /// The heterogeneous fixture is load-bearing: on a homogeneous chain `max` and `min` agree,
    /// so a `min` fold would pass the first assertion for the wrong reason. The `assert_ne!`
    /// pins that property of the fixture rather than trusting the two literals to stay apart.
    ///
    /// Filed beside `min_context_window_is_the_smallest_model_in_the_chain` on the SAME
    /// `two_model_chain` topology, so the two folds answer 200 000 and 8 000 for ONE chain —
    /// the max-vs-min contrast the accessor's own doc argues for, legible in one place, on the
    /// shared fixture that exists to stop these tests drifting apart on topology.
    #[tokio::test]
    async fn max_context_window_is_the_largest_window_in_the_chain() {
        let gw = Gateway::new(
            two_model_chain(model("big", 200_000), model("small", 8_000)),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        );

        assert_eq!(
            gw.max_context_window("c").await,
            Some(200_000),
            "the LARGEST window, not the smallest — the smallest is what min_context_window answers"
        );
        assert_ne!(
            gw.max_context_window("c").await,
            gw.min_context_window("c").await,
            "and the fixture must stay heterogeneous or this test cannot distinguish the folds"
        );
        assert_eq!(
            gw.max_context_window("nope").await,
            None,
            "an unknown chain has no answer"
        );

        // AC1's second `None` leg, and the reason it is asserted separately: the
        // unknown-chain case above returns at `chains.get(chain)?`, BEFORE the fold, so it
        // says nothing about what the fold does with nothing to fold. Only a chain whose
        // entries resolve to no `ModelConfig` reaches `max()` on an empty iterator. The
        // doc's "or has no resolvable models" is a claim about this path alone.
        let mut orphaned = two_model_chain(model("big", 200_000), model("small", 8_000));
        orphaned.models.clear();
        let gw_orphaned = Gateway::new(
            orphaned,
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        );

        assert_eq!(
            gw_orphaned.max_context_window("c").await,
            None,
            "a registered chain whose entries resolve to no model has no answer either"
        );
    }

    /// **AC1 + AC2** — the smallest window at or above the estimate, `None` when nothing
    /// qualifies, `None` for an unknown chain.
    ///
    /// The straddle case is the one that matters and the one
    /// `min_context_window_is_the_smallest_model_in_the_chain` cannot express: on the
    /// SAME chain and the SAME request the two accessors give 8 000 and 200 000, and the
    /// gap between them is the whole defect. 8 000 is the number the SP-DATA-5 clamp
    /// subtracted the estimate from, saturating to 0 and refusing a request the 200k
    /// entry serves happily.
    ///
    /// **The `est == window` boundary is admitted**, matching
    /// `ContextWindowGate`'s `est > window` skip. The two must agree exactly or the
    /// bound stops being sound: admit one more candidate than the gate does and the
    /// clamp can bound by a window belonging to a model selection will never return;
    /// admit one fewer and a request the gate would serve is bounded by a larger window
    /// than the winner's. Pinned here rather than left to the `>=` reading well, because
    /// `>` compiles just as happily.
    ///
    /// **AC2's own claim — it never returns a window BELOW `est`** — is stated as a
    /// property over every case rather than as another literal, so a future entry added
    /// to the fixture is covered by it automatically.
    #[tokio::test]
    async fn min_serving_context_window_is_the_smallest_window_that_can_hold_the_estimate() {
        let gw = Gateway::new(
            two_model_chain(model("big", 200_000), model("small", 8_000)),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        );

        // Straddling the two: only `big` qualifies, so `big`'s window is the answer —
        // where the plain chain minimum answers 8 000.
        assert_eq!(
            gw.min_serving_context_window("c", 20_000).await,
            Some(200_000)
        );
        // Under both: every entry qualifies and the answer collapses to the chain
        // minimum. This is the no-regression case, AC7's shape at the accessor level.
        assert_eq!(gw.min_serving_context_window("c", 1_000).await, Some(8_000));
        // Exactly `small`'s window: admitted, because `ContextWindowGate` skips only on
        // `est > window`. One token more and `small` drops out of the set.
        assert_eq!(gw.min_serving_context_window("c", 8_000).await, Some(8_000));
        assert_eq!(
            gw.min_serving_context_window("c", 8_001).await,
            Some(200_000)
        );
        // Over every entry: the empty set, reported as `None` rather than as some
        // fallback figure. The clamp turns this into "no window term", which hands the
        // refusal to the gate.
        assert_eq!(gw.min_serving_context_window("c", 200_001).await, None);
        // An unknown chain, exactly as the two `min` accessors treat it.
        assert_eq!(gw.min_serving_context_window("nope", 1).await, None);

        // AC2 as a property: whatever it returns, it can hold the estimate it was asked
        // about. This is what makes `window − est` unable to saturate to 0 — the way the
        // chain minimum failed.
        for est in [0u32, 1, 7_999, 8_000, 8_001, 20_000, 199_999, 200_000] {
            if let Some(w) = gw.min_serving_context_window("c", est).await {
                assert!(
                    w >= est,
                    "a serving window must be able to hold the estimate it was chosen \
                     for: {w} < {est}"
                );
            }
        }
    }

    /// **AC7** — on a HOMOGENEOUS chain the serving bound is the chain minimum, for
    /// every estimate that any entry can hold.
    ///
    /// `min(S) == min(chain)` whenever every entry qualifies, and this is the claim that
    /// makes the change additive for the single-model and equal-window configs that make
    /// up most of the fixtures in this repo. Asserted as the two accessors AGREEING
    /// rather than as a literal, because the point is the relationship, not the number.
    #[tokio::test]
    async fn min_serving_context_window_matches_the_chain_minimum_on_a_homogeneous_chain() {
        let gw = Gateway::new(
            two_model_chain(model("a", 8_000), model("b", 8_000)),
            AdapterRegistry::new(),
            CircuitBreakerManager::new(CircuitBreakerConfig::default()),
        );

        for est in [0u32, 1, 4_000, 7_999, 8_000] {
            assert_eq!(
                gw.min_serving_context_window("c", est).await,
                gw.min_context_window("c").await,
                "every entry holds {est}, so the serving set is the whole chain and the \
                 two bounds must be the same number"
            );
        }
        // Past the shared window the sets diverge — the serving set empties while the
        // chain minimum keeps answering 8 000. Asserted so the agreement above reads as
        // "when every entry qualifies" rather than as "always".
        assert_eq!(gw.min_serving_context_window("c", 8_001).await, None);
        assert_eq!(gw.min_context_window("c").await, Some(8_000));
    }
}
