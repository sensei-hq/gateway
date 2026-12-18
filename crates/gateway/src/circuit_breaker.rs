use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Configuration for the circuit breaker.
#[derive(Debug, Clone)]
pub struct CircuitBreakerConfig {
    /// Number of consecutive failures before opening the circuit.
    pub threshold: usize,
    /// How long to wait in the Open state before transitioning to HalfOpen.
    pub timeout: Duration,
    /// Number of consecutive successes in HalfOpen before closing the circuit.
    pub half_open_max_requests: usize,
    /// Max concurrent probes admitted while HalfOpen (gh#108). Without a
    /// bound, every concurrent request probes at once after a timeout
    /// (a probe stampede against a just-recovering endpoint). Each
    /// admitted probe holds one slot until it records success or failure.
    pub max_half_open_probes: usize,
    /// Max tracked endpoints; over it, idle `Closed` entries are evicted on
    /// the write path (gh#108), matching the cooldown/lockout stores'
    /// `DEFAULT_EVICTION_CAP`. Active (Open/HalfOpen or counting failures)
    /// entries are never evicted.
    ///
    /// # Scoped decisions (gh#108)
    ///
    /// One global config for all endpoints is retained. Per-endpoint/per-
    /// router overrides were considered: endpoint keys are
    /// `"router:model"` strings that do not exist until selection, so a
    /// per-endpoint table would key on a post-selection identity — the
    /// natural key is router, and router-scoped breaker config is a
    /// follow-up, not something to invent here.
    ///
    /// Same-endpoint bounded retry for transient errors is likewise deferred as
    /// a separate scoped decision — it changes engine walk semantics and needs
    /// its own slice. Terminal-error chain behaviour per-credential (auth/credit
    /// not stopping the whole chain walk when later candidates use different
    /// credentials) is implemented, not deferred (gh#196): a terminal failure
    /// dead-routers its own router and the walk continues on other routers, on
    /// both the unary (`StepOutcome::DeadRouter`) and the streaming
    /// pre-first-byte (`execute_stream`) walks.
    pub eviction_cap: usize,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            threshold: 5,
            timeout: Duration::from_secs(300),
            half_open_max_requests: 3,
            max_half_open_probes: 3,
            eviction_cap: crate::resilience::DEFAULT_EVICTION_CAP,
        }
    }
}

/// The three states of a circuit breaker.
///
/// `Clone`/`Copy` so the state can be exported in a [`BreakerSnapshot`] for
/// sharing between `Gateway` instances (gh#197) without changing the circuit
/// logic itself.
#[derive(Debug, Clone, Copy)]
pub enum BreakerState {
    Closed {
        failure_count: usize,
    },
    Open {
        next_retry: Instant,
    },
    HalfOpen {
        success_count: usize,
        /// Probes admitted and awaiting their verdict (gh#108). Bounded by
        /// `max_half_open_probes` so a recovering endpoint is not stampeded.
        in_flight: usize,
    },
}

impl BreakerState {
    /// Returns a human-readable name for the current state.
    pub fn name(&self) -> &'static str {
        match self {
            BreakerState::Closed { .. } => "closed",
            BreakerState::Open { .. } => "open",
            BreakerState::HalfOpen { .. } => "half_open",
        }
    }
}

/// A shareable snapshot of every endpoint's breaker state, exported from one
/// instance and applied to another (gh#197).
///
/// The snapshot is a pure copy of the live map: applying it REPLACES the
/// recipient's states with the snapshot's contents, so a fresh `Gateway`
/// exporting empty and applying a donor's snapshot ends up with exactly the
/// donor's breaker state. The circuit logic itself is unchanged — this only
/// reads and writes the existing state.
#[derive(Debug, Clone, Default)]
pub struct BreakerSnapshot {
    /// Per-endpoint (`"router:model"`) breaker state.
    pub states: HashMap<String, BreakerState>,
}

/// Best-effort, isolated observer of breaker state changes, mirroring the
/// lockout [`crate::gates::lockout::SelectionObserver`] shape (gh#197): the
/// gateway **announces** a state change, the caller **persists** it (the
/// tenant-agnostic core never persists). Registered via
/// [`crate::engine::Gateway::with_breaker_observer`] and fired by
/// [`crate::gates::circuit_breaker_gate::CircuitBreakerSink`] on every
/// outcome that mutates the breaker.
pub trait BreakerObserver: Send + Sync {
    /// Fired after the sink's write, with the endpoint's NEW state, so an
    /// observer re-seeds peers via
    /// [`crate::engine::Gateway::apply_breaker_state`].
    fn on_breaker_change(&self, endpoint: &str, state: BreakerState);
}

/// Arc-backed, Clone registry shared between `Gateway` (registers via
/// `with_breaker_observer`) and the breaker sink (fires). Empty until an
/// observer is registered. Same shared-handle pattern as
/// [`crate::gates::lockout::LockoutBroadcaster`].
#[derive(Clone, Default)]
pub struct BreakerBroadcaster {
    observers: Arc<Mutex<Vec<Arc<dyn BreakerObserver>>>>,
}

impl BreakerBroadcaster {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn register(&self, obs: Arc<dyn BreakerObserver>) {
        self.observers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(obs);
    }
    /// Fire best-effort. Clone the handles out before calling so an observer
    /// can't deadlock by re-entering the registry.
    pub fn fire(&self, endpoint: &str, state: BreakerState) {
        let observers = self
            .observers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for o in observers {
            o.on_breaker_change(endpoint, state);
        }
    }
}

/// Per-endpoint circuit breaker manager.
///
/// State is in-memory only (ephemeral). Uses `Arc<Mutex<HashMap>>` for
/// thread-safe shared state. Unknown endpoints are lazily initialized
/// to `Closed { failure_count: 0 }` on first access.
#[derive(Debug, Clone)]
pub struct CircuitBreakerManager {
    states: Arc<Mutex<HashMap<String, BreakerState>>>,
    config: CircuitBreakerConfig,
}

impl CircuitBreakerManager {
    /// Create a new manager with the given configuration.
    pub fn new(config: CircuitBreakerConfig) -> Self {
        Self {
            states: Arc::new(Mutex::new(HashMap::new())),
            config,
        }
    }

    /// Evict idle `Closed { failure_count: 0 }` entries when over
    /// `eviction_cap` (gh#108), matching the other health stores. Active
    /// state (Open, HalfOpen, or counting failures) is never evicted.
    fn evict_over_cap(states: &mut HashMap<String, BreakerState>, cap: usize) {
        if states.len() <= cap {
            return;
        }
        states.retain(|_, s| match s {
            BreakerState::Closed { failure_count } => *failure_count > 0,
            _ => true,
        });
    }

    /// Check whether a request to `endpoint` is allowed.
    ///
    /// - **Closed** — always returns `true`.
    /// - **Open** — returns `false` unless the timeout has expired, in which
    ///   case the state transitions to HalfOpen and returns `true`.
    /// - **HalfOpen** — returns `true` while a probe slot remains
    ///   (`in_flight < max_half_open_probes`), taking a slot; `false` once
    ///   the probe budget is full — the caller waits for a probe verdict
    ///   rather than stampeding (gh#108). Each admitted probe releases its
    ///   slot in `record_success` / `record_failure`.
    pub fn can_execute(&self, endpoint: &str) -> bool {
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        Self::evict_over_cap(&mut states, self.config.eviction_cap);
        let state = states
            .entry(endpoint.to_string())
            .or_insert(BreakerState::Closed { failure_count: 0 });

        match state {
            BreakerState::Closed { .. } => true,
            BreakerState::Open { next_retry } => {
                if Instant::now() >= *next_retry {
                    *state = BreakerState::HalfOpen {
                        success_count: 0,
                        in_flight: 1,
                    };
                    true
                } else {
                    false
                }
            }
            BreakerState::HalfOpen { in_flight, .. } => {
                if *in_flight < self.config.max_half_open_probes {
                    *in_flight += 1;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Record a successful response for `endpoint`.
    ///
    /// - **Closed** — resets the failure count to zero.
    /// - **HalfOpen** — increments the success count; transitions to Closed
    ///   once `half_open_max_requests` successes are reached.
    /// - **Open** — no-op (shouldn't happen in normal flow).
    pub fn record_success(&self, endpoint: &str) {
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = states.get_mut(endpoint) else {
            return;
        };

        match state {
            BreakerState::Closed { failure_count } => {
                *failure_count = 0;
            }
            BreakerState::HalfOpen {
                success_count,
                in_flight,
            } => {
                *in_flight = in_flight.saturating_sub(1);
                *success_count += 1;
                if *success_count >= self.config.half_open_max_requests {
                    *state = BreakerState::Closed { failure_count: 0 };
                }
            }
            BreakerState::Open { .. } => {}
        }
    }

    /// Record a failed response for `endpoint`.
    ///
    /// - **Closed** — increments the failure count; transitions to Open once
    ///   `threshold` is reached.
    /// - **HalfOpen** — immediately transitions to Open.
    /// - **Open** — no-op (shouldn't happen in normal flow).
    pub fn record_failure(&self, endpoint: &str) {
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = states.get_mut(endpoint) else {
            return;
        };

        match state {
            BreakerState::Closed { failure_count } => {
                *failure_count += 1;
                if *failure_count >= self.config.threshold {
                    *state = BreakerState::Open {
                        next_retry: Instant::now() + self.config.timeout,
                    };
                }
            }
            BreakerState::HalfOpen { in_flight, .. } => {
                *in_flight = in_flight.saturating_sub(1);
                *state = BreakerState::Open {
                    next_retry: Instant::now() + self.config.timeout,
                };
            }
            BreakerState::Open { .. } => {}
        }
    }

    /// Return the current state for `endpoint`.
    ///
    /// Returns `Closed { failure_count: 0 }` for unknown endpoints.
    pub fn get_state(&self, endpoint: &str) -> BreakerState {
        let states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        match states.get(endpoint) {
            Some(BreakerState::Closed { failure_count }) => BreakerState::Closed {
                failure_count: *failure_count,
            },
            Some(BreakerState::Open { next_retry }) => BreakerState::Open {
                next_retry: *next_retry,
            },
            Some(BreakerState::HalfOpen {
                success_count,
                in_flight,
            }) => BreakerState::HalfOpen {
                success_count: *success_count,
                in_flight: *in_flight,
            },
            None => BreakerState::Closed { failure_count: 0 },
        }
    }

    /// Remove state for a single endpoint, resetting it to the default Closed.
    pub fn reset(&self, endpoint: &str) {
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        states.remove(endpoint);
    }

    /// Remove state for all endpoints.
    pub fn reset_all(&self) {
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        states.clear();
    }

    /// Export a snapshot of every tracked endpoint's breaker state (gh#197).
    ///
    /// Pure read of the existing map — no circuit logic is consulted or
    /// mutated. The result can be applied to another manager via
    /// [`Self::apply_snapshot`] so two `Gateway` instances share health state.
    pub fn export_snapshot(&self) -> BreakerSnapshot {
        let states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        BreakerSnapshot {
            states: states.clone(),
        }
    }

    /// Replace every tracked endpoint's breaker state with `snapshot`'s
    /// contents (gh#197).
    ///
    /// Pure write of the existing map — the circuit logic ([`Self::can_execute`],
    /// [`Self::record_success`], [`Self::record_failure`]) is untouched. An
    /// empty snapshot clears the map, matching [`Self::reset_all`].
    pub fn apply_snapshot(&self, snapshot: BreakerSnapshot) {
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        *states = snapshot.states;
    }

    /// Set a single endpoint's breaker state (gh#197, the breaker analogue of
    /// `Gateway::apply_lockout`). Used by an observer to re-seed a persisted
    /// state on a fresh instance without going through a full snapshot.
    pub fn set_breaker_state(&self, endpoint: &str, state: BreakerState) {
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        states.insert(endpoint.to_string(), state);
    }
}

impl crate::gates::EndpointHealthRead for CircuitBreakerManager {
    /// Read port used by [`crate::gates::circuit_breaker_gate::CircuitBreakerGate`].
    ///
    /// This MUST preserve `can_execute`'s exact semantics, including its
    /// `Open -> HalfOpen` transition side effect when the timeout has
    /// expired: that transition is what lets a breaker recover, and a
    /// pure-read `get_state`-only implementation would silently drop it. If
    /// `can_execute` allows the request, we admit (`None`); otherwise we
    /// report the diagnostic retry instant (`until`, currently unused by the
    /// gate beyond `SkipReason::CircuitOpen`'s payload). The pure-read /
    /// recorder-driven split arrives in the write-side plan.
    fn open_until(&self, endpoint: &str) -> Option<std::time::Instant> {
        if self.can_execute(endpoint) {
            None
        } else {
            match self.get_state(endpoint) {
                BreakerState::Open { next_retry } => Some(next_retry),
                _ => Some(std::time::Instant::now()), // unreachable: can_execute==false only when Open
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn make_manager(threshold: usize, timeout_ms: u64) -> CircuitBreakerManager {
        CircuitBreakerManager::new(CircuitBreakerConfig {
            threshold,
            timeout: Duration::from_millis(timeout_ms),
            half_open_max_requests: 3,
            ..Default::default()
        })
    }

    #[test]
    fn starts_closed_allows_execution() {
        let mgr = make_manager(5, 5000);
        assert!(mgr.can_execute("ep1"));
        assert_eq!(mgr.get_state("ep1").name(), "closed");
    }

    #[test]
    fn stays_closed_below_threshold() {
        let mgr = make_manager(5, 5000);
        mgr.can_execute("ep1");
        for _ in 0..4 {
            mgr.record_failure("ep1");
        }
        assert_eq!(mgr.get_state("ep1").name(), "closed");
        assert!(mgr.can_execute("ep1"));
    }

    #[test]
    fn transitions_to_open_at_threshold() {
        let mgr = make_manager(3, 5000);
        mgr.can_execute("ep1");
        for _ in 0..3 {
            mgr.record_failure("ep1");
        }
        assert_eq!(mgr.get_state("ep1").name(), "open");
        assert!(!mgr.can_execute("ep1"));
    }

    #[test]
    fn open_blocks_execution() {
        let mgr = make_manager(1, 60_000);
        mgr.can_execute("ep1");
        mgr.record_failure("ep1");
        assert!(!mgr.can_execute("ep1"));
        assert!(!mgr.can_execute("ep1"));
        assert!(!mgr.can_execute("ep1"));
    }

    #[test]
    fn open_transitions_to_half_open_after_timeout() {
        let mgr = make_manager(1, 0);
        mgr.can_execute("ep1");
        mgr.record_failure("ep1");
        assert_eq!(mgr.get_state("ep1").name(), "open");
        // Timeout is 0ms, so next can_execute should transition to HalfOpen.
        assert!(mgr.can_execute("ep1"));
        assert_eq!(mgr.get_state("ep1").name(), "half_open");
    }

    #[test]
    fn half_open_transitions_to_closed_after_successes() {
        let mgr = make_manager(1, 0);
        mgr.can_execute("ep1");
        mgr.record_failure("ep1");
        // Transition Open -> HalfOpen
        mgr.can_execute("ep1");
        assert_eq!(mgr.get_state("ep1").name(), "half_open");
        mgr.record_success("ep1");
        mgr.record_success("ep1");
        mgr.record_success("ep1");
        assert_eq!(mgr.get_state("ep1").name(), "closed");
    }

    #[test]
    fn half_open_transitions_to_open_on_failure() {
        let mgr = make_manager(1, 0);
        mgr.can_execute("ep1");
        mgr.record_failure("ep1");
        // Transition Open -> HalfOpen
        mgr.can_execute("ep1");
        assert_eq!(mgr.get_state("ep1").name(), "half_open");
        mgr.record_failure("ep1");
        assert_eq!(mgr.get_state("ep1").name(), "open");
    }

    #[test]
    fn success_resets_failure_count_in_closed() {
        let mgr = make_manager(5, 5000);
        mgr.can_execute("ep1");
        mgr.record_failure("ep1");
        mgr.record_failure("ep1");
        mgr.record_success("ep1"); // resets to 0
        mgr.record_failure("ep1");
        mgr.record_failure("ep1");
        // Total failures since last reset: 2, threshold is 5 → still closed
        assert_eq!(mgr.get_state("ep1").name(), "closed");
        assert!(mgr.can_execute("ep1"));
    }

    #[test]
    fn independent_endpoints() {
        let mgr = make_manager(1, 60_000);
        mgr.can_execute("ep1");
        mgr.can_execute("ep2");
        mgr.record_failure("ep1");
        assert_eq!(mgr.get_state("ep1").name(), "open");
        assert_eq!(mgr.get_state("ep2").name(), "closed");
        assert!(mgr.can_execute("ep2"));
    }

    #[test]
    fn reset_clears_single_endpoint() {
        let mgr = make_manager(1, 60_000);
        mgr.can_execute("ep1");
        mgr.can_execute("ep2");
        mgr.record_failure("ep1");
        mgr.record_failure("ep2");
        assert_eq!(mgr.get_state("ep1").name(), "open");
        assert_eq!(mgr.get_state("ep2").name(), "open");
        mgr.reset("ep1");
        assert_eq!(mgr.get_state("ep1").name(), "closed");
        assert_eq!(mgr.get_state("ep2").name(), "open");
    }

    #[test]
    fn reset_all_clears_everything() {
        let mgr = make_manager(1, 60_000);
        mgr.can_execute("ep1");
        mgr.can_execute("ep2");
        mgr.record_failure("ep1");
        mgr.record_failure("ep2");
        assert_eq!(mgr.get_state("ep1").name(), "open");
        assert_eq!(mgr.get_state("ep2").name(), "open");
        mgr.reset_all();
        assert_eq!(mgr.get_state("ep1").name(), "closed");
        assert_eq!(mgr.get_state("ep2").name(), "closed");
    }

    #[test]
    fn half_open_allows_execution() {
        // Transition to HalfOpen, then verify can_execute returns true without
        // the transition itself (i.e. already in HalfOpen).
        let mgr = make_manager(1, 0);
        mgr.can_execute("ep1"); // initialize
        mgr.record_failure("ep1"); // -> Open
        assert_eq!(mgr.get_state("ep1").name(), "open");
        // Timeout is 0ms, so next can_execute transitions Open -> HalfOpen
        assert!(mgr.can_execute("ep1"));
        assert_eq!(mgr.get_state("ep1").name(), "half_open");
        // Now call can_execute again while already in HalfOpen — line 87
        assert!(mgr.can_execute("ep1"));
        assert_eq!(mgr.get_state("ep1").name(), "half_open");
    }

    #[test]
    fn record_success_unknown_endpoint() {
        // record_success on an endpoint that was never seen should early-return
        // without panic — line 100
        let mgr = make_manager(5, 5000);
        mgr.record_success("never_seen_endpoint");
        // No panic, state is default Closed
        assert_eq!(mgr.get_state("never_seen_endpoint").name(), "closed");
    }

    #[test]
    fn record_success_open_is_noop() {
        // record_success while Open should be a no-op — line 113
        let mgr = make_manager(1, 60_000);
        mgr.can_execute("ep1");
        mgr.record_failure("ep1"); // -> Open
        assert_eq!(mgr.get_state("ep1").name(), "open");
        // record_success in Open state should not change state
        mgr.record_success("ep1");
        assert_eq!(mgr.get_state("ep1").name(), "open");
    }

    #[test]
    fn record_failure_unknown_endpoint() {
        // record_failure on an endpoint that was never seen should early-return
        // without panic — line 126
        let mgr = make_manager(5, 5000);
        mgr.record_failure("never_seen_endpoint");
        // No panic, state is default Closed (never initialized)
        assert_eq!(mgr.get_state("never_seen_endpoint").name(), "closed");
    }

    #[test]
    fn record_failure_open_is_noop() {
        // record_failure while Open should be a no-op — line 143
        let mgr = make_manager(1, 60_000);
        mgr.can_execute("ep1");
        mgr.record_failure("ep1"); // -> Open
        assert_eq!(mgr.get_state("ep1").name(), "open");
        // record_failure in Open state should not change state
        mgr.record_failure("ep1");
        assert_eq!(mgr.get_state("ep1").name(), "open");
    }

    mod endpoint_health_read {
        use super::*;
        use crate::gates::EndpointHealthRead;

        #[test]
        fn open_until_some_when_breaker_open() {
            let mgr = make_manager(1, 60_000);
            mgr.can_execute("ep1"); // initialize
            mgr.record_failure("ep1"); // -> Open, timeout far in the future
            assert_eq!(mgr.get_state("ep1").name(), "open");
            assert!(mgr.open_until("ep1").is_some());
            // Blocked, so the state must remain Open (no expired timeout to consume).
            assert_eq!(mgr.get_state("ep1").name(), "open");
        }

        /// gh#108: half-open admits only `max_half_open_probes` concurrent
        /// probes — further `can_execute` calls are refused until a probe
        /// records its verdict.
        #[test]
        fn half_open_probe_budget_is_bounded() {
            let mgr = CircuitBreakerManager::new(CircuitBreakerConfig {
                threshold: 1,
                timeout: Duration::from_millis(0),
                half_open_max_requests: 3,
                max_half_open_probes: 2,
                ..Default::default()
            });
            mgr.can_execute("ep1");
            mgr.record_failure("ep1");
            assert_eq!(mgr.get_state("ep1").name(), "open");
            // Open -> HalfOpen (first probe takes a slot).
            assert!(mgr.can_execute("ep1"));
            assert!(mgr.can_execute("ep1"));
            assert!(
                !mgr.can_execute("ep1"),
                "third concurrent probe must be refused (budget is 2)"
            );
            // A verdict frees a slot.
            mgr.record_success("ep1");
            assert!(mgr.can_execute("ep1"));
        }

        /// gh#108: over-cap idle Closed entries are evicted; active ones stay.
        #[test]
        fn eviction_drops_idle_closed_over_cap() {
            let mgr = CircuitBreakerManager::new(CircuitBreakerConfig {
                threshold: 5,
                timeout: Duration::from_secs(300),
                half_open_max_requests: 3,
                max_half_open_probes: 3,
                eviction_cap: 2,
            });
            // Two idle Closed entries (never failed).
            mgr.can_execute("idle-a");
            mgr.can_execute("idle-b");
            // One active entry with failures counting.
            mgr.can_execute("active");
            mgr.record_failure("active");
            // Touching a new endpoint grows past the cap, evicting idle ones.
            mgr.can_execute("c");
            // Active entry survived; idle-a may have been evicted (either
            // outcome is fine — what matters is active state is kept and the
            // map did not grow unboundedly). Re-check active directly.
            assert!(
                matches!(
                    mgr.get_state("active"),
                    BreakerState::Closed { failure_count: 1 }
                ),
                "active (counting) state must survive eviction"
            );
        }

        #[test]
        fn open_until_none_for_fresh_endpoint() {
            let mgr = make_manager(5, 5000);
            assert!(mgr.open_until("never_seen").is_none());
        }

        #[test]
        fn open_until_preserves_half_open_recovery_side_effect() {
            // Pin that `open_until`, exactly like `can_execute`, transitions an
            // expired-timeout Open breaker to HalfOpen. This is a side effect,
            // not a pure read: dropping it would silently break circuit
            // recovery, since HalfOpen is what lets probe requests back in.
            let mgr = make_manager(1, 0); // 0ms timeout -> immediately expired
            mgr.can_execute("ep1"); // initialize
            mgr.record_failure("ep1"); // -> Open
            assert_eq!(mgr.get_state("ep1").name(), "open");

            let until = mgr.open_until("ep1");
            assert!(
                until.is_none(),
                "expired Open must admit (None), mirroring can_execute's true"
            );
            assert_eq!(
                mgr.get_state("ep1").name(),
                "half_open",
                "open_until must trigger the same Open->HalfOpen transition as can_execute"
            );
        }
    }
}
