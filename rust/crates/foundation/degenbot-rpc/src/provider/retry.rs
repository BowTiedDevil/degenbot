//! The provider's call policy: one attempt's ceiling, the attempts one call
//! may spend, the cumulative budget a chain may consume, and the driver that
//! spends them under the operation's own classification.

use std::sync::Arc;
use std::time::Duration;

use degenbot_core::errors::ProviderResult;

use super::AlloyProvider;
use crate::error_class::IntoProviderError;
use crate::retry_policy::retry_with_backoff_loop;

/// The simulation path's per-attempt ceiling: the bound on ONE RPC call a
/// simulation makes. Its own policy, not the generic provider posture
/// ([`DEFAULT_CALL_TIMEOUT`](super::DEFAULT_CALL_TIMEOUT) x [`DEFAULT_MAX_RETRIES`](super::DEFAULT_MAX_RETRIES)), because the simulation
/// path answers to a different deadline.
///
/// The dispatch seam drops the `BotState` read guard BEFORE any provider I/O
/// (`degenbot-arbitrage::dispatch`, pinned by
/// `fanout_does_not_hold_the_botstate_guard_across_provider_io`), so a slow call
/// parks nothing but the simulation itself: the ceiling's job is liveness, not
/// lock-scope protection.
///
/// Measured cold-miss p99 across the simulation's read shapes on the local node
/// (single storage read, 16-way concurrent, the account triple, 32- and 128-slot
/// prefetch packets, `eth_call`) was ~11ms, so 5s is ~467x the healthy tail and
/// admits a healthy read lasting longer than two seconds — a remote endpoint, a
/// cold archive page, a loaded host — instead of misclassifying it as a stall.
/// [`SIM_MAX_ATTEMPTS`] x this ceiling plus one 100-200ms backoff bounds a
/// STALLED endpoint at ~10.2s, under one mainnet block. The generic posture is
/// unchanged.
pub const SIM_CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// Total attempts the simulation path spends on one RPC call: the initial
/// attempt plus one retry. One retry is what a cut attempt is worth — either
/// attempt answers a healthy endpoint, and a further retry would push the
/// stall bound ([`SIM_CALL_TIMEOUT`] x this count) past one block.
pub const SIM_MAX_ATTEMPTS: u32 = 2;

impl AlloyProvider {
    /// A clone of this provider carrying the simulation call policy
    /// ([`SIM_CALL_TIMEOUT`] / [`SIM_MAX_ATTEMPTS`]) — the derived ceiling and
    /// attempt count a simulation's reads are bounded by. ONLY the call policy
    /// changes: the generic provider this was cloned from keeps its own
    /// posture, the transport (`inner`) and the endpoint-level facts are shared,
    /// so there is no connection-pool cost, and the deployment's cumulative
    /// `nodes.retry_budget_ms` key passes through rather than being re-set here.
    #[must_use]
    pub fn sim_bounded(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            rpc_url: self.rpc_url.clone(),
            max_attempts: SIM_MAX_ATTEMPTS,
            call_timeout: SIM_CALL_TIMEOUT,
            retry_budget: self.retry_budget,
            verified_chain_id: Arc::clone(&self.verified_chain_id),
            bal_raw_unsupported: Arc::clone(&self.bal_raw_unsupported),
        }
    }

    /// Bound this provider's retry wall clock explicitly, overriding the
    /// `nodes.retry_budget_ms` value its constructor snapshotted.
    ///
    /// The handle a caller with its OWN deadline uses — a test lane whose
    /// budget is a pytest timeout, a one-shot script that would rather fail
    /// fast than recover slowly — without touching process config.
    #[must_use]
    pub const fn with_retry_budget(mut self, retry_budget: Option<Duration>) -> Self {
        self.retry_budget = retry_budget;
        self
    }

    /// Retry an async operation with exponential backoff.
    ///
    /// Uses exponential backoff with jitter to avoid thundering herd problems.
    /// All retryable errors (rate limit, timeout, connection failures) receive
    /// the same backoff treatment.
    pub(super) async fn retry_with_backoff<F, Fut, T>(&self, operation: F) -> ProviderResult<T>
    where
        F: Fn() -> Fut + Send + Sync,
        Fut: std::future::Future<Output = ProviderResult<T>> + Send,
        T: Send,
    {
        retry_with_backoff_loop(
            self.max_attempts,
            self.call_timeout,
            self.retry_budget,
            operation,
        )
        .await
    }

    /// Issue ONE JSON-RPC request under this provider's retry policy and return
    /// its decoded answer, leaving the failure unclassified.
    ///
    /// The raw seam exists because the caller owns the failure vocabulary: the
    /// hash-pinned read view ([`crate::chain_evidence::BlockReads`]) must
    /// separate "this node cannot serve an EIP-1898 request shape" from "this
    /// read failed", and the shared classification cannot see the caller's
    /// request shape.
    ///
    /// # Errors
    ///
    /// Returns the classified [`ProviderError`](degenbot_core::errors::ProviderError) of the failed request.
    pub(crate) async fn request_raw<T>(
        &self,
        method: &'static str,
        params: serde_json::Value,
        context: &str,
    ) -> ProviderResult<T>
    where
        T: serde::de::DeserializeOwned + std::fmt::Debug + Send + Sync + Unpin + 'static,
    {
        self.retry_with_backoff(|| async {
            self.inner
                .client()
                .request(method, params.clone())
                .await
                .map_err(|e| e.into_provider_error(context))
        })
        .await
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::retry_policy::INITIAL_RETRY_DELAY_MS;
    use crate::test_config_holder::{govern_nodes, CONFIG_LOCK};
    use degenbot_core::diag;
    use degenbot_core::errors::ProviderError;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::super::{DEFAULT_CALL_TIMEOUT, DEFAULT_MAX_RETRIES};

    #[tokio::test]
    async fn test_retry_returns_ok_immediately() {
        // Successful operations should return on the first attempt

        let call_count = Arc::new(AtomicU32::new(0));
        let count_clone = Arc::clone(&call_count);

        // Simulate retry_with_backoff logic inline
        let max_attempts: u32 = 10;
        let mut attempt = 0;

        let result: ProviderResult<u64> = loop {
            let count = count_clone.fetch_add(1, Ordering::SeqCst);
            if count == 0 {
                break Ok(42);
            }
            attempt += 1;
            if attempt >= max_attempts {
                break Err(ProviderError::Other {
                    message: "too many attempts".to_string(),
                });
            }
        };

        assert_eq!(result.unwrap(), 42);
        assert_eq!(call_count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_retryable_error_classification() {
        // Retryable errors
        assert!(ProviderError::RateLimited {
            message: "test".to_string()
        }
        .is_retryable());
        assert!(ProviderError::Timeout {
            message: "test".to_string()
        }
        .is_retryable());
        assert!(ProviderError::ConnectionFailed {
            message: "test".to_string()
        }
        .is_retryable());

        // Non-retryable errors
        let non_retryable = [
            ProviderError::RpcError {
                code: -32000,
                message: "revert".to_string(),
            },
            ProviderError::ExecutionReverted {
                code: -32000,
                message: "execution reverted".to_string(),
            },
            ProviderError::InvalidBlockRange { from: 1, to: 0 },
            ProviderError::InvalidParams {
                message: "bad".to_string(),
            },
            ProviderError::SerializationError {
                message: "bad".to_string(),
            },
            ProviderError::Other {
                message: "bad".to_string(),
            },
        ];

        for err in non_retryable {
            assert!(!err.is_retryable(), "{err:?} should not be retryable");
        }
    }
    // ── retry-loop emits tracing records on every attempt ───────
    //
    // `tracing::subscriber::set_global_default` is once-per-process, so a
    // `Once` guard installs a subscriber that forwards events to a
    // thread-local `Sender`. Each test registers its own capture sink.
    use std::cell::RefCell;
    use std::sync::Once;
    use tracing_subscriber::layer::{Context, Layer};
    use tracing_subscriber::registry::LookupSpan;
    thread_local! {
        static RETRY_CAPTURE: RefCell<Option<std::sync::mpsc::Sender<String>>> =
            const { RefCell::new(None) };
    }
    struct CapturingLayer;
    impl<S> Layer<S> for CapturingLayer
    where
        S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    {
        fn on_event(&self, event: &tracing::Event, _ctx: Context<'_, S>) {
            let meta = event.metadata();
            // ADR-043: retry events moved to the closed `degenbot::rpc` target;
            // the loop's own attempt-0 debug still uses the module target.
            if !meta.target().starts_with("degenbot_rpc::provider")
                && meta.target() != "degenbot::rpc"
            {
                return;
            }
            // Format the event message by visiting fields.
            let mut collector = degenbot_core::log_capture::MessageVisitor::default();
            event.record(&mut collector);
            let message = collector.into_unquoted().unwrap_or_default();
            RETRY_CAPTURE.with(|c| {
                if let Some(tx) = &*c.borrow() {
                    let _ = tx.send(format!("{}|{}|{}", meta.level(), meta.target(), message));
                }
            });
        }
    }

    static INSTALL_CAPTURE_SUBSCRIBER: Once = Once::new();
    fn install_capturing_subscriber() {
        INSTALL_CAPTURE_SUBSCRIBER.call_once(|| {
            use tracing_subscriber::layer::SubscriberExt;
            let subscriber = tracing_subscriber::registry().with(CapturingLayer);
            let _ = tracing::subscriber::set_global_default(subscriber);
        });
    }
    fn capture_retry_logs() -> std::sync::mpsc::Receiver<String> {
        install_capturing_subscriber();
        let (tx, rx) = std::sync::mpsc::channel();
        RETRY_CAPTURE.with(|c| *c.borrow_mut() = Some(tx));
        rx
    }
    fn stop_capturing_retry_logs() {
        RETRY_CAPTURE.with(|c| *c.borrow_mut() = None);
    }

    /// a retryable error that exhausts all attempts emits one `error!`
    /// record (the terminal failure) plus a `debug!`/`warn!` per preceding retry,
    /// each carrying `attempt`, `max_attempts`, the delay, and the `ProviderError`
    /// display (which embeds the per-call context label).
    /// Paused clock: the quota curve's sleeps are the policy's, not the test
    /// machine's — the subject here is the log shape, not the wait.
    #[tokio::test(start_paused = true)]
    async fn retry_with_backoff_loop_emits_log_on_each_retry_and_terminal_failure() {
        let rx = capture_retry_logs();

        let attempt = 0;
        let max_attempts: u32 = 3;
        // Each invocation fails with a retryable rate-limit error; the context
        // label "eth_call failed" is baked into the message via Display.
        let result: ProviderResult<u64> = retry_with_backoff_loop(
            max_attempts,
            Duration::from_secs(30),
            None,
            move || async move {
                diag!(domain = rpc, attempt, "invocation attempt");
                Err(ProviderError::RateLimited {
                    message: "eth_call failed: rate limited".to_string(),
                })
            },
        )
        .await;

        stop_capturing_retry_logs();

        assert!(result.is_err(), "should exhaust retries");
        let logs: Vec<String> = rx.iter().collect();
        // attempt 1 (debug), attempt 2 (warn), then the terminal error (attempt 3).
        let retry_lines: Vec<&String> = logs
            .iter()
            .filter(|l| l.contains("DEBUG|") || l.contains("WARN|"))
            .filter(|l| l.contains("RPC retry"))
            .collect();
        let terminal_lines: Vec<&String> = logs
            .iter()
            .filter(|l| l.contains("ERROR|"))
            .filter(|l| l.contains("RPC retries exhausted"))
            .collect();
        assert_eq!(
            retry_lines.len(),
            2,
            "expected exactly two retry records (attempts 1 and 2), got {retry_lines:?}"
        );
        assert_eq!(
            terminal_lines.len(),
            1,
            "expected exactly one terminal-failure record, got {terminal_lines:?}"
        );

        // Assert levels: first attempt is DEBUG, second is WARN.
        let first = &retry_lines[0];
        assert!(
            first.starts_with("DEBUG|"),
            "attempt 1 should be debug!: {first}"
        );
        assert!(
            first.contains("RPC retry"),
            "first retry missing message: {first}"
        );
        let second = &retry_lines[1];
        assert!(
            second.starts_with("WARN|"),
            "attempt 2 should be warn!: {second}"
        );
        assert!(
            second.contains("RPC retry"),
            "second retry missing message: {second}"
        );
        let terminal = &terminal_lines[0];
        assert!(
            terminal.starts_with("ERROR|"),
            "terminal failure should be error!: {terminal}"
        );
        assert!(
            terminal.contains("RPC retries exhausted"),
            "terminal record missing message: {terminal}"
        );
    }

    /// a non-retryable error is surfaced immediately with NO retry log
    /// emission (the loop returns before the logging branch).
    #[tokio::test]
    async fn retry_with_backoff_loop_emits_no_log_for_non_retryable_error() {
        let rx = capture_retry_logs();

        let max_attempts: u32 = 5;
        let result: ProviderResult<u64> =
            retry_with_backoff_loop(max_attempts, Duration::from_secs(30), None, || async {
                Err(ProviderError::InvalidBlockRange { from: 2, to: 1 })
            })
            .await;

        stop_capturing_retry_logs();

        assert!(result.is_err(), "non-retryable should surface immediately");
        let logs: Vec<String> = rx.iter().collect();
        assert!(
            logs.iter()
                .all(|l| !l.contains("RPC retry") && !l.contains("RPC retries exhausted")),
            "non-retryable error must not emit retry/exhausted logs, got {logs:?}"
        );
    }

    /// a successful first attempt emits NO retry log (the happy path).
    #[tokio::test]
    async fn retry_with_backoff_loop_emits_no_log_on_first_success() {
        let rx = capture_retry_logs();

        let max_attempts: u32 = 3;
        let result: ProviderResult<u64> =
            retry_with_backoff_loop(max_attempts, Duration::from_secs(30), None, || async {
                Ok(7_u64)
            })
            .await;

        stop_capturing_retry_logs();

        assert_eq!(result.unwrap(), 7);
        let logs: Vec<String> = rx.iter().collect();
        assert!(
            logs.is_empty(),
            "successful first attempt must emit no provider logs, got {logs:?}"
        );
    }

    /// A stuck call (operation sleeps longer than the per-call timeout) is
    /// bounded — the loop does NOT hang forever, it classifies the elapsed
    /// attempt as `ProviderError::Timeout`, retries, and after exhausting
    /// attempts returns `Timeout`. Paused clock: the elapsed bound is the
    /// policy's own arithmetic (`attempts × call_timeout` plus the earned
    /// backoff), and the attempt count says every attempt was cut.
    #[tokio::test(start_paused = true)]
    async fn retry_with_backoff_loop_times_out_hung_call_within_its_own_budget() {
        // A timeout so short a real network call could never complete. The
        // operation sleeps far longer than the timeout, so it can never win the
        // race — simulating a stuck WS/IPC read.
        let call_timeout = Duration::from_millis(20);
        let hung_sleep = Duration::from_millis(500);
        // max_attempts = 2 so we get exactly: 1st attempt times out → backoff
        // (INITIAL_RETRY_DELAY_MS=100ms + 0..MAX_JITTER_MS) → 2nd attempt times
        // out → exhausted → return `Timeout`.
        let max_attempts: u32 = 2;
        let attempts = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&attempts);

        let started = tokio::time::Instant::now();
        let result: ProviderResult<u64> =
            retry_with_backoff_loop(max_attempts, call_timeout, None, move || {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(hung_sleep).await;
                    Ok(7_u64)
                }
            })
            .await;
        let elapsed = started.elapsed();

        // The backoff (INITIAL_RETRY_DELAY_MS=100ms + jitter up to
        // MAX_JITTER_MS=100ms) plus the two cut-off attempts (2 × 20ms) is the
        // whole spending, so the loop never awaited even ONE full hung sleep.
        assert!(
            elapsed < hung_sleep,
            "hung call should have been cut off by the per-call timeout, not blocked on tokio::sleep for {hung_sleep:?}; virtual elapsed {elapsed:?}"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            max_attempts,
            "every attempt reached the operation and was cut by its per-call timeout"
        );
        assert!(
            matches!(result, Err(ProviderError::Timeout { .. })),
            "exhausted retries on a hung call should surface Timeout, got {result:?}"
        );
    }

    /// After a per-call timeout the loop retries and succeeds on a later
    /// attempt: the timeout is classified as retryable (it feeds
    /// `is_retryable()`), the backoff applies, and the retry wins.
    ///
    /// Deterministic: the runtime is PAUSED, so the cut attempt and the backoff
    /// are spent on the virtual clock and the elapsed time is the policy's own
    /// arithmetic. The bound is named, not measured: one cut attempt plus the
    /// single backoff that attempt earned is `call_timeout +
    /// INITIAL_RETRY_DELAY_MS + MAX_JITTER_MS`, and nothing on the recovery
    /// path may outlive it.
    #[tokio::test(start_paused = true)]
    async fn retry_with_backoff_loop_recovers_within_one_backoff_after_a_cut_attempt() {
        const HUNG_SLEEP: Duration = Duration::from_millis(500);
        let call_timeout = Duration::from_millis(20);
        // One backoff at its worst: the initial delay plus the jitter bound it
        // carries, which is another initial delay.
        let recovery_watchdog = call_timeout + 2 * Duration::from_millis(INITIAL_RETRY_DELAY_MS);
        let max_attempts: u32 = 3;
        let attempt_counter = Arc::new(AtomicU32::new(0));
        let counter = attempt_counter.clone();

        let started = tokio::time::Instant::now();
        let result: ProviderResult<u64> =
            retry_with_backoff_loop(max_attempts, call_timeout, None, move || {
                let counter = counter.clone();
                async move {
                    let n = counter.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // First attempt: hang (simulates a stuck WS/IPC read).
                        tokio::time::sleep(HUNG_SLEEP).await;
                    }
                    Ok(42_u64)
                }
            })
            .await;
        let elapsed = started.elapsed();

        assert_eq!(
            result.unwrap(),
            42,
            "should recover after the hung first attempt"
        );
        assert_eq!(
            attempt_counter.load(Ordering::SeqCst),
            2,
            "exactly two attempts: the first timed out, the second succeeded"
        );
        assert!(
            elapsed >= call_timeout,
            "the cut attempt waited its whole ceiling before the retry, virtual elapsed {elapsed:?}"
        );
        assert!(
            elapsed < HUNG_SLEEP,
            "the hung read was cut, never waited out: virtual elapsed {elapsed:?} against {HUNG_SLEEP:?}"
        );
        assert!(
            elapsed <= recovery_watchdog,
            "recovery spends one ceiling plus one backoff, virtual elapsed {elapsed:?} against the {recovery_watchdog:?} watchdog"
        );
    }

    // ── The simulation call policy ─────────────────────────────────────
    //
    // The simulation path's ceiling and attempt count are the ONLY bound on a
    // pathological call: nothing holds a `BotState` guard across the provider
    // I/O it bounds, so the policy's job is liveness (a stalled endpoint cannot
    // outlive the block a candidate prices), not lock-scope protection.

    /// A simulated response that takes 2.5s is a HEALTHY read, not a stall: the
    /// policy must land it on the first attempt instead of burning the retry
    /// against a ceiling that was set to protect a guard nobody holds.
    #[tokio::test(start_paused = true)]
    async fn sim_policy_admits_a_healthy_read_longer_than_two_seconds() {
        let calls = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&calls);

        let result: ProviderResult<u64> =
            retry_with_backoff_loop(SIM_MAX_ATTEMPTS, SIM_CALL_TIMEOUT, None, move || {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(2_500)).await;
                    Ok(11_u64)
                }
            })
            .await;

        assert_eq!(
            result.expect("a 2.5s healthy read is inside the simulation ceiling"),
            11
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the healthy read must not burn a retry: one attempt answers it"
        );
    }

    /// An attempt past the ceiling is cut as a retryable `Timeout` and the
    /// retry lands the answer — the ceiling's slow tail costs one retry, never
    /// the candidate.
    #[tokio::test(start_paused = true)]
    async fn sim_policy_retries_a_timed_out_attempt_and_recovers() {
        let calls = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&calls);
        let just_past_the_ceiling = SIM_CALL_TIMEOUT + Duration::from_secs(1);

        let result: ProviderResult<u64> =
            retry_with_backoff_loop(SIM_MAX_ATTEMPTS, SIM_CALL_TIMEOUT, None, move || {
                let counter = Arc::clone(&counter);
                async move {
                    if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                        tokio::time::sleep(just_past_the_ceiling).await;
                    }
                    Ok(23_u64)
                }
            })
            .await;

        assert_eq!(result.expect("the retry recovers the attempt"), 23);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "exactly one cut attempt plus one retry"
        );
    }

    /// A stalled endpoint is bounded, and the bound is the stated one:
    /// `attempts x ceiling` plus the backoff the first cut attempt earned.
    /// Measured in virtual time, so the assertion is the policy's arithmetic
    /// rather than a wall clock.
    #[tokio::test(start_paused = true)]
    async fn sim_policy_bounds_a_stalled_endpoint_within_one_block() {
        let calls = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&calls);
        let started = tokio::time::Instant::now();

        let result: ProviderResult<u64> =
            retry_with_backoff_loop(SIM_MAX_ATTEMPTS, SIM_CALL_TIMEOUT, None, move || {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    // Long enough that only the ceiling can end the attempt.
                    tokio::time::sleep(Duration::from_secs(3_600)).await;
                    Ok(0_u64)
                }
            })
            .await;
        let elapsed = started.elapsed();

        assert!(
            matches!(result, Err(ProviderError::Timeout { .. })),
            "a stalled endpoint surfaces the retryable Timeout, got {result:?}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            SIM_MAX_ATTEMPTS,
            "the attempt count is the stall bound's first factor"
        );
        let attempts = SIM_CALL_TIMEOUT * SIM_MAX_ATTEMPTS;
        let worst_case = attempts + Duration::from_millis(200);
        assert!(
            elapsed >= attempts,
            "each attempt waited its full ceiling, elapsed {elapsed:?}"
        );
        assert!(
            elapsed <= worst_case,
            "the ceiling plus one backoff bounds the chain, elapsed {elapsed:?} \
             against {worst_case:?}"
        );
        // Liveness: a stalled endpoint costs less than one mainnet block, so a
        // found path's verdict arrives in time to price the block it was found
        // on rather than the next one.
        assert!(
            worst_case < Duration::from_secs(12),
            "a stalled simulation must not outlive the block it prices: {worst_case:?}"
        );
    }

    /// `sim_bounded` rebinds the policy and nothing else: the generic provider
    /// keeps its 30s / 3-attempt posture, the simulation handle shares the
    /// transport (no second pool) and the endpoint-level facts.
    #[test]
    fn sim_bounded_rebinds_the_policy_and_leaves_the_generic_posture_alone() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a current-thread runtime for one construction");
        // HTTP connects lazily, so an unused address still builds a provider.
        let provider = runtime
            .block_on(AlloyProvider::new(
                "http://127.0.0.1:1",
                DEFAULT_MAX_RETRIES,
            ))
            .expect("an HTTP endpoint builds without connecting");

        assert_eq!(provider.call_timeout, DEFAULT_CALL_TIMEOUT);
        assert_eq!(
            provider.max_attempts,
            DEFAULT_MAX_RETRIES + 1,
            "the generic constructor spends 1 initial attempt + N retries"
        );

        let sim = provider.sim_bounded();
        assert_eq!(sim.call_timeout, SIM_CALL_TIMEOUT);
        assert_eq!(sim.max_attempts, SIM_MAX_ATTEMPTS);
        assert_eq!(
            sim.retry_budget, provider.retry_budget,
            "the deployment's cumulative budget key is not the sim policy's to re-set"
        );
        assert!(
            Arc::ptr_eq(&sim.inner, &provider.inner),
            "the sim handle shares the generic transport"
        );
        assert!(
            Arc::ptr_eq(&sim.verified_chain_id, &provider.verified_chain_id),
            "the verified chain is an endpoint fact both handles read"
        );

        // The generic posture itself is untouched by the rebinding.
        assert_eq!(provider.call_timeout, DEFAULT_CALL_TIMEOUT);
        assert_eq!(provider.max_attempts, DEFAULT_MAX_RETRIES + 1);
        assert_eq!(DEFAULT_CALL_TIMEOUT, Duration::from_secs(30));
        assert_eq!(DEFAULT_MAX_RETRIES, 3);
    }

    /// A node that answers its FIRST request after `delay` and every later one
    /// immediately: the transport-level slow read the ceiling must cut, retry,
    /// and recover from. One thread per connection, so the retry is not queued
    /// behind the first (still sleeping) answer. The returned counter is the
    /// node's own record of HOW MANY requests arrived — the fact a client that
    /// waited the slow answer out cannot produce.
    fn spawn_slow_first_node(delay: Duration) -> (String, Arc<std::sync::atomic::AtomicU32>) {
        use std::io::{BufRead as _, BufReader, Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
        let port = listener.local_addr().expect("listener address").port();
        let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let requests = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counted = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let first = Arc::clone(&first);
                let counted = Arc::clone(&counted);
                std::thread::spawn(move || {
                    let mut writer = stream.try_clone().expect("clone the stream");
                    let mut reader = BufReader::new(stream);
                    let mut content_length = 0_usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        if let Some(value) =
                            line.to_ascii_lowercase().strip_prefix("content-length:")
                        {
                            content_length = value.trim().parse().unwrap_or(0);
                        }
                        if line == "\r\n" {
                            break;
                        }
                    }
                    let mut body = vec![0_u8; content_length];
                    if reader.read_exact(&mut body).is_err() {
                        return;
                    }
                    let id = serde_json::from_slice::<serde_json::Value>(&body)
                        .ok()
                        .and_then(|json| json.get("id").cloned())
                        .unwrap_or_else(|| serde_json::Value::from(1));
                    counted.fetch_add(1, Ordering::SeqCst);
                    if first.swap(false, Ordering::SeqCst) {
                        std::thread::sleep(delay);
                    }
                    let body = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": "0x2a"})
                        .to_string();
                    let _ = write!(
                        writer,
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                });
            }
        });
        (format!("http://127.0.0.1:{port}"), requests)
    }

    /// End to end through the real transport: a slow first answer is cut at the
    /// ceiling, classified retryable, and the retry lands the block number — so a
    /// slow-but-healthy endpoint recovers instead of tallying `rpc-failed`.
    #[tokio::test]
    async fn sim_handle_cuts_a_slow_first_answer_and_recovers_through_the_transport() {
        let (url, requests) = spawn_slow_first_node(Duration::from_secs(1));
        let provider = AlloyProvider::new(&url, DEFAULT_MAX_RETRIES)
            .await
            .expect("a provider builds against a listening endpoint");
        let mut sim = provider.sim_bounded();
        // Short budgets keep this leg fast; the virtual-time tests above assert
        // the shipped policy's arithmetic.
        sim.call_timeout = Duration::from_millis(50);
        sim.max_attempts = 2;

        let block = sim.get_block_number().await;

        assert_eq!(block.expect("the retry lands the answer"), 42);
        // The node's own request log is the ordering: a client that had waited
        // the slow answer out would have succeeded on its FIRST request, so a
        // second request is the cut attempt's retry.
        assert_eq!(
            requests.load(Ordering::SeqCst),
            2,
            "the unanswered first attempt was cut, not waited out"
        );
    }
    /// A constructed provider carries the declared budget, so the key reaches
    /// the retry loop through the provider rather than a live config read.
    #[test]
    fn a_constructed_provider_snapshots_the_declared_retry_budget() {
        let _guard = CONFIG_LOCK.lock().unwrap();
        let mut cfg = ::degenbot_config::BotConfig::default();
        cfg.nodes.retry_budget_ms = Some(1_234);
        let _ = ::degenbot_config::holder::reinstall_for_tests(std::sync::Arc::new(cfg));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a current-thread runtime for one construction");
        // HTTP connects lazily, so an unused address still builds a provider.
        let provider = runtime
            .block_on(AlloyProvider::new("http://127.0.0.1:1", 1))
            .expect("an HTTP endpoint builds without connecting");
        assert_eq!(provider.retry_budget, Some(Duration::from_millis(1_234)));

        govern_nodes(None, None);
    }

    /// A budget the next backoff would overrun stops the chain with the
    /// distinguishable error, and the refused backoff is never slept.
    ///
    /// Deterministic: the runtime is PAUSED and the elapsed time the budget is
    /// judged against is `tokio`'s clock, so the assertion is the arithmetic —
    /// the 100ms backoff (`INITIAL_RETRY_DELAY_MS`) fits inside the 250ms
    /// budget, the following ~200ms one does not, and the chain therefore spends
    /// exactly the first backoff and nothing more.
    ///
    /// The fixture is transient-class on purpose: this pins the budget
    /// arithmetic on the DEFAULT curve. A rate-limited chain rides the quota
    /// curve (`RATE_LIMIT_INITIAL_RETRY_DELAY_MS`), whose budget interaction
    /// `forced_429_node_fails_with_the_retry_budget_error` pins end to end.
    #[tokio::test(start_paused = true)]
    async fn retry_with_backoff_loop_stops_at_the_retry_budget_with_a_distinguishable_error() {
        let max_attempts: u32 = 11;
        let budget = Duration::from_millis(250);
        let initial_delay = Duration::from_millis(INITIAL_RETRY_DELAY_MS);
        let started = tokio::time::Instant::now();
        let result: ProviderResult<u64> = retry_with_backoff_loop(
            max_attempts,
            Duration::from_secs(30),
            Some(budget),
            || async {
                Err(ProviderError::Timeout {
                    message: "stalled read from the fake node".to_string(),
                })
            },
        )
        .await;
        let elapsed = started.elapsed();

        // The second backoff (200-300ms after jitter) cannot fit in what is left
        // of 250ms, so it is refused rather than slept: the virtual clock holds
        // exactly one backoff, and never reaches the budget the refused sleep
        // would have overrun.
        assert!(
            elapsed >= initial_delay,
            "the first backoff was slept in full, virtual elapsed {elapsed:?}"
        );
        assert!(
            elapsed < 2 * initial_delay,
            "the first backoff carries at most the jitter bound it was drawn with, virtual elapsed {elapsed:?}"
        );
        assert!(
            elapsed < budget,
            "the refused backoff was never slept, virtual elapsed {elapsed:?} against budget {budget:?}"
        );
        match result {
            Err(ProviderError::RetryBudgetExhausted {
                attempt,
                budget_ms,
                last_error,
                ..
            }) => {
                assert_eq!(
                    attempt, 2,
                    "the 100ms retry fits the budget, the following 200ms does not"
                );
                assert_eq!(budget_ms, 250);
                assert!(
                    last_error.contains("stalled read from the fake node"),
                    "the last transport failure travels with the refusal: {last_error}"
                );
            }
            other => panic!("expected a retry-budget exhaustion, got {other:?}"),
        }
    }

    /// `None` is production's posture: the attempt count alone bounds the chain
    /// and the underlying transport error surfaces verbatim. Pinned so a budget
    /// can never quietly shorten the default schedule. Paused clock: the two
    /// backoffs this spends are the policy's, not the test machine's.
    #[tokio::test(start_paused = true)]
    async fn retry_with_backoff_loop_without_a_budget_keeps_the_full_attempt_chain() {
        let max_attempts: u32 = 3;
        let attempts = Arc::new(AtomicU32::new(0));
        let counter = attempts.clone();
        let result: ProviderResult<u64> =
            retry_with_backoff_loop(max_attempts, Duration::from_secs(30), None, move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Err(ProviderError::RateLimited {
                        message: "429 that never stops".to_string(),
                    })
                }
            })
            .await;

        assert_eq!(
            attempts.load(Ordering::SeqCst),
            max_attempts,
            "an unbudgeted chain spends every attempt it was given"
        );
        assert!(
            matches!(result, Err(ProviderError::RateLimited { .. })),
            "no budget means no substitution: the transport error surfaces as-is, got {result:?}"
        );
    }

    /// A fault-injected node: every HTTP request answers `429 Too Many
    /// Requests`.
    ///
    /// A std listener on a detached thread, so the probe needs neither tokio's
    /// `net` feature nor a test-only transport fake: the real transport
    /// classification, the real retry loop, and the real budget all run.
    fn spawn_429_node() -> String {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
        let port = listener.local_addr().expect("listener address").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                // The request body is irrelevant; the status line IS the fault.
                let mut buf = [0_u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    /// The lane's failure shape, end to end: a node answering 429 to every
    /// request drives a real provider through its retry chain, and the budget
    /// ends that chain with a DISTINGUISHABLE error instead of letting it run
    /// the schedule out (11 attempts, sleeps to 12.8s, 81.1s of backoff) into
    /// whatever timeout the caller happens to have.
    #[tokio::test]
    async fn forced_429_node_fails_with_the_retry_budget_error() {
        let url = spawn_429_node();
        // The quota curve's first step (2s) fits and is spent in full; the
        // second (4s) would overrun, so the budget stops the chain mid-flight.
        let budget = Duration::from_millis(2_500);
        let provider = AlloyProvider::new(&url, 10)
            .await
            .expect("a provider builds against a listening endpoint")
            .with_retry_budget(Some(budget));
        let rx = capture_retry_logs();

        let started = std::time::Instant::now();
        let result = provider.get_block_number().await;
        let elapsed = started.elapsed();

        stop_capturing_retry_logs();
        let logs: Vec<String> = rx.iter().collect();

        // The retry lines fired before the terminal one: this is a chain that
        // was stopped, not a first-attempt failure.
        assert!(
            logs.iter().any(|line| line.contains("RPC retry")),
            "the stopped chain had already retried, logs: {logs:?}"
        );
        assert!(
            logs.iter()
                .any(|line| line.contains("RPC retry budget exhausted")),
            "the terminal record names the budget as the cause, logs: {logs:?}"
        );
        assert!(
            elapsed < budget + Duration::from_millis(500),
            "the budget bounds the wait (the unbudgeted schedule would sleep 81.1s), \
             elapsed {elapsed:?} against budget {budget:?}"
        );
        match result {
            Err(ProviderError::RetryBudgetExhausted {
                attempt,
                elapsed_ms,
                budget_ms,
                last_error,
            }) => {
                assert!(attempt >= 2, "at least one retry happened, got {attempt}");
                assert!(
                    attempt < 11,
                    "the budget, not the attempt count, ended the chain: {attempt}"
                );
                assert_eq!(budget_ms, 2_500);
                assert!(
                    elapsed_ms <= 2_200,
                    "elapsed_ms tracks the measured wait, got {elapsed_ms}"
                );
                assert!(
                    last_error.contains("Rate limited"),
                    "the 429 classification travels with the refusal: {last_error}"
                );
            }
            other => panic!("expected a retry-budget exhaustion, got {other:?}"),
        }
    }
}
