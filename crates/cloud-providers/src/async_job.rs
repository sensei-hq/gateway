use std::time::Duration;

use kernel::types::config::RouterConfig;
use kernel::types::error::GatewayError;

/// Default poll interval (seconds) when the operator doesn't override it.
const DEFAULT_POLL_INTERVAL_SECS: u64 = 3;
/// Fallback max-wait ceiling (seconds) used when `RouterConfig.timeout_ms`
/// is unset. Overridable per-router via `timeout_ms`; this const is only a
/// last-resort default, never a hard cap.
const DEFAULT_MAX_WAIT_SECS: u64 = 300;
/// Optional `RouterConfig.headers` hint to override the poll interval, in
/// milliseconds, without touching `timeout_ms`.
const POLL_INTERVAL_HEADER: &str = "x-poll-interval-ms";

/// Configuration for async job polling.
pub struct JobConfig {
    /// How often to check status.
    pub poll_interval: Duration,
    /// Max total wait time before timeout.
    pub max_wait: Duration,
}

impl Default for JobConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(DEFAULT_POLL_INTERVAL_SECS),
            max_wait: Duration::from_secs(DEFAULT_MAX_WAIT_SECS),
        }
    }
}

impl JobConfig {
    /// Derive polling parameters from a [`RouterConfig`] so operators can
    /// tune long-running media jobs (video generation routinely exceeds a
    /// few minutes) without rebuilding the library.
    ///
    /// - `max_wait` follows `config.timeout_ms`, falling back to the
    ///   `DEFAULT_MAX_WAIT_SECS` default when `timeout_ms` is unset.
    /// - `poll_interval` stays at the `DEFAULT_POLL_INTERVAL_SECS`
    ///   default unless the operator sets the `POLL_INTERVAL_HEADER`
    ///   (`x-poll-interval-ms`) hint on the router config. Non-numeric or
    ///   zero values fall back to the default.
    pub fn from_config(config: &RouterConfig) -> Self {
        let max_wait = config
            .timeout_ms
            .map(Duration::from_millis)
            .unwrap_or_else(|| Duration::from_secs(DEFAULT_MAX_WAIT_SECS));
        let poll_interval = config
            .headers
            .get(POLL_INTERVAL_HEADER)
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(Duration::from_millis)
            .unwrap_or_else(|| Duration::from_secs(DEFAULT_POLL_INTERVAL_SECS));
        Self {
            poll_interval,
            max_wait,
        }
    }
}

/// A polled async-job status that decides its own terminal outcome: `Ok(Some(self))` when the
/// job has succeeded, `Err(..)` when it terminally failed, `Ok(None)` while still running —
/// exactly the shape [`poll_until_complete`] expects. Implementing this on each provider's
/// status type keeps the terminal-state vocabulary that genuinely differs per provider (the
/// status field name, the success/failure tokens, the failure message) on the type, while the
/// poll-loop plumbing stays shared and each adapter's poll closure is a uniform two lines.
pub trait JobStatus: Sized {
    /// `adapter` names the provider for the `ProviderError` raised on terminal failure.
    fn terminal_outcome(self, adapter: &str) -> Result<Option<Self>, GatewayError>;
}

/// Poll a job until completion or timeout.
///
/// `check_status` returns `Ok(Some(result))` when done, `Ok(None)` when still
/// processing, or `Err` on failure.
///
/// A throttled poll (`GatewayError::RateLimit`) is not a failure of the job: the provider
/// accepted it and it is still running, so the poll is asked again after the wait
/// `throttle_wait` allows. Only a throttle whose wait does not fit in what is left of
/// `max_wait` is returned, so a poll that is throttled until the budget is spent ends as
/// that `RateLimit` and not as a `Timeout`. Returning it earlier would abandon a job the
/// provider bills for, and the gateway answers a `RateLimit` by starting the job again on
/// its next candidate. Every other `Err` ends the wait at once.
pub async fn poll_until_complete<T, F, Fut>(
    config: &JobConfig,
    mut check_status: F,
) -> Result<T, GatewayError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<T>, GatewayError>>,
{
    let start = std::time::Instant::now();
    // The throttle the last poll was answered with, while it is the latest answer. A
    // wait that fitted the budget can still overrun it by the sleep's own slack, and
    // what stopped the job then is the throttle, not a job that ran too long.
    let mut throttled: Option<GatewayError> = None;
    loop {
        if start.elapsed() > config.max_wait {
            return Err(throttled.unwrap_or_else(|| GatewayError::Timeout {
                adapter: "video".into(),
                model: String::new(),
                duration_ms: start.elapsed().as_millis() as u64,
            }));
        }
        match check_status().await {
            Ok(Some(result)) => return Ok(result),
            Ok(None) => {
                throttled = None;
                tokio::time::sleep(config.poll_interval).await;
            }
            Err(refused) => match throttle_wait(config, start, &refused) {
                Some(wait) => {
                    tokio::time::sleep(wait).await;
                    throttled = Some(refused);
                }
                None => return Err(refused),
            },
        }
    }
}

/// Make one request of an accepted job, such as fetching its result, asking again when
/// the provider throttles it.
///
/// `started` is when the job's wait began and `config.max_wait` is counted from it, so the
/// request shares the budget the poll loop ran under. A throttle is waited out as in
/// [`poll_until_complete`]; any other outcome is returned as it is.
pub async fn retry_while_throttled<T, F, Fut>(
    config: &JobConfig,
    started: std::time::Instant,
    mut request: F,
) -> Result<T, GatewayError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, GatewayError>>,
{
    loop {
        match request().await {
            Err(refused) => match throttle_wait(config, started, &refused) {
                Some(wait) => tokio::time::sleep(wait).await,
                None => return Err(refused),
            },
            answered => return answered,
        }
    }
}

/// How long to wait before asking again after `refused`, or `None` when it must be
/// returned to the caller.
///
/// Only a throttle is waited out. The wait is the provider's `Retry-After` and never
/// less than the poll interval. `None` when that wait would end after `max_wait`,
/// counted from `started`: no request could follow it, so sleeping would only delay the
/// same `RateLimit`.
fn throttle_wait(
    config: &JobConfig,
    started: std::time::Instant,
    refused: &GatewayError,
) -> Option<Duration> {
    let GatewayError::RateLimit { retry_after_ms, .. } = refused else {
        return None;
    };
    let asked = retry_after_ms
        .map(Duration::from_millis)
        .unwrap_or_default();
    let wait = asked.max(config.poll_interval);
    (started.elapsed().saturating_add(wait) <= config.max_wait).then_some(wait)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn router_config(timeout_ms: Option<u64>, headers: HashMap<String, String>) -> RouterConfig {
        RouterConfig {
            adapter: None,
            plane: Default::default(),
            url: "https://api.example.com".to_string(),
            api_key_env: None,
            api_key: None,
            bearer_token: None,
            enabled: true,
            timeout_ms,
            headers,
        }
    }

    #[test]
    fn from_config_maps_timeout_ms_into_max_wait() {
        // A long-running video job: operator bumps timeout_ms to 20 min.
        let config = router_config(Some(1_200_000), HashMap::new());
        let job = JobConfig::from_config(&config);
        assert_eq!(job.max_wait, Duration::from_millis(1_200_000));
        // Poll interval keeps the default when no hint is present.
        assert_eq!(
            job.poll_interval,
            Duration::from_secs(DEFAULT_POLL_INTERVAL_SECS)
        );
    }

    #[test]
    fn from_config_falls_back_to_default_max_wait_when_timeout_unset() {
        let config = router_config(None, HashMap::new());
        let job = JobConfig::from_config(&config);
        assert_eq!(job.max_wait, Duration::from_secs(DEFAULT_MAX_WAIT_SECS));
    }

    #[test]
    fn from_config_honours_poll_interval_header_hint() {
        let headers = HashMap::from([(POLL_INTERVAL_HEADER.to_string(), "500".to_string())]);
        let config = router_config(Some(60_000), headers);
        let job = JobConfig::from_config(&config);
        assert_eq!(job.poll_interval, Duration::from_millis(500));
        assert_eq!(job.max_wait, Duration::from_millis(60_000));
    }

    #[test]
    fn from_config_ignores_invalid_poll_interval_hint() {
        // Non-numeric and zero values fall back to the default rather
        // than producing a busy-loop or a parse panic.
        for bad in ["nonsense", "0", "-5"] {
            let headers = HashMap::from([(POLL_INTERVAL_HEADER.to_string(), bad.to_string())]);
            let config = router_config(None, headers);
            let job = JobConfig::from_config(&config);
            assert_eq!(
                job.poll_interval,
                Duration::from_secs(DEFAULT_POLL_INTERVAL_SECS),
                "input {bad:?} should fall back to default",
            );
        }
    }

    #[tokio::test]
    async fn poll_completes_immediately() {
        let config = JobConfig {
            poll_interval: Duration::from_millis(10),
            max_wait: Duration::from_secs(5),
        };

        let result = poll_until_complete(&config, || async { Ok(Some(42u32)) }).await;

        assert_eq!(result.unwrap(), 42);
    }

    #[tokio::test]
    async fn poll_completes_after_retries() {
        let config = JobConfig {
            poll_interval: Duration::from_millis(10),
            max_wait: Duration::from_secs(5),
        };

        let counter = Arc::new(AtomicU32::new(0));
        let counter_clone = counter.clone();

        let result = poll_until_complete(&config, move || {
            let counter = counter_clone.clone();
            async move {
                let count = counter.fetch_add(1, Ordering::SeqCst);
                if count >= 3 {
                    Ok(Some("done".to_string()))
                } else {
                    Ok(None)
                }
            }
        })
        .await;

        assert_eq!(result.unwrap(), "done");
        assert!(counter.load(Ordering::SeqCst) >= 4);
    }

    #[tokio::test]
    async fn poll_times_out() {
        let config = JobConfig {
            poll_interval: Duration::from_millis(10),
            max_wait: Duration::from_millis(50),
        };

        let result: Result<String, _> = poll_until_complete(&config, || async {
            Ok::<Option<String>, GatewayError>(None)
        })
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, GatewayError::Timeout { .. }),
            "expected Timeout error, got: {err:?}",
        );
    }

    /// What a provider answers when it throttles a request, with the `Retry-After` it sent.
    fn throttled(retry_after_ms: Option<u64>) -> GatewayError {
        GatewayError::RateLimit {
            adapter: "video".into(),
            retry_after_ms,
        }
    }

    /// A poll that answers each of `answers` in turn and counts how often it was asked.
    /// Asked again after the last one, it reports the job as still running.
    struct ScriptedPoll {
        answers: std::sync::Mutex<std::collections::VecDeque<Result<Option<u32>, GatewayError>>>,
        asked: AtomicU32,
    }

    impl ScriptedPoll {
        fn new(answers: Vec<Result<Option<u32>, GatewayError>>) -> Self {
            Self {
                answers: std::sync::Mutex::new(answers.into()),
                asked: AtomicU32::new(0),
            }
        }

        async fn ask(&self) -> Result<Option<u32>, GatewayError> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.answers.lock().unwrap().pop_front().unwrap_or(Ok(None))
        }

        fn asked(&self) -> u32 {
            self.asked.load(Ordering::SeqCst)
        }
    }

    /// A budget long enough that no test here reaches it by waiting out a short throttle.
    fn roomy() -> JobConfig {
        JobConfig {
            poll_interval: Duration::from_millis(5),
            max_wait: Duration::from_secs(5),
        }
    }

    #[tokio::test]
    async fn a_throttled_poll_is_waited_out_and_the_job_completes() {
        // A 429 on a status check says nothing about the job: it was accepted and is
        // still running. Ending the wait there abandons a job the provider will bill.
        let poll = ScriptedPoll::new(vec![
            Err(throttled(None)),
            Err(throttled(Some(10))),
            Ok(Some(42)),
        ]);

        let result = poll_until_complete(&roomy(), || poll.ask()).await;

        assert_eq!(
            result.ok(),
            Some(42),
            "the job finished and its result is returned"
        );
        assert_eq!(poll.asked(), 3, "each throttle is followed by another poll");
    }

    #[tokio::test]
    async fn a_throttled_poll_waits_as_long_as_the_provider_asked() {
        let poll = ScriptedPoll::new(vec![Err(throttled(Some(150))), Ok(Some(1))]);
        let started = std::time::Instant::now();

        let result = poll_until_complete(&roomy(), || poll.ask()).await;

        assert_eq!(result.ok(), Some(1));
        assert!(
            started.elapsed() >= Duration::from_millis(150),
            "the next poll honours Retry-After, not the 5ms poll interval; waited {:?}",
            started.elapsed(),
        );
    }

    #[tokio::test]
    async fn a_throttle_that_never_clears_ends_as_the_rate_limit_not_a_timeout() {
        // Polled again and again inside the budget, and when the budget cannot hold
        // another wait the caller is told what stopped it: the provider's throttle.
        let config = JobConfig {
            poll_interval: Duration::from_millis(10),
            max_wait: Duration::from_millis(80),
        };
        let asked = AtomicU32::new(0);

        let result: Result<u32, _> = poll_until_complete(&config, || async {
            asked.fetch_add(1, Ordering::SeqCst);
            Err(throttled(None))
        })
        .await;

        let err = result.unwrap_err();
        assert!(
            matches!(err, GatewayError::RateLimit { .. }),
            "expected the RateLimit, got: {err:?}",
        );
        assert!(
            asked.load(Ordering::SeqCst) > 1,
            "the throttle is waited out while the budget lasts, asked {} time(s)",
            asked.load(Ordering::SeqCst),
        );
    }

    #[tokio::test]
    async fn a_throttle_longer_than_the_budget_is_returned_at_once() {
        // Retry-After reaches past max_wait, so no poll can follow it. Sleeping until
        // the budget ran out would only delay the same answer.
        let config = JobConfig {
            poll_interval: Duration::from_millis(5),
            max_wait: Duration::from_secs(5),
        };
        let poll = ScriptedPoll::new(vec![Err(throttled(Some(7_000)))]);

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            poll_until_complete(&config, || poll.ask()),
        )
        .await
        .expect("returned without waiting");

        let err = result.unwrap_err();
        assert!(
            matches!(
                err,
                GatewayError::RateLimit {
                    retry_after_ms: Some(7_000),
                    ..
                }
            ),
            "expected the RateLimit carrying its Retry-After, got: {err:?}",
        );
        assert_eq!(poll.asked(), 1);
    }

    #[tokio::test]
    async fn only_a_throttle_is_waited_out() {
        // A rejected key, an unpaid account, a forbidden request and a server fault
        // are not "still running": each ends the wait on the first answer.
        let refusals = [
            GatewayError::Authentication {
                adapter: "video".into(),
                message: "bad key".into(),
            },
            GatewayError::ProviderError {
                adapter: "video".into(),
                message: "payment required".into(),
                status: Some(402),
            },
            GatewayError::ProviderError {
                adapter: "video".into(),
                message: "forbidden".into(),
                status: Some(403),
            },
            GatewayError::ProviderError {
                adapter: "video".into(),
                message: "boom".into(),
                status: Some(500),
            },
        ];
        for refusal in refusals {
            let expected = refusal.to_string();
            let poll = ScriptedPoll::new(vec![Err(refusal)]);

            let result = poll_until_complete(&roomy(), || poll.ask()).await;

            assert_eq!(result.unwrap_err().to_string(), expected);
            assert_eq!(poll.asked(), 1, "{expected} must not be polled again");
        }
    }

    #[tokio::test]
    async fn a_throttled_request_of_an_accepted_job_is_asked_again() {
        // fal's result fetch runs after the job has finished. A 429 there must not
        // throw the finished job away.
        let asked = AtomicU32::new(0);

        let result = retry_while_throttled(&roomy(), std::time::Instant::now(), || async {
            if asked.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(throttled(None))
            } else {
                Ok("the result")
            }
        })
        .await;

        assert_eq!(result.ok(), Some("the result"));
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_throttled_request_shares_the_budget_the_job_started_under() {
        // The job began almost max_wait ago: another wait does not fit, so the throttle
        // is returned on the first answer.
        let config = JobConfig {
            poll_interval: Duration::from_millis(200),
            max_wait: Duration::from_secs(5),
        };
        let started = std::time::Instant::now()
            .checked_sub(Duration::from_millis(4_900))
            .expect("the clock is older than five seconds");
        let asked = AtomicU32::new(0);

        let result: Result<u32, _> = retry_while_throttled(&config, started, || async {
            asked.fetch_add(1, Ordering::SeqCst);
            Err(throttled(None))
        })
        .await;

        assert!(matches!(
            result.unwrap_err(),
            GatewayError::RateLimit { .. }
        ));
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_request_of_an_accepted_job_returns_any_other_refusal_at_once() {
        let asked = AtomicU32::new(0);

        let result: Result<u32, _> =
            retry_while_throttled(&roomy(), std::time::Instant::now(), || async {
                asked.fetch_add(1, Ordering::SeqCst);
                Err(GatewayError::Authentication {
                    adapter: "video".into(),
                    message: "bad key".into(),
                })
            })
            .await;

        assert!(matches!(
            result.unwrap_err(),
            GatewayError::Authentication { .. }
        ));
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }
}
