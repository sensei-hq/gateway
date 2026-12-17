use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::capability::Capability;
use super::cost::{Cost, CostEstimate, TokenUsage};
use super::credential::CredentialSource;
use super::request::RankingSource;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TraceStatus {
    Success,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptStatus {
    Success,
    Failed,
}

/// Where one step ran (gh#37): which [`Plane`](super::config::Plane) and, when the deployment knows
/// it, the provider region. Carries no secrets — it is a routing fact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionLocation {
    pub plane: super::config::Plane,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attempt {
    pub sequence: u8,
    pub adapter: String,
    pub model: String,
    pub api_model_id: String,
    pub status: AttemptStatus,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<TokenUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub fallback_triggered: bool,
    /// Where this attempt ran (the chain entry's [`Plane`](super::config::Plane), region when
    /// known). `None` on traces written before gh#37 (or when the entry left
    /// no plane to record) — `#[serde(default)]` keeps old rows readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<ExecutionLocation>,
    /// Whose credential this attempt was configured to present (gh#240).
    /// `None` on traces written before gh#240, and on an attempt refused
    /// before its credential was resolved. Omitted from JSON when `None`, so a
    /// trace without one is written as it was before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_source: Option<CredentialSource>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateInfo {
    pub model: String,
    pub router: String,
    pub priority: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkippedInfo {
    pub model: String,
    pub router: String,
    pub reason: String,
}

/// Why the candidates came out in the order they did (SP-ROUTE-1).
///
/// Recorded because the default strategy is a WEIGHTED DRAW: without the
/// weights and their inputs, "why did it pick the expensive one" has no answer
/// in a bug report, and a weighted router is otherwise unfalsifiable in
/// production — two identical requests may legitimately route differently, so
/// there is nothing to re-run and compare against.
///
/// Delivered on the three artefacts that carry it: on
/// [`InferenceResponse::routing`] for a unary call, on [`StreamEvent::Done`] for
/// a streamed one — since SP-ROUTE-1.2, the same decision value rather than a
/// second derivation of it — and, since System One §9.6, on
/// [`ExecutionTrace::routing`], which the engine persists alongside the call
/// row. The one qualification is a store: no `GatewayStore`, no trace.
///
/// [`InferenceResponse::routing`]: super::request::InferenceResponse::routing
/// [`StreamEvent::Done`]: super::request::StreamEvent#variant.Done
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RoutingDecision {
    /// Read from `RoutingStrategy::name()` — the strategy that actually ran,
    /// not a re-derivation from the request. One of `grouped_weighted`,
    /// `price`, `latency`, `throughput` (or `priority` for the retained
    /// baseline).
    pub strategy: String,
    /// Whether a metric sort found too few samples to reorder anything, so it
    /// degraded to priority order.
    ///
    /// The single most important thing this record can say out loud: a
    /// `sort: latency` that silently returns priority order looks, from the
    /// outside, exactly like a `sort: latency` that was ignored.
    pub degraded: bool,
    /// The candidates in the order the engine would try them — i.e. AFTER any
    /// `order` re-rank, not merely as the strategy left them.
    ///
    /// "Would", not "will": this is the order selection handed the walk, and
    /// the walk may end before the tail is reached. `allow_fallback: false`
    /// attempts only the first entry, and a terminal error (a 401, or exhausted
    /// credits) stops the walk where it stands. Read it as the ranking, not as
    /// a record of what was attempted — `attempts` is that record.
    pub order: Vec<RoutedCandidate>,
    /// The measured order this call was given, when it was given one.
    ///
    /// `None` means the caller supplied no [`Ranking`](super::request::Ranking)
    /// — the sequence is the one the strategy and any authored `order`
    /// produced, exactly as before this field existed. `Some` says the final
    /// sequence was permuted by measurement, and why, so "why did this run use
    /// the 9B model" stays answerable from the trace alone.
    ///
    /// `unmatched` is the interesting half in production: an artifact's roster
    /// drifts from a deployment's availability, so a ref the deployment cannot
    /// answer is normal and recorded rather than rejected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ranking: Option<RankingApplied>,
}

/// What a [`Ranking`](super::request::Ranking) did to one selection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RankingApplied {
    /// Echoed from the ranking — the task category it was measured for.
    pub category: String,
    /// Echoed from the ranking: artifact, revision, generation time. Recorded,
    /// never consulted for ordering.
    pub source: Option<RankingSource>,
    /// How many of the ranking's refs an admitted candidate answered.
    ///
    /// A COUNT OF REFS, not of candidates: several candidates can match one
    /// ref (a router-wide ref names them all), and `preferred.len() -
    /// matched` is the number of refs in `unmatched`.
    pub matched: usize,
    /// Refs no admitted candidate answered, in the ranking's own order.
    pub unmatched: Vec<String>,
}

/// One candidate's place in a [`RoutingDecision`], and the inputs that put it
/// there.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RoutedCandidate {
    /// `"{router}:{model}"`.
    pub endpoint: String,
    pub priority: u8,
    /// Estimated cost; `None` for an unpriced (free) candidate.
    pub cost: Option<f64>,
    /// Windowed success rate. `None` when unmeasured — which is NOT the same as
    /// `Some(0.0)`, and conflating them is how a healthy fleet gets routed as
    /// though every provider were dead. `None` also when the strategy that ran
    /// does not consult reliability at all (every sort but the default).
    pub reliability: Option<f64>,
    /// The draw weight, when the weighted default ran.
    ///
    /// `None` when the candidate never entered a draw: no weighted strategy
    /// ran, or it was free (an unpriced candidate, or one so cheap that
    /// `1/cost²` overflows) and so leads its group outright. `Some(0.0)` is
    /// distinct and meaningful — a candidate with a real weight of zero, which
    /// can never be drawn and therefore goes last.
    pub weight: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionTrace {
    pub request_id: String,
    pub capability: Capability,
    pub status: TraceStatus,
    pub duration_ms: u64,
    pub candidates: Vec<CandidateInfo>,
    pub skipped: Vec<SkippedInfo>,
    pub attempts: Vec<Attempt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_cost: Option<CostEstimate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_cost: Option<Cost>,
    /// Why the candidates came out in this order (SP-ROUTE-1 AC10).
    ///
    /// **Written by the engine since System One §9.6 (2026-10-27).** `Gateway`
    /// builds the trace beside the call row it records
    /// (`engine/execute.rs::build_trace`) and persists it best-effort through the
    /// store it was built with, so this field is a delivered surface — that is
    /// the writer SP-ROUTE-1 could not find, and both halves of this field's
    /// earlier "forward provision" note are now false: the type IS constructed in
    /// production, and `insert_execution_trace` HAS a production caller.
    ///
    /// One qualification replaces it, and it is the honest boundary: only a
    /// gateway built with a store writes one, and the API's own routes persist
    /// their traces themselves rather than sharing this writer. A store-less
    /// embedder still reads the decision from [`InferenceResponse::routing`],
    /// which is what a caller has in hand.
    ///
    /// `default` is belt-and-braces, not load-bearing: serde already resolves a
    /// missing field for an `Option<T>` to `None` via `missing_field`. Stated
    /// because the opposite claim is an easy one to make and would mislead the
    /// next person to add an optional field here.
    ///
    /// [`InferenceResponse::routing`]: super::request::InferenceResponse::routing
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<RoutingDecision>,
    /// Where the call was served (gh#37): the successful attempt's
    /// [`ExecutionLocation`], so a ledger row names one plane even when the
    /// chain spanned both. `None` when nothing succeeded or the serving
    /// attempt recorded no location. Per-step truth stays on `attempts`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<ExecutionLocation>,
    pub created_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attempt_serde_roundtrip() {
        let attempt = Attempt {
            sequence: 1,
            adapter: "anthropic".to_string(),
            model: "claude-sonnet".to_string(),
            api_model_id: "claude-3-5-sonnet-20241022".to_string(),
            status: AttemptStatus::Success,
            duration_ms: 1500,
            tokens: Some(TokenUsage {
                input_tokens: 100,
                output_tokens: 50,
                total_tokens: 150,
                cached_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            }),
            cost: Some(0.003),
            error: None,
            fallback_triggered: false,
            location: None,
            credential_source: None,
        };

        let json = serde_json::to_string(&attempt).unwrap();
        let deserialized: Attempt = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.sequence, 1);
        assert_eq!(deserialized.adapter, "anthropic");
        assert_eq!(deserialized.model, "claude-sonnet");
        assert_eq!(deserialized.status, AttemptStatus::Success);
        assert_eq!(deserialized.duration_ms, 1500);
        assert!(deserialized.tokens.is_some());
        assert!(!deserialized.fallback_triggered);
    }

    #[test]
    fn chain_entry_without_plane_defaults_to_cloud() {
        // Configs authored before gh#37 carry no `plane` — they must parse
        // unchanged, as the cloud plane.
        let json = r#"{"model":"m","router":null,"api_model_id":null,"priority":1}"#;
        let entry: super::super::config::ChainEntry = serde_json::from_str(json).unwrap();
        assert_eq!(entry.plane, super::super::config::Plane::Cloud);
    }

    #[test]
    fn chain_entry_plane_roundtrips() {
        let json =
            r#"{"model":"m","router":null,"api_model_id":null,"priority":1,"plane":"local"}"#;
        let entry: super::super::config::ChainEntry = serde_json::from_str(json).unwrap();
        assert_eq!(entry.plane, super::super::config::Plane::Local);
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains(r#""plane":"local""#), "{json}");
    }

    #[test]
    fn attempt_without_location_deserializes_to_none() {
        // Traces written before gh#37 have no `location` — old rows stay readable.
        let json = r#"{"sequence":1,"adapter":"a","model":"m","api_model_id":"m","status":"success","duration_ms":1,"fallback_triggered":false}"#;
        let attempt: Attempt = serde_json::from_str(json).unwrap();
        assert_eq!(attempt.location, None);
    }

    /// An attempt as it was written before gh#240: no `credential_source`.
    const ATTEMPT_BEFORE_GH240: &str = r#"{"sequence":1,"adapter":"a","model":"m","api_model_id":"m","status":"success","duration_ms":1,"fallback_triggered":false}"#;

    #[test]
    fn an_attempt_without_a_credential_source_decodes_and_omits_the_field() {
        let attempt: Attempt = serde_json::from_str(ATTEMPT_BEFORE_GH240).unwrap();
        assert_eq!(attempt.credential_source, None);
        assert_eq!(
            serde_json::to_string(&attempt).unwrap(),
            ATTEMPT_BEFORE_GH240,
            "an attempt with no source is written byte for byte as it was before the field existed"
        );
    }

    #[test]
    fn an_attempt_carries_its_credential_source_on_the_wire() {
        let mut attempt: Attempt = serde_json::from_str(ATTEMPT_BEFORE_GH240).unwrap();
        attempt.credential_source = Some(CredentialSource::Caller);

        let json = serde_json::to_string(&attempt).unwrap();
        assert!(json.contains(r#""credential_source":"caller""#), "{json}");
        let back: Attempt = serde_json::from_str(&json).unwrap();
        assert_eq!(back.credential_source, Some(CredentialSource::Caller));
    }

    #[test]
    fn execution_location_roundtrips() {
        let loc = ExecutionLocation {
            plane: super::super::config::Plane::Local,
            region: Some("edge-1".to_string()),
        };
        let json = serde_json::to_string(&loc).unwrap();
        let back: ExecutionLocation = serde_json::from_str(&json).unwrap();
        assert_eq!(back, loc);
        // Bare plane, no region: region is omitted on the wire.
        let loc2 = ExecutionLocation {
            plane: super::super::config::Plane::Cloud,
            region: None,
        };
        let json = serde_json::to_string(&loc2).unwrap();
        assert!(!json.contains("region"), "{json}");
    }

    #[test]
    fn trace_status_serde() {
        let status = TraceStatus::Failed;
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(json, r#""failed""#);

        let status = TraceStatus::Success;
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(json, r#""success""#);
    }
}
